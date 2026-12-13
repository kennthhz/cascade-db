//! Lexical statement splitting (FR-3.1): dollar quotes (`$$…$$`,
//! `$tag$…$tag$`; `$1` positional refs are not openers), `E''` backslash
//! escapes, quoted identifiers, `--` line comments, and nested `/* … */`
//! block comments. Empty fragments are dropped — an all-empty batch
//! answers exactly one EmptyQueryResponse, and `stmt;;` answers nothing
//! for its tail (PG-faithful).
//!
//! Ported verbatim from the runtime's debug SQL front end (the migration's
//! engine half) so the session layer splits identically.

pub fn split_statements(sql: &str) -> Vec<String> {
    #[derive(PartialEq)]
    enum St {
        Normal,
        /// Inside `'…'`; `escapes` = opened by an `E` marker, so `\`
        /// escapes the next character.
        Single,
        /// Inside `"…"` (a quoted identifier).
        Double,
        /// Inside a dollar quote; `tag` is the full opener (`$tag$`), the
        /// only sequence that closes it.
        Dollar,
        /// Inside `-- …` until end of line.
        Line,
        /// Inside `/* … */`, nesting-aware.
        Block,
    }

    // Is the accumulated text ending in a standalone `E`/`e` (the escape
    // string marker)? A quote directly after one opens a backslash-
    // sensitive string; after `SEA` or a space it opens a plain one.
    fn ends_with_escape_marker(cur: &str) -> bool {
        let mut chars = cur.chars().rev();
        match chars.next() {
            Some('E') | Some('e') => match chars.next() {
                None => true,
                Some(prev) => !(prev.is_alphanumeric() || prev == '_' || prev == '$'),
            },
            _ => false,
        }
    }

    let mut out = Vec::new();
    let mut cur = String::new();
    // True once this fragment has held a non-whitespace, non-comment
    // character — the only fragments worth a parse round-trip.
    let mut has_stmt = false;
    let mut st = St::Normal;
    let mut escapes = false;
    let mut dollar_tag = String::new();
    let mut depth = 0usize;
    let mut it = sql.chars().peekable();
    while let Some(c) = it.next() {
        match st {
            St::Normal => match c {
                '\'' => {
                    escapes = ends_with_escape_marker(&cur);
                    cur.push(c);
                    has_stmt = true;
                    st = St::Single;
                }
                '"' => {
                    cur.push(c);
                    has_stmt = true;
                    st = St::Double;
                }
                '-' if it.peek() == Some(&'-') => {
                    it.next();
                    cur.push_str("--");
                    st = St::Line;
                }
                '/' if it.peek() == Some(&'*') => {
                    it.next();
                    cur.push_str("/*");
                    depth = 1;
                    st = St::Block;
                }
                ';' => {
                    // The terminator ends the fragment — pushed only when
                    // it carried content (PG drops empty statements).
                    if has_stmt {
                        out.push(std::mem::take(&mut cur));
                    } else {
                        cur.clear();
                    }
                    has_stmt = false;
                }
                '$' => {
                    // Dollar-quote opener probe: `$$` or `$tag$` with an
                    // identifier tag. `$1…` is a positional reference, not
                    // an opener.
                    let mut tag = String::from("$");
                    let mut opener = false;
                    loop {
                        match it.peek().copied() {
                            Some('$') => {
                                it.next();
                                tag.push('$');
                                opener = true;
                                break;
                            }
                            Some(ch) if ch.is_alphanumeric() || ch == '_' => {
                                if tag.len() == 1 && !ch.is_alphabetic() && ch != '_' {
                                    break;
                                }
                                it.next();
                                tag.push(ch);
                            }
                            _ => break,
                        }
                    }
                    cur.push_str(&tag);
                    if opener {
                        has_stmt = true;
                        dollar_tag = tag;
                        st = St::Dollar;
                    } else if tag.len() > 1 {
                        has_stmt = true;
                    }
                }
                c if c.is_whitespace() => cur.push(c),
                c => {
                    cur.push(c);
                    has_stmt = true;
                }
            },
            St::Single => {
                cur.push(c);
                if escapes && c == '\\' {
                    // The escaped character is data even when it is a
                    // quote or another backslash.
                    if let Some(next) = it.next() {
                        cur.push(next);
                    }
                } else if c == '\'' {
                    st = St::Normal;
                }
            }
            St::Double => {
                cur.push(c);
                if c == '"' {
                    st = St::Normal;
                }
            }
            St::Dollar => {
                cur.push(c);
                if cur.ends_with(&dollar_tag) {
                    st = St::Normal;
                }
            }
            St::Line => {
                cur.push(c);
                if c == '\n' {
                    st = St::Normal;
                }
            }
            St::Block => {
                if c == '*' && it.peek() == Some(&'/') {
                    it.next();
                    cur.push_str("*/");
                    depth -= 1;
                    if depth == 0 {
                        st = St::Normal;
                    }
                } else if c == '/' && it.peek() == Some(&'*') {
                    it.next();
                    cur.push_str("/*");
                    depth += 1;
                } else {
                    cur.push(c);
                }
            }
        }
    }
    if has_stmt {
        out.push(cur);
    }
    out
}
