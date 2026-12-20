//! Safe Rust view over libpg_query's parse trees — the boundary between
//! the FFI exception (§3.6, ADR 0002) and the rest of the engine.
//!
//! ## What this is
//!
//! [`parse`] runs the string through PostgreSQL's real grammar (via
//! [`cascade_pg_parser_sys`]) and converts the protobuf tree into owned
//! Rust types: no raw pointers, no C lifetimes, `Send + Sync` throughout.
//! The view is *syntactic only* — it mirrors what the grammar saw (table
//! refs, target lists, expression trees with PG's precedence and written
//! order), it resolves nothing: no name lookup, no types, no planning.
//!
//! ## Bounded view, honestly bounded
//!
//! `Stmt::Unsupported` is a load-bearing variant: a statement that parsed
//! cleanly but exceeds the modeled surface comes back as `Unsupported`
//! naming the command, so callers refuse with *feature not supported*
//! (0A000) instead of pretending the text was malformed. The same applies
//! inside statements ([`Expr::Unsupported`], [`Target::Unsupported`],
//! [`ColumnSpec::unsupported`]). Growing the surface is then a matter of
//! modeling more shapes — the grammar is already total.
//!
//! The widening (sql-mvp-design §7) models the MVP SQL surface:
//! SELECT (single table, full expressions, ORDER BY, LIMIT/OFFSET),
//! INSERT (multi-row, column lists, `$n`, DEFAULT), UPDATE, DELETE,
//! CREATE TABLE, DROP TABLE, EXPLAIN — plus the debug-era statements the
//! runtime's fixed-schema engine still serves (CREATE ROLE/DATABASE,
//! ALTER DATABASE SET).
//!
//! ## Known deviations (recorded in sql-mvp-design §19)
//!
//! - `Target::Function` is kept (a zero-argument call is a syntactic
//!   shape): the runtime's debug engine maps `debug_worker()` etc. through
//!   it; the new analyzer refuses it with 0A000.
//! - `ORDER BY <alias>` arrives as [`OrderExpr::Column`] — alias-vs-source
//!   is indistinguishable at parse time; the analyzer binds it (design §9's
//!   `OrderSource`).

use cascade_pg_parser_sys as sys;
use sys::pb::{self, AExprKind, BoolExprType, NullTestType, SetOperation, TransactionStmtKind};
use sys::pb::node::Node;

/// A parse failure: PG's own error text (e.g. `syntax error at or near
/// "SELEC"`) plus the byte offset PG's caret points at, when PG reported
/// one — the wire layer needs it to render PG's error-response caret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub message: String,
    /// Byte offset of the error (PG's `cursorpos`), when known.
    pub position: Option<i32>,
}

/// A literal constant, as the grammar produced it. `Int` is the folded
/// form (PG's grammar folds unary minus into the constant itself);
/// `Float` keeps the string as written (PG's exact rendering);
/// `Unsupported` covers typed literals (`'x'::date`), bit strings, … —
/// the caller refuses with 0A000.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Int(i64),
    Float(String),
    Text(String),
    Bool(bool),
    Null,
    /// Parsed, unmodeled.
    Unsupported,
}

/// One `CREATE DATABASE … WITH (name = value)` option — PG's DefElem seen
/// syntactically. A bare option (`name` with no `= value`) carries `None`.
#[derive(Debug, Clone, PartialEq)]
pub struct DbOption {
    pub name: String,
    pub value: Option<Value>,
}

/// One modeled statement shape. See the crate doc for `Unsupported`'s role.
#[derive(Debug, Clone, PartialEq)]
pub enum Stmt {
    Select(Select),
    Insert(Insert),
    Update(Update),
    Delete(Delete),
    CreateTable(CreateTable),
    DropTable(DropTable),
    /// `EXPLAIN <query/DML>` — the inner statement is modeled; rendering is
    /// the planner's job (sql-mvp-design D3).
    Explain(Box<Stmt>),
    /// `CREATE ROLE name` — the debug-era modeled shape (bare form only:
    /// options like `WITH LOGIN` change what is created, and dropping them
    /// silently would lie, so they stay `Unsupported`).
    CreateRole { name: String },
    /// `CREATE DATABASE name [WITH (…)]` — the debug-era DDL surface.
    /// The options are a generic `name = constant` view (PG's DefElem):
    /// which option *means* something stays with the caller.
    CreateDatabase { name: String, options: Vec<DbOption> },
    /// `ALTER DATABASE name SET parameter = value`.
    AlterDatabaseSet {
        name: String,
        parameter: String,
        value: Option<Value>,
    },
    Begin,
    Commit,
    Rollback,
    /// Whitespace/comment only — no statements in the string.
    Empty,
    /// Parsed cleanly, outside the modeled surface (DROP, UPDATE-before-
    /// widening remnants, UNION, …). `command` is a short lowercase name
    /// for error messages.
    Unsupported { command: String },
}

/// A (possibly schema-qualified, possibly aliased) relation reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableRef {
    /// `Some(schema)` for `schema.table`; `None` for an unqualified name.
    pub schema: Option<String>,
    /// The (unquoted-unwrapped) relation name.
    pub name: String,
    /// The `AS alias` name, when written.
    pub alias: Option<String>,
}

/// `SELECT … [FROM …] [WHERE …] [ORDER BY …] [LIMIT … [OFFSET …]]` — the
/// MVP read shape. One FROM target (joins/subqueries are refused at this
/// level, not silently flattened).
#[derive(Debug, Clone, PartialEq)]
pub struct Select {
    /// The FROM target, when present. `None` = a bare `SELECT` (constants,
    /// params, function calls).
    pub from: Option<TableRef>,
    pub targets: Vec<Target>,
    /// The WHERE predicate tree.
    pub filter: Option<Expr>,
    pub order_by: Vec<OrderKey>,
    pub limit: Option<LimitValue>,
    pub offset: Option<LimitValue>,
}

/// One select-list item.
#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    /// A column reference: bare (`val`), qualified (`t.val`), or aliased
    /// (`val AS x`).
    Column {
        table: Option<String>,
        name: String,
        alias: Option<String>,
    },
    /// `*` or `t.*`.
    Star { table: Option<String> },
    /// A no-argument plain function call (`debug_worker()` — the runtime's
    /// debug surface; the new analyzer refuses it).
    Function { name: String },
    /// A literal constant (`SELECT 1`).
    Const(Value),
    /// A `$n` parameter.
    Param(u16),
    /// Parsed, unmodeled.
    Unsupported,
}

/// A WHERE/SET/ORDER expression tree — PG's precedence and written order,
/// preserved by structure (the protobuf already encodes the parse tree).
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    /// A column reference: bare or `t.col`.
    Column { table: Option<String>, name: String },
    /// A `$n` parameter.
    Param(u16),
    /// A literal constant.
    Const(Value),
    /// Arithmetic: `+ - * / %`.
    Arith {
        op: ArithOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    /// Comparison: `= <> < > <= >=`.
    Compare {
        op: CmpOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    /// Boolean logic: `AND` / `OR` (NOT has its own variant).
    Logic {
        op: LogicOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    /// `NOT expr`.
    Not(Box<Expr>),
    /// `expr IS [NOT] NULL`.
    IsNull { expr: Box<Expr>, negate: bool },
    /// Text concatenation: `left || right`.
    Concat {
        left: Box<Expr>,
        right: Box<Expr>,
    },
    /// Parsed, unmodeled — the caller refuses with 0A000.
    Unsupported,
}

/// The arithmetic operators the MVP models.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArithOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
}

/// The comparison operators the MVP models.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    NotEq,
    Lt,
    Gt,
    Le,
    Ge,
}

/// The boolean connectives the MVP models.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogicOp {
    And,
    Or,
}

/// One `ORDER BY` key.
#[derive(Debug, Clone, PartialEq)]
pub struct OrderKey {
    pub key: OrderExpr,
    pub desc: bool,
}

/// The syntactic forms of an ORDER BY key: a column reference or an output
/// ordinal (`ORDER BY 1`). An output *alias* also arrives as `Column` —
/// alias-vs-source is indistinguishable at parse time; the analyzer binds
/// it (sql-mvp-design §9's `OrderSource`).
#[derive(Debug, Clone, PartialEq)]
pub enum OrderExpr {
    Column { table: Option<String>, name: String },
    /// Any integer rides through (PG accepts arbitrary a_expr integers and
    /// the analyzer answers out-of-range with 42P10 — the parse view does
    /// not second-guess the number).
    Ordinal(i64),
    Unsupported,
}

/// A LIMIT or OFFSET value: a non-negative int literal (PG folds unary
/// minus on a constant into the value — negatives are refused DOWNSTREAM,
/// with PG's own 2201W/2201X) or an `$n` parameter.
#[derive(Debug, Clone, PartialEq)]
pub enum LimitValue {
    Const(i64),
    Param(u16),
    /// Parsed, unmodeled.
    Unsupported,
}

/// `INSERT INTO t [(cols)] VALUES (…), (…)` — multi-row, with `$n`
/// parameters and the `DEFAULT` keyword per cell.
#[derive(Debug, Clone, PartialEq)]
pub struct Insert {
    pub table: TableRef,
    /// The explicit column list, when written.
    pub columns: Option<Vec<String>>,
    /// One row per VALUES tuple. `INSERT … DEFAULT VALUES` yields one empty
    /// row (every column defaults).
    pub rows: Vec<Vec<InsertValue>>,
}

/// One VALUES cell.
#[derive(Debug, Clone, PartialEq)]
pub enum InsertValue {
    Const(Value),
    Param(u16),
    /// The `DEFAULT` keyword.
    Default,
    /// Parsed, unmodeled.
    Unsupported,
}

/// One SET assignment in an UPDATE.
#[derive(Debug, Clone, PartialEq)]
pub struct Assignment {
    pub column: String,
    pub value: Expr,
}

/// `UPDATE t SET … [WHERE …]`.
#[derive(Debug, Clone, PartialEq)]
pub struct Update {
    pub table: TableRef,
    pub assignments: Vec<Assignment>,
    pub filter: Option<Expr>,
}

/// `DELETE FROM t [WHERE …]`.
#[derive(Debug, Clone, PartialEq)]
pub struct Delete {
    pub table: TableRef,
    pub filter: Option<Expr>,
}

/// One column definition in a CREATE TABLE.
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnSpec {
    pub name: String,
    /// The type name as written, PG-folded (the LAST name of the
    /// TypeName's name list — `pg_catalog.int4` yields `int4`).
    pub type_name: String,
    pub not_null: bool,
    pub primary_key: bool,
    /// A constant `DEFAULT` value.
    pub default: Option<Value>,
    /// Constraint kinds this view does not model, as written (`check`,
    /// `unique`, `references`, named constraints, typemods, …) — the
    /// caller refuses rather than silently dropping them.
    pub unsupported: Vec<String>,
}

/// A table-level constraint in a CREATE TABLE.
#[derive(Debug, Clone, PartialEq)]
pub enum TableConstraint {
    /// `PRIMARY KEY (a, b)` — the column names as written.
    PrimaryKey(Vec<String>),
    /// Any other table constraint, named for what it is.
    Unsupported(String),
}

/// `CREATE TABLE t (…)`.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateTable {
    pub table: TableRef,
    pub columns: Vec<ColumnSpec>,
    pub table_constraints: Vec<TableConstraint>,
}

/// `DROP TABLE t [, …] [IF EXISTS]`.
#[derive(Debug, Clone, PartialEq)]
pub struct DropTable {
    pub names: Vec<TableRef>,
    pub if_exists: bool,
}

/// A parsed string: usually one statement, never more than the caller's
/// own statement split produced.
#[derive(Debug, Clone, PartialEq)]
pub struct ParseTree {
    stmts: Vec<Stmt>,
}

impl ParseTree {
    /// The parsed statements (empty for whitespace/comment-only strings).
    pub fn stmts(&self) -> &[Stmt] {
        &self.stmts
    }
}

/// The oneof inside a list-element node (`Vec<pb::Node>` holds the
/// wrapper struct; the variant lives one `.node` down).
fn inner(n: &pb::Node) -> Option<&Node> {
    n.node.as_ref()
}

fn const_value(c: &pb::AConst) -> Value {
    if c.isnull {
        return Value::Null;
    }
    match c.val.as_ref() {
        Some(pb::a_const::Val::Ival(i)) => Value::Int(i.ival as i64),
        Some(pb::a_const::Val::Fval(f)) => Value::Float(f.fval.clone()),
        Some(pb::a_const::Val::Sval(s)) => Value::Text(s.sval.clone()),
        Some(pb::a_const::Val::Boolval(b)) => Value::Bool(b.boolval),
        _ => Value::Unsupported,
    }
}

/// Parses with PostgreSQL's grammar and lowers to the owned view.
pub fn parse(sql: &str) -> Result<ParseTree, ParseError> {
    let raw = sys::parse(sql).map_err(|e| ParseError { message: e.message, position: e.cursorpos })?;
    let stmts = raw.stmts.iter().map(lower_stmt).collect();
    Ok(ParseTree { stmts })
}

fn lower_stmt(raw: &pb::RawStmt) -> Stmt {
    let Some(node) = raw.stmt.as_deref().and_then(|n| n.node.as_ref()) else {
        return Stmt::Empty;
    };
    match node {
        Node::SelectStmt(sel) => lower_select(sel),
        Node::InsertStmt(ins) => lower_insert(ins),
        Node::UpdateStmt(upd) => lower_update(upd),
        Node::DeleteStmt(del) => lower_delete(del),
        Node::CreateStmt(cs) => lower_create_table(cs),
        Node::DropStmt(drop) => lower_drop_table(drop),
        Node::ExplainStmt(ex) => lower_explain(ex),
        Node::CreateRoleStmt(rr) => lower_create_role(rr),
        Node::CreatedbStmt(db) => lower_create_database(db),
        Node::AlterDatabaseSetStmt(a) => lower_alter_database_set(a),
        Node::TransactionStmt(txn) => lower_transaction(txn),
        other => Stmt::Unsupported {
            command: unsupported_command(other).into(),
        },
    }
}

/// A short lowercase command name for `Unsupported` — for error messages,
/// not for dispatch.
fn unsupported_command(node: &Node) -> &'static str {
    match node {
        Node::CreateStmt(_) | Node::CreateSchemaStmt(_) | Node::CreateTableAsStmt(_) => "create",
        Node::CreatedbStmt(_) => "create database",
        Node::AlterTableStmt(_) => "alter",
        Node::AlterDatabaseStmt(_) | Node::AlterDatabaseRefreshCollStmt(_) => "alter database",
        Node::RenameStmt(_) => "rename",
        Node::TruncateStmt(_) => "truncate",
        Node::CopyStmt(_) => "copy",
        Node::MergeStmt(_) => "merge",
        Node::VariableSetStmt(_) => "set",
        Node::VariableShowStmt(_) => "show",
        Node::LockStmt(_) => "lock",
        Node::GrantStmt(_) => "grant",
        Node::ViewStmt(_) => "create view",
        Node::NotifyStmt(_) => "notify",
        Node::ListenStmt(_) => "listen",
        _ => "statement",
    }
}

/// The core clauses a SELECT and an INSERT's VALUES-select share: no set
/// operations, no CTE, no DISTINCT, no GROUP/HAVING/WINDOW, no locking,
/// no INTO. ORDER BY/LIMIT/OFFSET ride PG's `select_clause` for BOTH —
/// they are modeled for SELECT (read by the caller) and refused for
/// INSERT's VALUES (checked by `lower_insert`).
fn plain_select_core(sel: &pb::SelectStmt) -> bool {
    sel.op() == SetOperation::SetopNone
        && sel.larg.is_none()
        && sel.rarg.is_none()
        && sel.distinct_clause.is_empty()
        && sel.group_clause.is_empty()
        && !sel.group_distinct
        && sel.having_clause.is_none()
        && sel.window_clause.is_empty()
        && sel.locking_clause.is_empty()
        && sel.with_clause.is_none()
        && sel.into_clause.is_none()
}

/// RangeVar surfaces that change what the reference MEANS but are
/// unmodeled: a catalog qualifier (`postgres.public.t` — PG refuses
/// cross-database references itself) and an alias with column renames
/// (`t AS a(x, y)` — PG answers by the RENAMED columns). Both refuse
/// rather than masquerade as the bare reference.
fn range_var_unmodeled(rv: &pb::RangeVar) -> bool {
    !rv.catalogname.is_empty()
        || rv.alias.as_ref().is_some_and(|a| !a.colnames.is_empty())
}

/// The FROM target: exactly one plain RangeVar (joins, subqueries, table
/// functions → `Unsupported` for the whole statement). `ONLY t` (inheritance
/// off) also refuses — inheritance semantics are unmodeled, and treating
/// `ONLY t` as plain `t` would lie about what was scanned.
fn from_target(sel: &pb::SelectStmt) -> Option<TableRef> {
    match sel.from_clause.as_slice() {
        [] => None,
        [one] => match one.node.as_ref() {
            Some(Node::RangeVar(rv)) if rv.inh && !range_var_unmodeled(rv) => {
                Some(table_ref(rv))
            }
            _ => None,
        },
        _ => None,
    }
}

/// A RangeVar → TableRef (schema and alias as written).
fn table_ref(rv: &pb::RangeVar) -> TableRef {
    TableRef {
        schema: (!rv.schemaname.is_empty()).then(|| rv.schemaname.clone()),
        name: rv.relname.clone(),
        alias: rv.alias.as_ref().map(|a| a.aliasname.clone()),
    }
}

/// An expression node → the owned expression tree. Anything unmodeled is
/// [`Expr::Unsupported`] — the caller refuses with 0A000, never a fake
/// syntax error.
fn lower_expr(node: &Node) -> Expr {
    match node {
        Node::ColumnRef(col) => match col.fields.as_slice() {
            [one] => match inner(one) {
                Some(Node::String(s)) => Expr::Column { table: None, name: s.sval.clone() },
                _ => Expr::Unsupported,
            },
            [a, b] => match (inner(a), inner(b)) {
                (Some(Node::String(t)), Some(Node::String(n))) => {
                    Expr::Column { table: Some(t.sval.clone()), name: n.sval.clone() }
                }
                _ => Expr::Unsupported,
            },
            _ => Expr::Unsupported,
        },
        Node::AConst(c) => Expr::Const(const_value(c)),
        Node::ParamRef(p) => {
            if p.number >= 1 && p.number <= u16::MAX as i32 {
                Expr::Param(p.number as u16)
            } else {
                Expr::Unsupported
            }
        }
        Node::AExpr(a) if a.kind() == AExprKind::AexprOp => {
            let [one] = a.name.as_slice() else {
                return Expr::Unsupported;
            };
            let Some(Node::String(op)) = inner(one) else {
                return Expr::Unsupported;
            };
            let (Some(l), Some(r)) = (
                a.lexpr.as_deref().and_then(|n| n.node.as_ref()),
                a.rexpr.as_deref().and_then(|n| n.node.as_ref()),
            ) else {
                return Expr::Unsupported;
            };
            let left = Box::new(lower_expr(l));
            let right = Box::new(lower_expr(r));
            match op.sval.as_str() {
                "=" => Expr::Compare { op: CmpOp::Eq, left, right },
                "<>" => Expr::Compare { op: CmpOp::NotEq, left, right },
                "<" => Expr::Compare { op: CmpOp::Lt, left, right },
                ">" => Expr::Compare { op: CmpOp::Gt, left, right },
                "<=" => Expr::Compare { op: CmpOp::Le, left, right },
                ">=" => Expr::Compare { op: CmpOp::Ge, left, right },
                "+" => Expr::Arith { op: ArithOp::Add, left, right },
                "-" => Expr::Arith { op: ArithOp::Sub, left, right },
                "*" => Expr::Arith { op: ArithOp::Mul, left, right },
                "/" => Expr::Arith { op: ArithOp::Div, left, right },
                "%" => Expr::Arith { op: ArithOp::Mod, left, right },
                "||" => Expr::Concat { left, right },
                _ => Expr::Unsupported,
            }
        }
        Node::BoolExpr(be) => match be.boolop() {
            BoolExprType::NotExpr => {
                // The NOT arg is a WRAPPER node — unwrap before lowering.
                let Some(arg) = be.args.first().and_then(|n| n.node.as_ref()) else {
                    return Expr::Unsupported;
                };
                Expr::Not(Box::new(lower_expr(arg)))
            }
            BoolExprType::AndExpr => fold_logic(LogicOp::And, &be.args),
            BoolExprType::OrExpr => fold_logic(LogicOp::Or, &be.args),
            _ => Expr::Unsupported,
        },
        Node::NullTest(nt) => {
            let Some(arg) = nt.arg.as_deref().and_then(|a| a.node.as_ref()) else {
                return Expr::Unsupported;
            };
            Expr::IsNull {
                expr: Box::new(lower_expr(arg)),
                negate: nt.nulltesttype() == NullTestType::IsNotNull,
            }
        }
        _ => Expr::Unsupported,
    }
}

/// PG flattens `a AND b AND c` into ONE BoolExpr with three args — fold
/// them left-associative into the binary tree. The args are WRAPPER nodes;
/// unwrap each to the oneof enum before lowering. A malformed wrapper (an
/// FFI/protobuf bug) lowers as `Unsupported`, like every other unmodeled
/// shape — the crate never panics on its input.
fn fold_logic(op: LogicOp, args: &[pb::Node]) -> Expr {
    let mut it = args
        .iter()
        .map(|n| n.node.as_ref().map(lower_expr).unwrap_or(Expr::Unsupported));
    let Some(first) = it.next() else {
        return Expr::Unsupported;
    };
    let mut acc = first;
    for next in it {
        acc = Expr::Logic {
            op,
            left: Box::new(acc),
            right: Box::new(next),
        };
    }
    acc
}

/// The SELECT lowering: one plain table, the widened targets, full WHERE,
/// ORDER BY, LIMIT/OFFSET. Unmodeled clauses → `Unsupported{"select"}`.
fn lower_select(sel: &pb::SelectStmt) -> Stmt {
    let unsupported = || Stmt::Unsupported { command: "select".into() };
    if !plain_select_core(sel) {
        return unsupported();
    }
    // Top-level `VALUES (…)` is a data-returning statement — the rows ARE
    // the statement's content. Lowering it as an empty select would erase
    // that content from the view; it is refused, never flattened.
    if !sel.values_lists.is_empty() {
        return Stmt::Unsupported { command: "values".into() };
    }

    let from = match from_target(sel) {
        Some(t) => Some(t),
        None if sel.from_clause.is_empty() => None,
        None => return unsupported(),
    };

    let mut targets = Vec::with_capacity(sel.target_list.len());
    for item in &sel.target_list {
        targets.push(match item.node.as_ref() {
            Some(Node::ResTarget(rt)) => {
                if !rt.indirection.is_empty() {
                    targets.push(Target::Unsupported);
                    continue;
                }
                let alias = (!rt.name.is_empty()).then(|| rt.name.clone());
                match rt.val.as_deref().and_then(|v| v.node.as_ref()) {
                    Some(Node::ColumnRef(col)) => match col.fields.as_slice() {
                        [one] => match inner(one) {
                            Some(Node::String(s)) => {
                                Target::Column { table: None, name: s.sval.clone(), alias }
                            }
                            Some(Node::AStar(_)) => Target::Star { table: None },
                            _ => Target::Unsupported,
                        },
                        [a, b] => match (inner(a), inner(b)) {
                            (Some(Node::String(t)), Some(Node::String(n))) => {
                                Target::Column { table: Some(t.sval.clone()), name: n.sval.clone(), alias }
                            }
                            (Some(Node::String(t)), Some(Node::AStar(_))) => {
                                Target::Star { table: Some(t.sval.clone()) }
                            }
                            _ => Target::Unsupported,
                        },
                        _ => Target::Unsupported,
                    },
                    Some(Node::AConst(c)) => Target::Const(const_value(c)),
                    Some(Node::ParamRef(p)) if p.number >= 1 && p.number <= u16::MAX as i32 => {
                        Target::Param(p.number as u16)
                    }
                    // A zero-argument plain function call (`debug_worker()`).
                    Some(Node::FuncCall(f))
                        if f.args.is_empty() && !f.agg_star && f.over.is_none() =>
                    {
                        match f.funcname.as_slice() {
                            [one] => match inner(one) {
                                Some(Node::String(s)) => Target::Function { name: s.sval.clone() },
                                _ => Target::Unsupported,
                            },
                            _ => Target::Unsupported,
                        }
                    }
                    _ => Target::Unsupported,
                }
            }
            _ => Target::Unsupported,
        });
    }

    let filter = sel
        .where_clause
        .as_deref()
        .and_then(|w| w.node.as_ref())
        .map(lower_expr);

    let mut order_by = Vec::with_capacity(sel.sort_clause.len());
    for sort_node in &sel.sort_clause {
        // The sort_clause items are WRAPPER nodes — unwrap to the SortBy.
        let Some(sb) = sort_node.node.as_ref().and_then(|n| match n {
            Node::SortBy(sb) => Some(sb),
            _ => None,
        }) else {
            return unsupported();
        };
        // Explicit NULLS FIRST/LAST changes ordering semantics the MVP does
        // not model — the whole statement is refused, never silently
        // defaulted.
        if sb.sortby_nulls() != pb::SortByNulls::SortbyNullsDefault {
            return unsupported();
        }
        let key = match sb.node.as_deref().and_then(|n| n.node.as_ref()) {
            Some(Node::ColumnRef(col)) => match col.fields.as_slice() {
                [one] => match inner(one) {
                    Some(Node::String(s)) => {
                        OrderExpr::Column { table: None, name: s.sval.clone() }
                    }
                    _ => OrderExpr::Unsupported,
                },
                [a, b] => match (inner(a), inner(b)) {
                    (Some(Node::String(t)), Some(Node::String(n))) => {
                        OrderExpr::Column { table: Some(t.sval.clone()), name: n.sval.clone() }
                    }
                    _ => OrderExpr::Unsupported,
                },
                _ => OrderExpr::Unsupported,
            },
            Some(Node::AConst(c)) => match c.val.as_ref() {
                // Any ordinal rides through: an out-of-range position
                // (ORDER BY 0, 70000) is the ANALYZER's 42P10 — a
                // validation error, not a feature this surface lacks.
                Some(pb::a_const::Val::Ival(i)) => OrderExpr::Ordinal(i.ival as i64),
                _ => OrderExpr::Unsupported,
            },
            _ => OrderExpr::Unsupported,
        };
        let desc = match sb.sortby_dir() {
            pb::SortByDir::SortbyAsc | pb::SortByDir::SortbyDefault => false,
            pb::SortByDir::SortbyDesc => true,
            pb::SortByDir::SortbyUsing => return unsupported(),
            _ => return unsupported(),
        };
        order_by.push(OrderKey { key, desc });
    }

    // LIMIT ALL arrives as a NULL A_Const and means "no limit" (design
    // §15.7 PL-3); OFFSET NULL is likewise treated as OFFSET 0 (PG's
    // documented LIMIT-clause law: NULL evaluates to no offset). Plain
    // LIMIT and FETCH FIRST … ROWS ONLY both carry LimitOption::Count
    // (probe-verified) and are the same semantics; WITH TIES returns MORE
    // rows than the count when ties exist — a view asserting "N rows" for
    // it would masquerade.
    if sel.limit_option() == pb::LimitOption::WithTies {
        return unsupported();
    }
    let null_const =
        |n: &Node| matches!(n, Node::AConst(c) if c.isnull);
    let limit = sel
        .limit_count
        .as_deref()
        .and_then(|n| n.node.as_ref())
        .filter(|n| !null_const(n))
        .map(limit_value);
    let offset = sel
        .limit_offset
        .as_deref()
        .and_then(|n| n.node.as_ref())
        .filter(|n| !null_const(n))
        .map(limit_value);
    if limit.as_ref().is_some_and(|v| *v == LimitValue::Unsupported)
        || offset.as_ref().is_some_and(|v| *v == LimitValue::Unsupported)
    {
        return unsupported();
    }

    Stmt::Select(Select { from, targets, filter, order_by, limit, offset })
}

/// A LIMIT/OFFSET value: an int constant or a `$n` parameter. PG's grammar
/// folds unary minus into the constant itself (`LIMIT -3` → `Const(-3)`,
/// refused DOWNSTREAM with PG's 2201W/2201X). Operator expressions are not
/// modeled — binary `LIMIT 2-1` and unary `LIMIT +5` arrive as A_Expr and
/// are refused, never mis-lowered.
fn limit_value(node: &Node) -> LimitValue {
    match node {
        Node::AConst(c) => match c.val.as_ref() {
            Some(pb::a_const::Val::Ival(i)) => LimitValue::Const(i.ival as i64),
            _ => LimitValue::Unsupported,
        },
        Node::ParamRef(p) if p.number >= 1 && p.number <= u16::MAX as i32 => {
            LimitValue::Param(p.number as u16)
        }
        _ => LimitValue::Unsupported,
    }
}

/// The INSERT lowering: multi-row VALUES with a column list, `$n`
/// parameters, and the DEFAULT keyword. `INSERT … SELECT` and friends are
/// refused, never flattened.
fn lower_insert(ins: &pb::InsertStmt) -> Stmt {
    let unsupported = || Stmt::Unsupported { command: "insert".into() };
    let Some(relation) = &ins.relation else {
        return unsupported();
    };
    if range_var_unmodeled(relation) {
        return unsupported();
    }
    if !ins.returning_list.is_empty() || ins.on_conflict_clause.is_some() || ins.with_clause.is_some()
    {
        return unsupported();
    }
    if matches!(
        ins.r#override(),
        pb::OverridingKind::OverridingUserValue | pb::OverridingKind::OverridingSystemValue
    ) {
        return unsupported();
    }
    // The column list: ResTargets with a name and no value.
    let columns = if ins.cols.is_empty() {
        None
    } else {
        let mut cols = Vec::with_capacity(ins.cols.len());
        for item in &ins.cols {
            match item.node.as_ref() {
                Some(Node::ResTarget(rt))
                    if rt.val.is_none() && rt.indirection.is_empty() && !rt.name.is_empty() =>
                {
                    cols.push(rt.name.clone())
                }
                _ => return unsupported(),
            }
        }
        Some(cols)
    };

    // INSERT … DEFAULT VALUES: select_stmt is NULL — one empty row (every
    // column defaults).
    let Some(sel) = ins.select_stmt.as_deref().and_then(|s| s.node.as_ref()) else {
        return Stmt::Insert(Insert { table: table_ref(relation), columns, rows: vec![vec![]] });
    };
    let Node::SelectStmt(sel) = sel else {
        return unsupported();
    };
    if !plain_select_core(sel) {
        return unsupported();
    }
    // INSERT … SELECT: the VALUES shape requires NO from clause — a select
    // with one is refused, never flattened into empty rows.
    if !sel.from_clause.is_empty() {
        return unsupported();
    }
    // PG's select_clause accepts ORDER BY / LIMIT / OFFSET on the bare
    // VALUES too, and they change WHICH rows are written (`VALUES (1),(2)
    // LIMIT 1` writes one row). Dropping them would write more rows than
    // PG does — refused, never silently dropped.
    if !sel.sort_clause.is_empty() || sel.limit_count.is_some() || sel.limit_offset.is_some() {
        return unsupported();
    }
    let mut rows = Vec::with_capacity(sel.values_lists.len());
    for list_node in &sel.values_lists {
        let list = match list_node.node.as_ref() {
            Some(Node::List(list)) => list,
            _ => return unsupported(),
        };
        let mut row = Vec::with_capacity(list.items.len());
        for item in &list.items {
            row.push(match item.node.as_ref() {
                Some(Node::AConst(c)) => InsertValue::Const(const_value(c)),
                Some(Node::ParamRef(p))
                    if p.number >= 1 && p.number <= u16::MAX as i32 =>
                {
                    InsertValue::Param(p.number as u16)
                }
                Some(Node::SetToDefault(_)) => InsertValue::Default,
                _ => InsertValue::Unsupported,
            });
        }
        rows.push(row);
    }
    Stmt::Insert(Insert { table: table_ref(relation), columns, rows })
}

/// The UPDATE lowering: assignments from the target list, full WHERE.
/// FROM/RETURNING/WITH and subscripted targets are refused.
fn lower_update(upd: &pb::UpdateStmt) -> Stmt {
    let unsupported = || Stmt::Unsupported { command: "update".into() };
    let Some(relation) = &upd.relation else {
        return unsupported();
    };
    // `UPDATE ONLY t` scopes the statement to one table — inheritance is
    // unmodeled, so the narrowing keyword is refused, not dropped.
    if !relation.inh || range_var_unmodeled(relation) {
        return unsupported();
    }
    if !upd.from_clause.is_empty() || !upd.returning_list.is_empty() || upd.with_clause.is_some() {
        return unsupported();
    }
    let mut assignments = Vec::with_capacity(upd.target_list.len());
    for item in &upd.target_list {
        match item.node.as_ref() {
            Some(Node::ResTarget(rt))
                if rt.indirection.is_empty() && !rt.name.is_empty() =>
            {
                let Some(val) = rt.val.as_deref().and_then(|v| v.node.as_ref()) else {
                    return unsupported();
                };
                assignments.push(Assignment {
                    column: rt.name.clone(),
                    value: lower_expr(val),
                });
            }
            _ => return unsupported(),
        }
    }
    let filter = upd
        .where_clause
        .as_deref()
        .and_then(|w| w.node.as_ref())
        .map(lower_expr);
    Stmt::Update(Update { table: table_ref(relation), assignments, filter })
}

/// The DELETE lowering: full WHERE; USING/RETURNING/WITH are refused.
fn lower_delete(del: &pb::DeleteStmt) -> Stmt {
    let unsupported = || Stmt::Unsupported { command: "delete".into() };
    let Some(relation) = &del.relation else {
        return unsupported();
    };
    // `DELETE FROM ONLY t` — same law as UPDATE ONLY above.
    if !relation.inh || range_var_unmodeled(relation) {
        return unsupported();
    }
    if !del.using_clause.is_empty() || !del.returning_list.is_empty() || del.with_clause.is_some()
    {
        return unsupported();
    }
    let filter = del
        .where_clause
        .as_deref()
        .and_then(|w| w.node.as_ref())
        .map(lower_expr);
    Stmt::Delete(Delete { table: table_ref(relation), filter })
}

/// The CREATE TABLE lowering: column defs and table constraints as
/// written; every unmodeled surface lands in `unsupported` so the caller
/// can refuse rather than silently drop it.
fn lower_create_table(cs: &pb::CreateStmt) -> Stmt {
    let unsupported = || Stmt::Unsupported { command: "create table".into() };
    let Some(relation) = &cs.relation else {
        return unsupported();
    };
    // TEMP/UNLOGGED change the object's kind (per-session vs crash-unsafe)
    // — creating a permanent table for them would be an object-kind lie.
    // Only plain permanent tables are modeled.
    if relation.relpersistence != "p" || range_var_unmodeled(relation) {
        return unsupported();
    }
    // Unmodeled CREATE TABLE surfaces: inheritance, partitions, typed/
    // LIKE tables, storage parameters, tablespaces, access methods,
    // IF NOT EXISTS, ON COMMIT clauses.
    if !cs.inh_relations.is_empty()
        || cs.partbound.is_some()
        || cs.partspec.is_some()
        || cs.of_typename.is_some()
        || !cs.options.is_empty()
        || !cs.tablespacename.is_empty()
        || !cs.access_method.is_empty()
        || cs.if_not_exists
        || matches!(
        cs.oncommit(),
        pb::OnCommitAction::OncommitDeleteRows | pb::OnCommitAction::OncommitDrop
    )
    {
        return unsupported();
    }

    let mut columns = Vec::with_capacity(cs.table_elts.len());
    let mut table_constraints = Vec::with_capacity(cs.constraints.len());
    for elt in &cs.table_elts {
        match elt.node.as_ref() {
            Some(Node::ColumnDef(cd)) => columns.push(column_spec(cd)),
            Some(Node::Constraint(con)) => table_constraints.push(table_constraint(con)),
            _ => return unsupported(),
        }
    }
    // `cs.constraints` carries table-level constraints too (the grammar
    // splits them between table_elts and constraints).
    for con_node in &cs.constraints {
        match con_node.node.as_ref() {
            Some(Node::Constraint(con)) => table_constraints.push(table_constraint(con)),
            _ => return unsupported(),
        }
    }

    Stmt::CreateTable(crate::CreateTable { table: table_ref(relation), columns, table_constraints })
}

/// A named constraint this milestone does not model — the name would be
/// silently overridden by the catalog's generated name.
fn named_constraint(con: &pb::Constraint) -> Option<String> {
    (!con.conname.is_empty()).then(|| format!("named constraint {}", con.conname))
}

/// A column definition → ColumnSpec. Unmodeled constraint kinds and
/// typemods land in `unsupported`, as written.
fn column_spec(cd: &pb::ColumnDef) -> ColumnSpec {
    let mut unsupported = Vec::new();
    let mut not_null = cd.is_not_null;
    let mut primary_key = false;
    let mut default: Option<Value> = None;

    let type_name = cd
        .type_name
        .as_ref()
        .map(|tn| {
            if !tn.typmods.is_empty() {
                unsupported.push("typemod".into());
            }
            // `int4[]` is a DIFFERENT type than `int4` — the array bounds
            // must surface or the analyzer would resolve the scalar.
            if !tn.array_bounds.is_empty() {
                unsupported.push("array type".into());
            }
            // The LAST name is the type name (pg_catalog.int4 → int4).
            // `pg_catalog.` is PG's canonical spelling and safe to fold;
            // any OTHER schema qualifier names a specific object — the
            // analyzer resolving the bare name could pick a different type
            // than the one written, so the qualification is refused.
            let qualified = match tn.names.as_slice() {
                [_] | [] => false,
                [first, _] => !matches!(
                    inner(first),
                    Some(Node::String(s)) if s.sval == "pg_catalog"
                ),
                _ => true,
            };
            if qualified {
                unsupported.push("qualified type name".into());
            }
            tn.names
                .last()
                .and_then(|n| inner(n))
                .and_then(|n| match n {
                    Node::String(s) => Some(s.sval.clone()),
                    _ => None,
                })
                .unwrap_or_default()
        })
        .unwrap_or_default();

    // serial/smallserial/bigserial are NOT true types — PG expands them at
    // analysis into integer + NOT NULL + DEFAULT nextval('table_col_seq')
    // (datatype-numeric §8.1.4: "merely a notational convenience"). The
    // grammar hands the bare name over with NO constraints, so modeling it
    // plainly would create a column without the default and nullability
    // PG gives — the masquerade law flags it; the caller refuses 0A000.
    if matches!(type_name.as_str(), "serial" | "smallserial" | "bigserial") {
        unsupported.push("serial type".into());
    }

    if !cd.identity.is_empty() {
        unsupported.push("identity".into());
    }
    if !cd.generated.is_empty() {
        unsupported.push("generated".into());
    }
    if cd.coll_clause.is_some() {
        unsupported.push("collate".into());
    }
    // TOAST-facing column knobs — recorded as written (the lexer
    // downcases the bare labels: `STORAGE PLAIN` → "plain").
    if !cd.storage_name.is_empty() {
        unsupported.push("storage".into());
    }
    if !cd.compression.is_empty() {
        unsupported.push("compression".into());
    }

    for con_node in &cd.constraints {
        let Some(Node::Constraint(con)) = con_node.node.as_ref() else {
            unsupported.push("constraint".into());
            continue;
        };
        if let Some(named) = named_constraint(con) {
            unsupported.push(named);
            continue;
        }
        match con.contype() {
            pb::ConstrType::ConstrNotnull => not_null = true,
            pb::ConstrType::ConstrPrimary => {
                primary_key = true;
                not_null = true;
            }
            pb::ConstrType::ConstrDefault => {
                default = con.raw_expr.as_deref().and_then(|e| e.node.as_ref()).and_then(|n| {
                    match n {
                        Node::AConst(c) => Some(const_value(c)),
                        _ => None,
                    }
                });
                if default.is_none() {
                    unsupported.push("non-constant default".into());
                }
            }
            other => unsupported.push(
                match other {
                    pb::ConstrType::ConstrCheck => "check",
                    pb::ConstrType::ConstrUnique => "unique",
                    pb::ConstrType::ConstrForeign => "references",
                    pb::ConstrType::ConstrExclusion => "exclusion",
                    _ => "constraint",
                }
                .into(),
            ),
        }
    }

    ColumnSpec {
        name: cd.colname.clone(),
        type_name,
        not_null,
        primary_key,
        default,
        unsupported,
    }
}

/// A table-level constraint → TableConstraint. Named constraints land in
/// `Unsupported` (the catalog generates its own names; keeping a user name
/// would lie).
fn table_constraint(con: &pb::Constraint) -> TableConstraint {
    if let Some(named) = named_constraint(con) {
        return TableConstraint::Unsupported(named);
    }
    match con.contype() {
        pb::ConstrType::ConstrPrimary => {
            let mut keys = Vec::with_capacity(con.keys.len());
            for k in &con.keys {
                // k is the WRAPPER Node; its oneof names the column name.
                match k.node.as_ref() {
                    Some(Node::String(s)) => keys.push(s.sval.clone()),
                    _ => return TableConstraint::Unsupported("primary key".into()),
                }
            }
            TableConstraint::PrimaryKey(keys)
        }
        other => TableConstraint::Unsupported(
            match other {
                pb::ConstrType::ConstrCheck => "check",
                pb::ConstrType::ConstrUnique => "unique",
                pb::ConstrType::ConstrForeign => "foreign key",
                pb::ConstrType::ConstrExclusion => "exclusion",
                _ => "constraint",
            }
            .into(),
        ),
    }
}

/// The DROP TABLE lowering: `objects` are name-lists per relation.
/// CASCADE changes semantics → refused; other object kinds → the generic
/// drop refusal.
fn lower_drop_table(drop: &pb::DropStmt) -> Stmt {
    if drop.remove_type() != pb::ObjectType::ObjectTable {
        return Stmt::Unsupported { command: "drop".into() };
    }
    if drop.concurrent {
        return Stmt::Unsupported { command: "drop".into() };
    }
    if drop.behavior() == pb::DropBehavior::DropCascade {
        return Stmt::Unsupported { command: "drop cascade".into() };
    }
    let mut names = Vec::with_capacity(drop.objects.len());
    for obj in &drop.objects {
        // PG 16's DropStmt.objects for relations: each object is a LIST of
        // String name-parts ([name] or [schema, name]) — verified against
        // the live server's parse tree. Non-list shapes refuse honestly.
        let parts = match obj.node.as_ref() {
            Some(Node::List(list)) => list.items.as_slice(),
            _ => return Stmt::Unsupported { command: "drop".into() },
        };
        let mut parts_out: Vec<String> = Vec::with_capacity(parts.len());
        for part in parts {
            // part is the WRAPPER Node; its oneof names the String part.
            match part.node.as_ref() {
                Some(Node::String(s)) => parts_out.push(s.sval.clone()),
                _ => return Stmt::Unsupported { command: "drop".into() },
            }
        }
        let rel = match parts_out.as_slice() {
            [name] => TableRef { schema: None, name: name.clone(), alias: None },
            [schema, name] => {
                TableRef { schema: Some(schema.clone()), name: name.clone(), alias: None }
            }
            _ => return Stmt::Unsupported { command: "drop".into() },
        };
        names.push(rel);
    }
    Stmt::DropTable(DropTable { names, if_exists: drop.missing_ok })
}

/// The EXPLAIN lowering: only query/DML inners are modeled; the planner
/// renders the plan (D3).
fn lower_explain(ex: &pb::ExplainStmt) -> Stmt {
    if !ex.options.is_empty() {
        // EXPLAIN ANALYZE means EXECUTE — refused, never half-modeled.
        return Stmt::Unsupported { command: "explain options".into() };
    }
    let Some(inner_node) = ex.query.as_deref().and_then(|q| q.node.as_ref()) else {
        return Stmt::Unsupported { command: "explain".into() };
    };
    match inner_node {
        Node::SelectStmt(_) | Node::InsertStmt(_) | Node::UpdateStmt(_) | Node::DeleteStmt(_) => {
            Stmt::Explain(Box::new(lower_stmt(&pb::RawStmt {
                stmt: ex.query.clone(),
                stmt_location: 0,
                stmt_len: -1,
            })))
        }
        Node::CreateStmt(_) => Stmt::Unsupported { command: "explain create table".into() },
        _ => Stmt::Unsupported { command: "explain".into() },
    }
}

/// The one CREATE ROLE shape modeled: bare `CREATE ROLE name` (ROLE
/// statement kind, no options, non-empty name). `CREATE USER`/`CREATE
/// GROUP` are distinct grammar productions with different semantics —
/// named refusals, never folded into "create role".
fn lower_create_role(rr: &pb::CreateRoleStmt) -> Stmt {
    let unsupported = |command: &'static str| Stmt::Unsupported { command: command.into() };
    match rr.stmt_type() {
        pb::RoleStmtType::RolestmtRole => match (rr.role.as_str(), rr.options.as_slice()) {
            (name, []) if !name.is_empty() => Stmt::CreateRole { name: name.to_owned() },
            _ => unsupported("create role"),
        },
        pb::RoleStmtType::RolestmtUser => unsupported("create user"),
        pb::RoleStmtType::RolestmtGroup => unsupported("create group"),
        _ => unsupported("create role"),
    }
}

/// The one CREATE DATABASE shape modeled: a non-empty name with a generic
/// `name [= constant]` option list. The grammar accepts any option name —
/// PG validates them in analysis, which this crate deliberately skips —
/// so the caller sees the list as written and refuses unmodeled options
/// itself (silently dropping `OWNER`/`TEMPLATE` would lie about what was
/// created).
fn lower_create_database(db: &pb::CreatedbStmt) -> Stmt {
    let options = db
        .options
        .iter()
        .filter_map(|opt| match opt.node.as_ref() {
            Some(Node::DefElem(d)) => Some(DbOption {
                name: d.defname.clone(),
                value: d.arg.as_deref().and_then(inner).and_then(def_elem_value),
            }),
            _ => None,
        })
        .collect();
    Stmt::CreateDatabase {
        name: db.dbname.clone(),
        options,
    }
}

/// The one ALTER DATABASE shape modeled: `ALTER DATABASE name SET
/// parameter = value` (kind `SET` with exactly one constant argument —
/// PG's `VariableSetStmt` under `AlterDatabaseSetStmt`). RESET, SET
/// DEFAULT, SET FROM CURRENT, and multi-value lists change meaning, so
/// they stay `Unsupported` rather than losing their shape.
fn lower_alter_database_set(a: &pb::AlterDatabaseSetStmt) -> Stmt {
    let unsupported = || Stmt::Unsupported { command: "alter database".into() };
    let Some(set) = &a.setstmt else {
        return unsupported();
    };
    if set.kind() != pb::VariableSetKind::VarSetValue {
        return unsupported();
    }
    // Exactly ONE constant argument — PG answers a multi-value list with
    // 22023 ("SET x takes only one argument"), and a non-constant argument
    // is not the modeled shape. Both refuse; `value: None` would lie about
    // what was set.
    let value = match set.args.as_slice() {
        [one] => match one.node.as_ref() {
            Some(Node::AConst(c)) => Some(const_value(c)),
            _ => return unsupported(),
        },
        _ => return unsupported(),
    };
    if set.name.is_empty() {
        return unsupported();
    }
    Stmt::AlterDatabaseSet {
        name: a.dbname.clone(),
        parameter: set.name.clone(),
        value,
    }
}

/// Transaction statements: plain BEGIN/COMMIT/ROLLBACK are modeled.
/// Isolation/mode options, AND CHAIN (it opens the NEXT transaction with
/// the same characteristics — dropping it would leave the session's txn
/// state silently different from PG's), and two-phase commit are refused
/// as written. SAVEPOINT/RELEASE are 0A000 per the non-goals.
fn lower_transaction(txn: &pb::TransactionStmt) -> Stmt {
    let unsupported = |command: &'static str| Stmt::Unsupported { command: command.into() };
    match txn.kind() {
        TransactionStmtKind::TransStmtBegin | TransactionStmtKind::TransStmtStart => {
            if !txn.options.is_empty() || txn.chain {
                return unsupported("transaction options");
            }
            Stmt::Begin
        }
        TransactionStmtKind::TransStmtCommit => {
            if !txn.options.is_empty() || !txn.gid.is_empty() || txn.chain {
                return unsupported(if txn.chain { "transaction options" } else { "two-phase commit" });
            }
            Stmt::Commit
        }
        TransactionStmtKind::TransStmtRollback => {
            // ROLLBACK TO SAVEPOINT carries the name and options — the
            // savepoint family is 0A000 this milestone.
            if !txn.savepoint_name.is_empty() || !txn.options.is_empty() {
                return unsupported("savepoint");
            }
            if !txn.gid.is_empty() || txn.chain {
                return unsupported(if txn.chain { "transaction options" } else { "two-phase commit" });
            }
            Stmt::Rollback
        }
        TransactionStmtKind::TransStmtSavepoint
        | TransactionStmtKind::TransStmtRelease
        | TransactionStmtKind::TransStmtRollbackTo => unsupported("savepoint"),
        TransactionStmtKind::TransStmtPrepare
        | TransactionStmtKind::TransStmtCommitPrepared
        | TransactionStmtKind::TransStmtRollbackPrepared => unsupported("two-phase commit"),
        _ => unsupported("transaction statement"),
    }
}

/// A DefElem's argument as a constant. PG's option values are grammar
/// literals: strings and bare identifiers arrive as `String` nodes, and
/// createdb option numbers arrive as bare `Integer` nodes (not wrapped in
/// `A_Const`).
fn def_elem_value(arg: &Node) -> Option<Value> {
    match arg {
        Node::AConst(c) => Some(const_value(c)),
        Node::String(s) => Some(Value::Text(s.sval.clone())),
        Node::Integer(i) => Some(Value::Int(i.ival as i64)),
        _ => None,
    }
}

// Parse trees are plain owned data — the runtime hands them to reactor
// tasks (§3.2), so movable-across-threads is a compile-enforced property.
const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<ParseTree>();
    assert_send_sync::<Stmt>();
    assert_send_sync::<ParseError>();
    assert_send_sync::<Expr>();
};

#[cfg(test)]
mod tests {
    use super::*;

    fn one(sql: &str) -> Stmt {
        let tree = parse(sql).expect("parses");
        assert_eq!(tree.stmts().len(), 1);
        tree.stmts()[0].clone()
    }

    fn select_of(stmt: &Stmt) -> &Select {
        match stmt {
            Stmt::Select(sel) => sel,
            other => panic!("not a select: {other:?}"),
        }
    }

    // ---- PA-1: statement goldens ----

    #[test]
    fn select_shapes() {
        assert_eq!(
            one("SELECT * FROM debug_table"),
            Stmt::Select(Select {
                from: Some(TableRef { schema: None, name: "debug_table".into(), alias: None }),
                targets: vec![Target::Star { table: None }],
                filter: None,
                order_by: vec![],
                limit: None,
                offset: None,
            })
        );
        assert_eq!(
            one("select id, val from debug_table"),
            Stmt::Select(Select {
                from: Some(TableRef { schema: None, name: "debug_table".into(), alias: None }),
                targets: vec![
                    Target::Column { table: None, name: "id".into(), alias: None },
                    Target::Column { table: None, name: "val".into(), alias: None },
                ],
                filter: None,
                order_by: vec![],
                limit: None,
                offset: None,
            })
        );
        assert_eq!(
            one("SELECT debug_worker()"),
            Stmt::Select(Select {
                from: None,
                targets: vec![Target::Function { name: "debug_worker".into() }],
                filter: None,
                order_by: vec![],
                limit: None,
                offset: None,
            })
        );
    }

    #[test]
    fn select_qualified_names_and_alias() {
        assert_eq!(
            one("SELECT t.a, t.b AS b2 FROM public.t AS tt"),
            Stmt::Select(Select {
                from: Some(TableRef {
                    schema: Some("public".into()),
                    name: "t".into(),
                    alias: Some("tt".into()),
                }),
                targets: vec![
                    Target::Column { table: Some("t".into()), name: "a".into(), alias: None },
                    Target::Column { table: Some("t".into()), name: "b".into(), alias: Some("b2".into()) },
                ],
                filter: None,
                order_by: vec![],
                limit: None,
                offset: None,
            })
        );
        // t.* is the qualified star.
        let stmt = one("SELECT tt.* FROM public.t AS tt");
        assert_eq!(
            select_of(&stmt).targets,
            vec![Target::Star { table: Some("tt".into()) }]
        );
    }

    #[test]
    fn select_literals_and_params_in_targets() {
        assert_eq!(
            one("SELECT 1, $2"),
            Stmt::Select(Select {
                from: None,
                targets: vec![Target::Const(Value::Int(1)), Target::Param(2)],
                filter: None,
                order_by: vec![],
                limit: None,
                offset: None,
            })
        );
    }

    #[test]
    fn where_full_expressions() {
        let stmt = one(
            "SELECT * FROM t WHERE a = 1 AND b <> 2 OR NOT c IS NULL AND d || e = f + 1",
        );
        let sel = select_of(&stmt);
        // Precedence: (((a=1) AND (b<>2)) OR ((NOT (c IS NULL)) AND ((d||e)=f+1)))
        let expected = Expr::Logic {
            op: LogicOp::Or,
            left: Box::new(Expr::Logic {
                op: LogicOp::And,
                left: Box::new(Expr::Compare {
                    op: CmpOp::Eq,
                    left: Box::new(Expr::Column { table: None, name: "a".into() }),
                    right: Box::new(Expr::Const(Value::Int(1))),
                }),
                right: Box::new(Expr::Compare {
                    op: CmpOp::NotEq,
                    left: Box::new(Expr::Column { table: None, name: "b".into() }),
                    right: Box::new(Expr::Const(Value::Int(2))),
                }),
            }),
            right: Box::new(Expr::Logic {
                op: LogicOp::And,
                left: Box::new(Expr::Not(Box::new(Expr::IsNull {
                    expr: Box::new(Expr::Column { table: None, name: "c".into() }),
                    negate: false,
                }))),
                right: Box::new(Expr::Compare {
                    op: CmpOp::Eq,
                    left: Box::new(Expr::Concat {
                        left: Box::new(Expr::Column { table: None, name: "d".into() }),
                        right: Box::new(Expr::Column { table: None, name: "e".into() }),
                    }),
                    right: Box::new(Expr::Arith {
                        op: ArithOp::Add,
                        left: Box::new(Expr::Column { table: None, name: "f".into() }),
                        right: Box::new(Expr::Const(Value::Int(1))),
                    }),
                }),
            }),
        };
        assert_eq!(sel.filter, Some(expected));
    }

    #[test]
    fn where_parens_override_precedence() {
        let stmt = one("SELECT * FROM t WHERE (a = 1 OR b = 2) AND c = 3");
        let sel = select_of(&stmt);
        let expected = Expr::Logic {
            op: LogicOp::And,
            left: Box::new(Expr::Logic {
                op: LogicOp::Or,
                left: Box::new(Expr::Compare {
                    op: CmpOp::Eq,
                    left: Box::new(Expr::Column { table: None, name: "a".into() }),
                    right: Box::new(Expr::Const(Value::Int(1))),
                }),
                right: Box::new(Expr::Compare {
                    op: CmpOp::Eq,
                    left: Box::new(Expr::Column { table: None, name: "b".into() }),
                    right: Box::new(Expr::Const(Value::Int(2))),
                }),
            }),
            right: Box::new(Expr::Compare {
                op: CmpOp::Eq,
                left: Box::new(Expr::Column { table: None, name: "c".into() }),
                right: Box::new(Expr::Const(Value::Int(3))),
            }),
        };
        assert_eq!(sel.filter, Some(expected));
    }

    #[test]
    fn where_arithmetic_and_params() {
        let stmt = one("SELECT * FROM t WHERE a + b * 2 >= $1");
        let sel = select_of(&stmt);
        // b * 2 binds first; a + (b*2) >= $1.
        let expected = Expr::Compare {
            op: CmpOp::Ge,
            left: Box::new(Expr::Arith {
                op: ArithOp::Add,
                left: Box::new(Expr::Column { table: None, name: "a".into() }),
                right: Box::new(Expr::Arith {
                    op: ArithOp::Mul,
                    left: Box::new(Expr::Column { table: None, name: "b".into() }),
                    right: Box::new(Expr::Const(Value::Int(2))),
                }),
            }),
            right: Box::new(Expr::Param(1)),
        };
        assert_eq!(sel.filter, Some(expected));
    }

    #[test]
    fn where_unmodeled_ops_are_unsupported() {
        // IS DISTINCT FROM is an AExpr with a non-op kind → Unsupported.
        let stmt = one("SELECT * FROM t WHERE a IS DISTINCT FROM b");
        let sel = select_of(&stmt);
        assert_eq!(sel.filter, Some(Expr::Unsupported));
    }

    #[test]
    fn order_by_shapes() {
        let stmt = one(
            "SELECT * FROM t ORDER BY a DESC, b ASC, 2, c LIMIT 5 OFFSET 2",
        );
        let sel = select_of(&stmt);
        assert_eq!(
            sel.order_by,
            vec![
                OrderKey { key: OrderExpr::Column { table: None, name: "a".into() }, desc: true },
                OrderKey { key: OrderExpr::Column { table: None, name: "b".into() }, desc: false },
                OrderKey { key: OrderExpr::Ordinal(2), desc: false },
                OrderKey { key: OrderExpr::Column { table: None, name: "c".into() }, desc: false },
            ]
        );
        assert_eq!(sel.limit, Some(LimitValue::Const(5)));
        assert_eq!(sel.offset, Some(LimitValue::Const(2)));
    }

    #[test]
    fn limit_param_and_negative_constant() {
        let stmt = one("SELECT * FROM t LIMIT $1 OFFSET -3");
        let sel = select_of(&stmt);
        assert_eq!(sel.limit, Some(LimitValue::Param(1)));
        // PG folds unary minus on the constant; negatives are refused
        // DOWNSTREAM (2201W/2201X), not here.
        assert_eq!(sel.offset, Some(LimitValue::Const(-3)));
    }

    #[test]
    fn explicit_nulls_ordering_is_refused() {
        assert_eq!(
            one("SELECT * FROM t ORDER BY a NULLS FIRST"),
            Stmt::Unsupported { command: "select".into() }
        );
    }

    #[test]
    fn insert_multi_row_column_list_params_and_default() {
        assert_eq!(
            one("INSERT INTO t (a, b) VALUES (1, 'x'), ($1, DEFAULT), (3, 'z')"),
            Stmt::Insert(Insert {
                table: TableRef { schema: None, name: "t".into(), alias: None },
                columns: Some(vec!["a".into(), "b".into()]),
                rows: vec![
                    vec![InsertValue::Const(Value::Int(1)), InsertValue::Const(Value::Text("x".into()))],
                    vec![InsertValue::Param(1), InsertValue::Default],
                    vec![InsertValue::Const(Value::Int(3)), InsertValue::Const(Value::Text("z".into()))],
                ],
            })
        );
    }

    #[test]
    fn insert_default_values_shape() {
        assert_eq!(
            one("INSERT INTO t DEFAULT VALUES"),
            Stmt::Insert(Insert {
                table: TableRef { schema: None, name: "t".into(), alias: None },
                columns: None,
                rows: vec![vec![]],
            })
        );
    }

    #[test]
    fn insert_escaped_quote_roundtrip() {
        assert_eq!(
            one("INSERT INTO debug_table VALUES (1, 'it''s')"),
            Stmt::Insert(Insert {
                table: TableRef { schema: None, name: "debug_table".into(), alias: None },
                columns: None,
                rows: vec![vec![
                    InsertValue::Const(Value::Int(1)),
                    InsertValue::Const(Value::Text("it's".into())),
                ]],
            })
        );
    }

    #[test]
    fn insert_unmodeled_clauses_refused() {
        assert_eq!(
            one("INSERT INTO t VALUES (1) RETURNING id"),
            Stmt::Unsupported { command: "insert".into() }
        );
        assert_eq!(
            one("INSERT INTO t SELECT * FROM u"),
            Stmt::Unsupported { command: "insert".into() }
        );
        assert_eq!(
            one("INSERT INTO t VALUES (1) ON CONFLICT DO NOTHING"),
            Stmt::Unsupported { command: "insert".into() }
        );
    }

    #[test]
    fn update_shapes() {
        assert_eq!(
            one("UPDATE t SET a = 1, b = 'x' WHERE c = 2"),
            Stmt::Update(Update {
                table: TableRef { schema: None, name: "t".into(), alias: None },
                assignments: vec![
                    Assignment { column: "a".into(), value: Expr::Const(Value::Int(1)) },
                    Assignment { column: "b".into(), value: Expr::Const(Value::Text("x".into())) },
                ],
                filter: Some(Expr::Compare {
                    op: CmpOp::Eq,
                    left: Box::new(Expr::Column { table: None, name: "c".into() }),
                    right: Box::new(Expr::Const(Value::Int(2))),
                }),
            })
        );
        // No WHERE.
        assert_eq!(
            one("UPDATE t SET a = 1"),
            Stmt::Update(Update {
                table: TableRef { schema: None, name: "t".into(), alias: None },
                assignments: vec![Assignment {
                    column: "a".into(),
                    value: Expr::Const(Value::Int(1)),
                }],
                filter: None,
            })
        );
    }

    #[test]
    fn update_unmodeled_refused() {
        assert_eq!(
            one("UPDATE t SET a = 1 FROM u WHERE x = y RETURNING a"),
            Stmt::Unsupported { command: "update".into() }
        );
    }

    #[test]
    fn delete_shape() {
        assert_eq!(
            one("DELETE FROM t WHERE a = 1"),
            Stmt::Delete(Delete {
                table: TableRef { schema: None, name: "t".into(), alias: None },
                filter: Some(Expr::Compare {
                    op: CmpOp::Eq,
                    left: Box::new(Expr::Column { table: None, name: "a".into() }),
                    right: Box::new(Expr::Const(Value::Int(1))),
                }),
            })
        );
        // USING/RETURNING refused.
        assert_eq!(
            one("DELETE FROM t USING u WHERE t.a = u.a RETURNING *"),
            Stmt::Unsupported { command: "delete".into() }
        );
    }

    #[test]
    fn create_table_shapes() {
        assert_eq!(
            one("CREATE TABLE t (a int4 PRIMARY KEY, b text NOT NULL, c bool DEFAULT true)"),
            Stmt::CreateTable(CreateTable {
                table: TableRef { schema: None, name: "t".into(), alias: None },
                columns: vec![
                    ColumnSpec {
                        name: "a".into(),
                        type_name: "int4".into(),
                        not_null: true,
                        primary_key: true,
                        default: None,
                        unsupported: vec![],
                    },
                    ColumnSpec {
                        name: "b".into(),
                        type_name: "text".into(),
                        not_null: true,
                        primary_key: false,
                        default: None,
                        unsupported: vec![],
                    },
                    ColumnSpec {
                        name: "c".into(),
                        type_name: "bool".into(),
                        not_null: false,
                        primary_key: false,
                        default: Some(Value::Bool(true)),
                        unsupported: vec![],
                    },
                ],
                table_constraints: vec![],
            })
        );
    }

    #[test]
    fn create_table_table_level_pk_and_unsupported() {
        let stmt = one(
            "CREATE TABLE t (a int4, b int4, PRIMARY KEY (a, b), CHECK (a > 0))",
        );
        let ct = match stmt {
            Stmt::CreateTable(ct) => ct,
            other => panic!("not a create table: {other:?}"),
        };
        assert_eq!(ct.columns.len(), 2);
        assert_eq!(
            ct.table_constraints,
            vec![
                TableConstraint::PrimaryKey(vec!["a".into(), "b".into()]),
                TableConstraint::Unsupported("check".into()),
            ]
        );
    }

    #[test]
    fn create_table_unmodeled_surfaces_refuse() {
        // A named constraint would be overridden by the catalog's generated
        // name — surfaced as an unsupported table constraint, never dropped.
        let stmt = one("CREATE TABLE t (a int4, CONSTRAINT pk PRIMARY KEY (a))");
        match stmt {
            Stmt::CreateTable(ct) => {
                assert_eq!(
                    ct.table_constraints,
                    vec![TableConstraint::Unsupported("named constraint pk".into())]
                );
            }
            other => panic!("not a create table: {other:?}"),
        }
        // IF NOT EXISTS.
        assert_eq!(
            one("CREATE TABLE IF NOT EXISTS t (a int4)"),
            Stmt::Unsupported { command: "create table".into() }
        );
        // Storage parameters / inheritance.
        assert_eq!(
            one("CREATE TABLE t (a int4) WITH (fillfactor = 70)"),
            Stmt::Unsupported { command: "create table".into() }
        );
        // Typemods change the type — surfaced in the column's `unsupported`
        // (the caller refuses), never silently dropped.
        let stmt = one("CREATE TABLE t (a varchar(50))");
        match stmt {
            Stmt::CreateTable(ct) => {
                assert_eq!(ct.columns[0].unsupported, vec![String::from("typemod")]);
            }
            other => panic!("not a create table: {other:?}"),
        }
        // CHECK on a column.
        let stmt = one("CREATE TABLE t (a int4 CHECK (a > 0))");
        match stmt {
            Stmt::CreateTable(ct) => {
                assert_eq!(ct.columns[0].unsupported, vec![String::from("check")]);
            }
            other => panic!("not a create table: {other:?}"),
        }
    }

    #[test]
    fn drop_table_shapes() {
        assert_eq!(
            one("DROP TABLE t"),
            Stmt::DropTable(DropTable {
                names: vec![TableRef { schema: None, name: "t".into(), alias: None }],
                if_exists: false,
            })
        );
        assert_eq!(
            one("DROP TABLE IF EXISTS a, public.b"),
            Stmt::DropTable(DropTable {
                names: vec![
                    TableRef { schema: None, name: "a".into(), alias: None },
                    TableRef { schema: Some("public".into()), name: "b".into(), alias: None },
                ],
                if_exists: true,
            })
        );
        // CASCADE changes semantics — refused.
        assert_eq!(
            one("DROP TABLE t CASCADE"),
            Stmt::Unsupported { command: "drop cascade".into() }
        );
        // DROP INDEX is not the table shape — generic drop refusal.
        assert_eq!(
            one("DROP INDEX i"),
            Stmt::Unsupported { command: "drop".into() }
        );
    }

    #[test]
    fn explain_wraps_queries_only() {
        let inner_sel = Stmt::Select(Select {
            from: Some(TableRef { schema: None, name: "t".into(), alias: None }),
            targets: vec![Target::Star { table: None }],
            filter: None,
            order_by: vec![],
            limit: None,
            offset: None,
        });
        assert_eq!(one("EXPLAIN SELECT * FROM t"), Stmt::Explain(Box::new(inner_sel)));
        // EXPLAIN CREATE TABLE: PG's own grammar refuses it (EXPLAIN takes
        // explainable statements only) — the honest shape is the ParseError.
        assert!(parse("EXPLAIN CREATE TABLE t (a int4)").is_err());
        // EXPLAIN ANALYZE — refused (it executes).
        assert_eq!(
            one("EXPLAIN ANALYZE SELECT * FROM t"),
            Stmt::Unsupported { command: "explain options".into() }
        );
    }

    // ---- Debug-era statements unchanged ----

    #[test]
    fn create_role_bare_form_models_the_name() {
        assert_eq!(one("CREATE ROLE alice"), Stmt::CreateRole { name: "alice".into() });
        assert_eq!(one("create role bob"), Stmt::CreateRole { name: "bob".into() });
        assert_eq!(one(r#"CREATE ROLE "Mixed""#), Stmt::CreateRole { name: "Mixed".into() });
    }

    #[test]
    fn create_role_variants_outside_the_slice_name_their_command() {
        assert_eq!(
            one("CREATE ROLE alice WITH LOGIN"),
            Stmt::Unsupported { command: "create role".into() }
        );
        assert_eq!(
            one("CREATE USER alice"),
            Stmt::Unsupported { command: "create user".into() }
        );
        assert_eq!(
            one("CREATE GROUP staff"),
            Stmt::Unsupported { command: "create group".into() }
        );
    }

    #[test]
    fn create_database_bare_and_with_numa_affinity() {
        assert_eq!(
            one("CREATE DATABASE oltp_prod WITH numa_affinity = 'single'"),
            Stmt::CreateDatabase {
                name: "oltp_prod".into(),
                options: vec![DbOption {
                    name: "numa_affinity".into(),
                    value: Some(Value::Text("single".into())),
                }],
            }
        );
        assert_eq!(
            one("CREATE DATABASE plain"),
            Stmt::CreateDatabase { name: "plain".into(), options: vec![] }
        );
    }

    #[test]
    fn alter_database_set_models_the_affinity_parameter() {
        assert_eq!(
            one("ALTER DATABASE oltp_prod SET numa_affinity = 'cross'"),
            Stmt::AlterDatabaseSet {
                name: "oltp_prod".into(),
                parameter: "numa_affinity".into(),
                value: Some(Value::Text("cross".into())),
            }
        );
        assert_eq!(
            one("ALTER DATABASE oltp_prod RESET numa_affinity"),
            Stmt::Unsupported { command: "alter database".into() }
        );
    }

    #[test]
    fn transaction_statements() {
        assert_eq!(one("BEGIN"), Stmt::Begin);
        assert_eq!(one("begin"), Stmt::Begin);
        assert_eq!(one("START TRANSACTION"), Stmt::Begin);
        assert_eq!(one("BEGIN WORK"), Stmt::Begin);
        assert_eq!(one("COMMIT"), Stmt::Commit);
        assert_eq!(one("END"), Stmt::Commit);
        assert_eq!(one("ROLLBACK"), Stmt::Rollback);
        assert_eq!(one("ABORT"), Stmt::Rollback);
        // Isolation/mode options change semantics — refused as written.
        assert_eq!(
            one("START TRANSACTION ISOLATION LEVEL SERIALIZABLE"),
            Stmt::Unsupported { command: "transaction options".into() }
        );
        // SAVEPOINT — 0A000 per the non-goals.
        assert_eq!(
            one("SAVEPOINT sp1"),
            Stmt::Unsupported { command: "savepoint".into() }
        );
        assert_eq!(
            one("ROLLBACK TO SAVEPOINT sp1"),
            Stmt::Unsupported { command: "savepoint".into() }
        );
    }

    #[test]
    fn parsed_but_unmodeled_names_the_command() {
        // DROP TABLE is modeled now (slice 5) — the unmodeled list has
        // other shapes (DROP INDEX etc.).
        assert_eq!(
            one("SELECT * FROM a UNION SELECT * FROM b"),
            Stmt::Unsupported { command: "select".into() }
        );
        assert_eq!(
            one("SELECT * FROM t GROUP BY x"),
            Stmt::Unsupported { command: "select".into() }
        );
        assert_eq!(
            one("SELECT * FROM a JOIN b ON a.x = b.y"),
            Stmt::Unsupported { command: "select".into() }
        );
        assert_eq!(
            one("SELECT * FROM t WHERE EXISTS (SELECT 1)"),
            Stmt::Select(Select {
                from: Some(TableRef { schema: None, name: "t".into(), alias: None }),
                targets: vec![Target::Star { table: None }],
                filter: Some(Expr::Unsupported),
                order_by: vec![],
                limit: None,
                offset: None,
            })
        );
    }

    #[test]
    fn syntax_errors_carry_pg_text() {
        let err = parse("SELEC 1").expect_err("syntax error");
        assert!(err.message.contains("syntax error"), "{err:?}");
        assert!(err.message.contains("SELEC"), "{err:?}");
    }

    #[test]
    fn empty_and_comment_only() {
        let tree = parse("   ").expect("parses");
        assert!(tree.stmts().is_empty());
        let tree = parse("-- just a comment\n").expect("parses");
        assert!(tree.stmts().is_empty());
    }

    #[test]
    fn quoted_keyword_column_stays_a_column() {
        assert_eq!(
            one(r#"SELECT "user" FROM t"#),
            Stmt::Select(Select {
                from: Some(TableRef { schema: None, name: "t".into(), alias: None }),
                targets: vec![Target::Column { table: None, name: "user".into(), alias: None }],
                filter: None,
                order_by: vec![],
                limit: None,
                offset: None,
            })
        );
    }

    // ---- PA-3: parse errors carry PG's text ----

    #[test]
    fn parse_error_names_the_token() {
        let err = parse("SELECT * FROM WHERE").expect_err("syntax error");
        assert!(err.message.contains("syntax error at or near"), "{err:?}");
    }

    // ---- Round-1 review fixes: regression pins ----

    #[test]
    fn parse_error_carries_position() {
        // PG's caret offset rides through so the wire layer can render it.
        let err = parse("SELEC 1").expect_err("syntax error");
        assert_eq!(err.position, Some(1), "{err:?}");
    }

    #[test]
    fn not_over_compare_and_is_not_null() {
        let stmt = one("SELECT * FROM t WHERE NOT a = 1 AND b IS NOT NULL");
        let sel = select_of(&stmt);
        // AND (NOT (a=1)) (b IS NOT NULL).
        assert_eq!(
            sel.filter,
            Some(Expr::Logic {
                op: LogicOp::And,
                left: Box::new(Expr::Not(Box::new(Expr::Compare {
                    op: CmpOp::Eq,
                    left: Box::new(Expr::Column { table: None, name: "a".into() }),
                    right: Box::new(Expr::Const(Value::Int(1))),
                }))),
                right: Box::new(Expr::IsNull {
                    expr: Box::new(Expr::Column { table: None, name: "b".into() }),
                    negate: true,
                }),
            })
        );
    }

    #[test]
    fn column_column_and_qualified_compares() {
        let stmt = one("SELECT * FROM t WHERE a = b AND t.c = 1");
        let sel = select_of(&stmt);
        assert_eq!(
            sel.filter,
            Some(Expr::Logic {
                op: LogicOp::And,
                left: Box::new(Expr::Compare {
                    op: CmpOp::Eq,
                    left: Box::new(Expr::Column { table: None, name: "a".into() }),
                    right: Box::new(Expr::Column { table: None, name: "b".into() }),
                }),
                right: Box::new(Expr::Compare {
                    op: CmpOp::Eq,
                    left: Box::new(Expr::Column { table: Some("t".into()), name: "c".into() }),
                    right: Box::new(Expr::Const(Value::Int(1))),
                }),
            })
        );
    }

    #[test]
    fn param_arithmetic_in_filter() {
        let stmt = one("SELECT * FROM t WHERE $1 + $2 = $3");
        let sel = select_of(&stmt);
        assert_eq!(
            sel.filter,
            Some(Expr::Compare {
                op: CmpOp::Eq,
                left: Box::new(Expr::Arith {
                    op: ArithOp::Add,
                    left: Box::new(Expr::Param(1)),
                    right: Box::new(Expr::Param(2)),
                }),
                right: Box::new(Expr::Param(3)),
            })
        );
    }

    #[test]
    fn typed_literal_is_unsupported() {
        // `::int4` is a TypeCast — unmodeled. In a target the whole target
        // is Unsupported; in a filter the cast lands as the comparison's
        // operand (the comparison shape is modeled, its operand is not).
        let stmt = one("SELECT '42'::int4 FROM t WHERE a = 'x'::text");
        let sel = select_of(&stmt);
        assert_eq!(sel.targets, vec![Target::Unsupported]);
        assert_eq!(
            sel.filter,
            Some(Expr::Compare {
                op: CmpOp::Eq,
                left: Box::new(Expr::Column { table: None, name: "a".into() }),
                right: Box::new(Expr::Unsupported),
            })
        );
    }

    #[test]
    fn unsupported_command_names_pin_short_names() {
        assert_eq!(one("SET search_path = public"), Stmt::Unsupported { command: "set".into() });
        assert_eq!(
            one("COPY t TO STDOUT"),
            Stmt::Unsupported { command: "copy".into() }
        );
    }

    #[test]
    fn explain_wraps_dml() {
        let ins = one("EXPLAIN INSERT INTO t VALUES (1)");
        match &ins {
            Stmt::Explain(inner) => assert!(matches!(inner.as_ref(), Stmt::Insert(_)), "{ins:?}"),
            other => panic!("not an explain: {other:?}"),
        }
        let upd = one("EXPLAIN UPDATE t SET a = 1");
        match &upd {
            Stmt::Explain(inner) => assert!(matches!(inner.as_ref(), Stmt::Update(_)), "{upd:?}"),
            other => panic!("not an explain: {other:?}"),
        }
        let del = one("EXPLAIN DELETE FROM t");
        match &del {
            Stmt::Explain(inner) => assert!(matches!(inner.as_ref(), Stmt::Delete(_)), "{del:?}"),
            other => panic!("not an explain: {other:?}"),
        }
    }

    /// F1: PG's select_clause accepts ORDER BY/LIMIT/OFFSET on the bare
    /// VALUES — they change WHICH rows are written, so dropping them would
    /// write more rows than PG does. Refused, never dropped.
    #[test]
    fn insert_values_order_limit_offset_refuse() {
        assert_eq!(
            one("INSERT INTO t VALUES (1), (2) LIMIT 1"),
            Stmt::Unsupported { command: "insert".into() }
        );
        assert_eq!(
            one("INSERT INTO t VALUES (1), (2) OFFSET 1"),
            Stmt::Unsupported { command: "insert".into() }
        );
        assert_eq!(
            one("INSERT INTO t VALUES (1), (2) ORDER BY 1 LIMIT 1"),
            Stmt::Unsupported { command: "insert".into() }
        );
    }

    /// F2: LIMIT ALL arrives as a NULL A_Const and means no limit
    /// (design §15.7 PL-3) — not an unmodeled shape.
    #[test]
    fn limit_all_means_no_limit() {
        let stmt = one("SELECT * FROM t LIMIT ALL");
        let sel = select_of(&stmt);
        assert_eq!(sel.limit, None);
        assert_eq!(sel.offset, None);
    }

    /// F3: TEMP/UNLOGGED change the object's kind — creating a permanent
    /// table for them would be an object-kind lie.
    #[test]
    fn temp_and_unlogged_tables_refuse() {
        assert_eq!(
            one("CREATE TEMP TABLE t (a int4)"),
            Stmt::Unsupported { command: "create table".into() }
        );
        assert_eq!(
            one("CREATE UNLOGGED TABLE t (a int4)"),
            Stmt::Unsupported { command: "create table".into() }
        );
    }

    /// F5: top-level VALUES is a data-returning statement — lowering it as
    /// an empty select would erase the statement's content from the view.
    #[test]
    fn bare_values_statement_refuses() {
        assert_eq!(one("VALUES (1), (2)"), Stmt::Unsupported { command: "values".into() });
    }

    /// F6: ONLY narrows to one table — inheritance semantics are unmodeled,
    /// so the keyword is refused, never dropped.
    #[test]
    fn only_scoping_refuses() {
        assert_eq!(
            one("SELECT * FROM ONLY t"),
            Stmt::Unsupported { command: "select".into() }
        );
        assert_eq!(
            one("UPDATE ONLY t SET a = 1"),
            Stmt::Unsupported { command: "update".into() }
        );
        assert_eq!(
            one("DELETE FROM ONLY t"),
            Stmt::Unsupported { command: "delete".into() }
        );
    }

    /// F7: AND CHAIN opens the next transaction with the same
    /// characteristics — dropping it would leave the session's txn state
    /// silently different from PG's.
    #[test]
    fn and_chain_refuses() {
        assert_eq!(
            one("COMMIT AND CHAIN"),
            Stmt::Unsupported { command: "transaction options".into() }
        );
        assert_eq!(
            one("ROLLBACK AND CHAIN"),
            Stmt::Unsupported { command: "transaction options".into() }
        );
    }

    /// F8: a non-pg_catalog schema qualifier names a specific type object —
    /// resolving the bare name could pick a different type than written.
    #[test]
    fn schema_qualified_type_names_refuse() {
        let stmt = one("CREATE TABLE t (a public.mytype)");
        let Stmt::CreateTable(ct) = stmt else {
            panic!("not a create table: {stmt:?}")
        };
        assert_eq!(ct.columns[0].unsupported, vec!["qualified type name".to_owned()]);
        // pg_catalog. is PG's canonical spelling — folds cleanly.
        let stmt = one("CREATE TABLE t (a pg_catalog.int4)");
        let Stmt::CreateTable(ct) = stmt else {
            panic!("not a create table: {stmt:?}")
        };
        assert!(ct.columns[0].unsupported.is_empty());
        assert_eq!(ct.columns[0].type_name, "int4");
    }

    /// F11: out-of-range ordinals ride through — the ANALYZER answers
    /// 42P10; refusing at parse time would mislabel a validation error as
    /// a feature gap.
    #[test]
    fn out_of_range_ordinal_rides_through() {
        let stmt = one("SELECT * FROM t ORDER BY 0");
        let sel = select_of(&stmt);
        assert_eq!(sel.order_by[0].key, OrderExpr::Ordinal(0));
        let stmt = one("SELECT * FROM t ORDER BY 70000");
        let sel = select_of(&stmt);
        assert_eq!(sel.order_by[0].key, OrderExpr::Ordinal(70000));
    }

    /// F12: PG folds unary minus into the constant; operator expressions
    /// in LIMIT/OFFSET are refused, never mis-lowered (`LIMIT 2-1` used to
    /// lower as `Const(-1)` — the wrong write and the wrong read).
    #[test]
    fn limit_arithmetic_refuses() {
        assert_eq!(
            one("SELECT * FROM t LIMIT 2-1"),
            Stmt::Unsupported { command: "select".into() }
        );
        assert_eq!(
            one("SELECT * FROM t LIMIT +5"),
            Stmt::Unsupported { command: "select".into() }
        );
    }

    // ---- Round-2 review fixes: regression pins ----

    /// B1: WITH TIES returns MORE rows than the count when ties exist —
    /// lowering it as plain LIMIT would masquerade. ONLY is the same COUNT
    /// semantics as LIMIT and stays accepted (probe: both carry
    /// LimitOption::Count).
    #[test]
    fn fetch_first_with_ties_refuses_but_only_is_limit() {
        assert_eq!(
            one("SELECT * FROM t ORDER BY a FETCH FIRST 5 ROWS WITH TIES"),
            Stmt::Unsupported { command: "select".into() }
        );
        let stmt = one("SELECT * FROM t FETCH FIRST 5 ROWS ONLY");
        let sel = select_of(&stmt);
        assert_eq!(sel.limit, Some(LimitValue::Const(5)));
        let stmt = one("SELECT * FROM t LIMIT 5");
        let sel = select_of(&stmt);
        assert_eq!(sel.limit, Some(LimitValue::Const(5)));
    }

    /// B4: a catalog qualifier (`postgres.public.t`) is a cross-database
    /// reference — PG refuses it; a view with the catalog silently dropped
    /// would resolve by the wrong scope.
    #[test]
    fn catalog_qualified_refs_refuse() {
        assert_eq!(
            one("SELECT * FROM postgres.public.t"),
            Stmt::Unsupported { command: "select".into() }
        );
        assert_eq!(
            one("INSERT INTO postgres.public.t VALUES (1)"),
            Stmt::Unsupported { command: "insert".into() }
        );
        assert_eq!(
            one("UPDATE postgres.public.t SET a = 1"),
            Stmt::Unsupported { command: "update".into() }
        );
        assert_eq!(
            one("CREATE TABLE postgres.public.t (a int4)"),
            Stmt::Unsupported { command: "create table".into() }
        );
    }

    /// B5: an alias with column renames changes what the columns are
    /// CALLED (`t AS a(x, y)` — PG answers by x, y); dropping the renames
    /// would bind the base names.
    #[test]
    fn alias_column_renames_refuse() {
        assert_eq!(
            one("SELECT * FROM t AS a(x, y)"),
            Stmt::Unsupported { command: "select".into() }
        );
        // A plain alias stays modeled.
        let stmt = one("SELECT * FROM t AS a");
        let sel = select_of(&stmt);
        assert_eq!(sel.from, Some(TableRef { schema: None, name: "t".into(), alias: Some("a".into()) }));
    }

    /// B6+B7: an array type is a DIFFERENT type than the scalar, and the
    /// TOAST-facing knobs are surfaces this engine does not have — all
    /// surface in `unsupported` rather than vanishing.
    #[test]
    fn array_and_toast_columns_surface() {
        let stmt = one("CREATE TABLE t (a int4[], b int4 STORAGE PLAIN, c text COMPRESSION lz4)");
        let Stmt::CreateTable(ct) = stmt else {
            panic!("not a create table: {stmt:?}")
        };
        assert_eq!(ct.columns[0].unsupported, vec!["array type".to_owned()]);
        assert_eq!(ct.columns[1].unsupported, vec!["storage".to_owned()]);
        assert_eq!(ct.columns[2].unsupported, vec!["compression".to_owned()]);
    }

    /// B8: multi-value SET arguments — PG answers 22023 ("takes only one
    /// argument"); `value: None` would lie about what was set.
    #[test]
    fn alter_database_multi_value_set_refuses() {
        assert_eq!(
            one("ALTER DATABASE d SET p = 1, 2"),
            Stmt::Unsupported { command: "alter database".into() }
        );
    }

    // ---- Spec-audit fixes: regression pins ----

    /// OFFSET NULL evaluates as OFFSET 0 — PG's documented LIMIT-clause
    /// law ("if start evaluates to NULL, it is treated the same as
    /// OFFSET 0"). LIMIT NULL is the same law (F2's LIMIT ALL filter).
    #[test]
    fn null_limit_and_offset_ride_through() {
        let stmt = one("SELECT * FROM t OFFSET NULL");
        let sel = select_of(&stmt);
        assert_eq!(sel.offset, None);
        let stmt = one("SELECT * FROM t LIMIT NULL OFFSET 1");
        let sel = select_of(&stmt);
        assert_eq!(sel.limit, None);
        assert_eq!(sel.offset, Some(LimitValue::Const(1)));
    }

    /// serial/smallserial/bigserial are not true types — PG expands them
    /// to integer + NOT NULL + DEFAULT nextval(seq) at analysis. The view
    /// flags the name; the caller refuses 0A000 rather than creating a
    /// column without the default and nullability PG gives.
    #[test]
    fn serial_family_flags() {
        for ty in ["serial", "smallserial", "bigserial"] {
            let stmt = one(&format!("CREATE TABLE t (a {ty})"));
            let Stmt::CreateTable(ct) = stmt else {
                panic!("not a create table: {stmt:?}")
            };
            assert_eq!(ct.columns[0].unsupported, vec!["serial type".to_owned()], "{ty}");
        }
    }
}
