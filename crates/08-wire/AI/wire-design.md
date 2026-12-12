# 08-wire: Component Design (`cascade-pgwire` & `cascade-session`)

**Status:** Draft v0.2, 2026-12-12 (incorporates adversarial review pass 1: cancel-safety, `leftover` hand-off bytes, idle buffer shrinking, Tier A `pg_stat_activity`, RAII guards, injected `Rng`, `hide_unknown_database` knob, and `SO_REUSEPORT`-ready `Acceptor`).
**Requirements:** [wire-requirements.md](wire-requirements.md) (Finalized v1.3).
**Architecture:** [architecture-design.md](../../../docs/architecture-design.md) (§3.2, §4.10, §5.1) & [layer-map.png](../../../docs/layer-map.png).

---

## 1. Scope, Boundaries & Runtime Alignment

### 1.1. Crate Split
- **`cascade-pgwire` (L9, `!Send`, runtime-free)**: Pure PostgreSQL 18 wire protocol codec, `rustls` TLS transport, startup state machine, and SCRAM-SHA-256/`-PLUS` + MD5 authentication over any injected `AsyncRead + AsyncWrite` and injected `Rng`. Zero dependency on `cascade-rt-api`, cores, placement, catalogs, or SQL.
- **`cascade-session` (L9, `!Send` per-connection + `Send + Sync` registries)**: Acceptor on the housekeeper core(s), placement/proxying via `ConnectionPlacer`, per-core session state (prepared statements, portals, transactional GUCs, transaction status, `OpCtx`, Tier A activity slots), simple/extended/`COPY` execution loops over `QueryService`, cross-node `CancelRegistry`, and `pg_stat_activity` via `SystemViewProvider`.
- **Deferred (hooks preserved)**: `cascade-notify` (frame-safe async wake/enqueue hook on `PgConnection` + `Session`) and `cascade-subscriber` (`replication` startup parameter cleanly rejected with `0A000` in `startup.rs`).

### 1.2. Alignment with `cascade-runtime` (`09-runtime`)
`cascade-runtime` currently holds an M1–M5 vertical slice (`pg.rs`, `scram.rs`, `session.rs`, `router.rs`). When `08-wire` replaces that slice:
1. **Hand-off before auth**: The housekeeper runs `SSLRequest` + `StartupMessage` async, resolves `DatabaseId` from the local placement cache, calls `ConnectionPlacer::place`, and hands off `HandoffPayload { fd, tls, channel_binding, startup, leftover, db_id, read_only, peer }` via `Rt::hand_off` **before** running auth or emitting `ReadyForQuery`. `rustls::ServerConnection` is `Send`, so TLS state crosses `shared_channel` cleanly and auth never blocks the housekeeper. *(Requires `Rt::hand_off` to carry a generic `Send` payload alongside the `RawFd`.)*
2. **Async startup & `SO_REUSEPORT`-ready `Acceptor`**: Startup and TLS run as concurrent local tasks on the housekeeper's executor, bounded by `max_concurrent_handshakes`. `Acceptor` holds no global singleton state, so it can run on a single housekeeper in v1 and scale to multiple acceptor cores via `SO_REUSEPORT` later with zero protocol changes.
3. **Reuse runtime reaper & drain**: `cascade-session` plugs into `cascade-runtime`'s existing idle/stall reaper and `SIGTERM` drain signals (exposed through `cascade-rt-api`) rather than building a second timer loop.
4. **Boot gate & NUMA-cap refusals**: Retain `57P03` (`cannot_connect_now`) when the placement/catalog snapshot is not yet published, and NUMA-scoped `53300` (`too_many_connections`) when a `single`-affinity DB's bound NUMA is full.

---

## 2. External Contracts Consumed

Neither crate imports any implementation crate from L0–L8 or `cascade-runtime`. They depend only on contracts:

| Layer | Crate | Contract Used |
| :--- | :--- | :--- |
| L0 | `cascade-types` | `DatabaseId`, `TenantId`, `CoreId`, `NodeId`, `RoleId`, `OpCtx`, `Span` |
| L0 | `cascade-error` | `SqlState`, mapping contract errors → PG `ErrorFields` |
| L0 | `cascade-telemetry` | `UsageSink` (per-DB connection & session metrics) |
| L0 | `cascade-sysview-api` | `SystemViewProvider` (implemented by `ActivityRegistry` for `pg_stat_activity`) |
| L0 | `cascade-rt-api` | `Rt` (`core`, `now`, `sleep`, `should_yield`, `yield_now`, `spawn_local`, `submit_to`, `hand_off`, drain/reaper hooks) — **used by `cascade-session` only, not `cascade-pgwire`** |
| L0 | `cascade-net-api` | Outbound/peer node streams for whole-session proxy (`proxy.rs`) and cross-node `CancelRequest` (`cancel.rs`) |
| L6 | `cascade-catalog-api` | `CredentialSource` (role verifiers, `is_superuser`, per-DB `server_version`) |
| L7 | `cascade-dataplane` | `ConnectionPlacer::place(db, intent) -> Placement` (`Local(CoreId)` or `Proxy(NodeId)`) |
| L8 | `cascade-query-api` | `QueryService` (parse, bind, describe, execute, copy-in, copy-out, txn control, schema version) |
| L8 | `cascade-pgtypes` | Text & binary wire encoding/decoding for values and `COPY` formats |

---

## 3. `cascade-pgwire` Detailed Design

### 3.1. Module Layout
```
crates/08-wire/cascade-pgwire/src/
  lib.rs              // protocol constants, Rng trait, re-exports
  error.rs            // WireError, ErrorFields, Severity (Error | Fatal)
  msg/
    mod.rs
    frontend.rs       // FrontendMsg, StartupMessage, CancelKey, FormatCode
    backend.rs        // BackendMsg, FieldDesc (6-field RowDescription), TxnStatus
  codec/
    mod.rs
    decode.rs         // FrameDecoder (bounded, cancel-safe, idle-shrinkable)
    encode.rs         // FrameEncoder (bounded, coalescing, high-water flush, idle-shrinkable)
  transport.rs        // PgStream<S> (Plain | Tls(rustls)), channel-binding token
  startup.rs          // Startup state machine (GSSENC, SSL, Startup, Cancel, replication rejection)
  auth/
    mod.rs            // AuthDriver, AuthMethod, dummy SCRAM, zeroize
    scram.rs          // SCRAM-SHA-256 & SCRAM-SHA-256-PLUS (RFC 5802/7677, injected Rng)
    md5.rs            // Legacy MD5 auth (4-byte salt from injected Rng)
  conn.rs             // PgConnection<S> (!Send), cancel-safe read_msg, async notice hook, FATAL close
```

### 3.2. Core Public Types (API Sketch)

```rust
/// Injected randomness (Architecture Rule 4) for SCRAM nonces, MD5 salts, and cancel secrets.
pub trait WireRng {
    fn fill_bytes(&mut self, dest: &mut [u8]);
}

#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtocolVersion {
    V3_0, // 196_608 (3.0)
    V3_2, // 196_610 (3.2 — PG 18 variable-length cancel keys)
}

#[non_exhaustive]
#[derive(Debug, Clone)]
pub enum CancelKey {
    V3_0 { pid: i32, secret: i32 },
    V3_2 { key: Vec<u8> }, // 4..=256 bytes
}

#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct StartupMessage {
    pub version: ProtocolVersion,
    pub requested_minor: u16,
    pub user: String,
    pub database: String,                 // defaults to user if omitted
    pub params: Vec<(String, String)>,    // includes parsed `-c`/`--` from `options`
    pub unrecognized_pq_opts: Vec<String>,
}

#[non_exhaustive]
#[derive(Debug)]
pub enum StartupOutcome {
    Startup { msg: StartupMessage, leftover: Vec<u8> },
    Cancel(CancelKey),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxnStatus {
    Idle,       // 'I'
    InTxn,      // 'T'
    FailedTxn,  // 'E'
}

/// 6-field PG RowDescription column metadata (FR-3.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldDesc {
    pub name: String,
    pub table_oid: u32,
    pub column_attnum: i16,
    pub type_oid: u32,
    pub type_size: i16,
    pub type_mod: i32,
    pub format: FormatCode,
}

/// `!Send` wire driver over any injected `AsyncRead + AsyncWrite`.
pub struct PgConnection<S> { /* PgStream<S>, FrameDecoder, FrameEncoder, async_queue, !Send */ }

impl<S: AsyncRead + AsyncWrite + Unpin> PgConnection<S> {
    pub fn new(stream: PgStream<S>, leftover: Vec<u8>, limits: FrameLimits) -> Self;
    /// Strictly cancel-safe: partial bytes accumulate in `FrameDecoder` on `&mut self`.
    pub async fn read_msg(&mut self) -> Result<Option<FrontendMsg>, WireError>;
    pub fn queue(&mut self, msg: &BackendMsg) -> Result<(), WireError>;
    pub async fn flush(&mut self) -> Result<(), WireError>;
    /// Shrinks/releases read & write buffers when the connection is idle (50k-conn memory budget).
    pub fn shrink_idle_buffers(&mut self);
    /// Flushes `ErrorResponse` (FATAL) and closes the stream — never emits `ReadyForQuery`.
    pub async fn send_fatal_and_close(&mut self, err: &ErrorFields) -> Result<(), WireError>;
    /// Frame-safe hook for deferred `cascade-notify` / `NoticeResponse` / `ParameterStatus`.
    pub fn enqueue_async(&mut self, msg: BackendMsg);
    pub async fn flush_async_if_idle(&mut self) -> Result<(), WireError>;
}
```

### 3.3. Key Invariants in `cascade-pgwire`
- **Startup state machine (`startup.rs`)**: Tracks `seen_gss: bool`, `seen_ssl: bool`, `tls_active: bool`. Accepts at most one `GSSENCRequest` (`'N'`) and one `SSLRequest` (`'S'`/`'N'`) in either order, then `StartupMessage` or `CancelRequest`. Second `SSLRequest` or `SSLRequest` after TLS upgrade → `WireError::ProtocolViolation` (`08P01`). Explicitly rejects `replication` startup parameter with `0A000`. Returns any unread decrypted bytes as `leftover: Vec<u8>`.
- **Cancel-safe reads (`codec/decode.rs`, `conn.rs`)**: `read_msg()` never holds partial frame bytes in future-local variables; every byte read from `PgStream` is appended to `FrameDecoder`'s persistent buffer on `&mut self`, making `select!` in `cascade-session` 100% cancel-safe.
- **Bounded & shrinkable buffers (`codec/*`)**: `FrameDecoder` rejects any declared length `> max_frame_bytes` before allocating. Buffers start small (4 KiB) and shrink/release via `shrink_idle_buffers()` after `ReadyForQuery` so 50k idle connections stay within budget *(note: 50k active `rustls::ServerConnection`s still carry ~1.5–2 GiB baseline RAM)*.
- **Auth security (`auth/*`)**: Constant-time proof comparison (`subtle::ConstantTimeEq`), `ZeroizeOnDrop` on all secret material, injected `WireRng` for SCRAM nonces and MD5 salts.

---

## 4. `cascade-session` Detailed Design

### 4.1. Module Layout
```
crates/08-wire/cascade-session/src/
  lib.rs              // public contracts & composition-root entry points
  config.rs           // SessionConfig (Send + Sync)
  acceptor.rs         // Housekeeper accept + keepalives + startup + placement + hand-off
  proxy.rs            // Whole-session proxy over cascade-net-api (managed service)
  session.rs          // Per-core Session<S, Q> (!Send) event loop + RAII guards
  state/
    mod.rs            // SessionState, OpCtx, W3C trace extraction, DISCARD/RESET/DEALLOCATE
    prepared.rs       // PreparedRegistry & PortalRegistry (lifetimes, DDL invalidation)
    guc.rs            // Transactional & savepoint-aware GucStore
  protocol/
    mod.rs
    simple.rs         // Simple Query ('Q')
    extended.rs       // Extended Query (P/B/D/E/C/H/S + pipelining + error-skip)
    copy.rs           // COPY IN (streaming + error resync) & COPY OUT
  cancel.rs           // CancelRegistry (Send + Sync, v3.0 bit-packed & v3.2 keys, injected Rng)
  activity.rs         // ActivityRegistry (Tier A per-core slots + submit_to fan-in + UsageSink)
```

### 4.2. Core Public Types & RAII Guards

```rust
pub struct SessionConfig {
    pub max_connections: u32,
    pub superuser_reserved_connections: u32,
    pub max_concurrent_handshakes: u32,
    /// `false` (3D000) default in single-box OSS for ORM compatibility;
    /// `true` (dummy SCRAM + 28P01) default in multi-tenant managed service.
    pub hide_unknown_database: bool,
    pub authentication_timeout: Duration,
    pub statement_timeout: Option<Duration>,
    pub idle_in_transaction_session_timeout: Option<Duration>,
    pub idle_session_timeout: Option<Duration>,
    pub tcp_keepalive: TcpKeepaliveConfig,
    pub frame_limits: FrameLimits,
}

/// Crosses from housekeeper to home worker via `Rt::hand_off` (Send).
pub struct HandoffPayload {
    pub fd: RawFd,
    pub peer: SocketAddr,
    pub tls: Option<rustls::ServerConnection>,
    pub channel_binding: Option<[u8; 32]>, // tls-server-end-point
    pub startup: StartupMessage,
    pub leftover: Vec<u8>,                 // unread bytes after StartupMessage
    pub db_id: DatabaseId,
    pub read_only: bool,
}

/// Mandatory RAII guards (never manual decrements; panic/unwind safe):
/// - `ConnGaugeGuard`: decrements live connection counter on drop.
/// - `InFlightGuard`: decrements in-flight statement counter on drop (for graceful drain).
/// - `CancelGuard`: unregisters cancel slot on drop.
/// - `ActivityGuard`: removes Tier A `pg_stat_activity` slot on drop.
```

### 4.3. Key Flows & Mechanics

1. **Acceptor → Home Core (`acceptor.rs` → `session.rs`)**:
   - Check boot gate (`57P03`), `max_connections` hard cap (`53300`), and acquire a `max_concurrent_handshakes` permit.
   - Apply TCP keepalives (`SO_KEEPALIVE` / `TCP_KEEPIDLE` / `TCP_KEEPINTVL` / `TCP_KEEPCNT`) on the accepted socket.
   - Spawn a local task on the housekeeper's executor to run `cascade_pgwire::startup::read_startup` under `authentication_timeout`.
   - On `StartupOutcome::Cancel(key)` → dispatch to `CancelRegistry::cancel` and close immediately.
   - On `StartupOutcome::Startup { msg, leftover }`:
     - Look up `msg.database` in local non-blocking placement cache. If missing:
       - If `hide_unknown_database == false`: send `FATAL 3D000` (`database does not exist`).
       - If `hide_unknown_database == true`: run dummy SCRAM (bounded by `authentication_timeout`) and send `FATAL 28P01`.
     - Derive `SessionIntent` (`ReadOnly` if `default_transaction_read_only = on` or read-only listener; else `ReadWrite`).
     - Call `ConnectionPlacer::place(db_id, intent)`:
       - `Local(core)` → `rt.hand_off(HandoffPayload { ..., leftover }, core)`.
       - `Proxy(leader)` → spawn `proxy::run(stream, channel_binding, msg, leftover, leader)` (managed service only).
2. **Home Core Auth, Superuser Reserve & Main Loop (`session.rs`)**:
   - Adopt `HandoffPayload` onto the worker's `io_uring` ring, construct `PgConnection::new(stream, leftover, limits)`.
   - Run `AuthDriver` against local `CredentialSource`.
   - Post-auth `superuser_reserved` check: if total connections exceed `max_connections - superuser_reserved_connections` and `!role.is_superuser`, send `FATAL 53300` and close.
   - Emit `NegotiateProtocolVersion` (if needed), `AuthenticationOk`, initial `ParameterStatus` (with per-DB `server_version`), `BackendKeyData` (from `CancelRegistry`), and `ReadyForQuery('I')`.
   - Extract W3C `traceparent` from `application_name` (when present) into `OpCtx::span`; record the `serialize` phase during wire encoding.
   - Main `select!` loop (cancel-safe):
     - `PgConnection::read_msg()` (wrapped with `idle_session_timeout` / `idle_in_transaction_session_timeout` and runtime reaper hook; calls `shrink_idle_buffers()` on idle).
     - Async wake signal (for deferred `cascade-notify`) → `flush_async_if_idle()`.
     - Shutdown drain signal → if idle, `send_fatal_and_close(57P01)`; if in-flight, finish current statement then `57P01`.
3. **Tier A `pg_stat_activity` (`activity.rs`)**:
   - Each worker core owns a Tier A `Rc<RefCell<SlotTable<ActivityEntry>>>` (zero atomics/locks on the query hot path).
   - `ActivityRegistry::scan()` implements `SystemViewProvider` by fanning out via `Rt::submit_to` to snapshot each core's table, filtering by `OpCtx::tenant` unless the caller holds a monitoring role.
4. **Protocol 3.0 vs 3.2 Cancel Keys (`cancel.rs`)**:
   - **Protocol 3.2**: `[node_id: u32][core_id: u16][slot: u32][secret: 16B]` (26 bytes, within 256-byte limit).
   - **Protocol 3.0**: `pid = (node_index << 18) | (local_slot & 0x3FFFF)` (16,384 nodes × 262,144 connections/node) + 32-bit `secret_key` (generated via injected `WireRng`).

---

## 5. Verification Plan & Implementation Slices

### 5.1. Detailed Test-Case & Fixture Design (TDD)

All implementation follows **Red → Green → Gate** TDD: tests are written and compiled against the public API stubs *before* the implementation body.

#### A. Shared Test Fixtures
- **`SeededRng` (`cascade-pgwire` test util)**: Implements `WireRng` with a deterministic PRNG (`SplitMix64`), making SCRAM server nonces, MD5 salts, and cancel secrets 100% reproducible.
- **`FaultyStream` (`cascade-pgwire` test util)**: In-memory `AsyncRead + AsyncWrite + Unpin` duplex stream with injectable fault modes:
  - `ByteAtATime`: yields 1 byte per `poll_read` (proves incremental decoding & cancel-safety).
  - `WriteBackpressure(n)`: accepts at most `n` bytes per `poll_write`, returning `Pending` between chunks.
  - `StallAfter(n)`: returns `Pending` forever after `n` bytes (proves `authentication_timeout` / `idle_session_timeout`).
  - `ErrorAfter(n, io::ErrorKind)`: injects `ConnectionReset` / `UnexpectedEof` mid-frame or mid-`COPY IN`.
  - `PipelinedLeftover(bytes)`: appends extra bytes immediately after `StartupMessage` (proves `leftover` hand-off preservation).
- **Session Fakes (`cascade-session` test util)**:
  - `FakeQueryService`: scripted SQL responder supporting `Parse`/`Bind`/`Describe`/`Execute`, multi-row streaming, `PortalSuspended`, schema-version bumps (DDL invalidation), `COPY IN`/`COPY OUT`, and injectable errors.
  - `FakeCredentialSource`: in-memory map of `(db, user) -> (ScramVerifier | Md5Hash, is_superuser, server_version)`.
  - `FakePlacer`: returns `Local(core)` or `Proxy(leader)` or `NotReady` (`57P03`) / `NumaFull` (`53300`).
  - `FakeRt`: virtual clock (`advance(Duration)`), `should_yield` toggle, drain/reaper triggers, and `submit_to` / `hand_off` capture.

#### B. Per-Slice Test Matrices

1. **Slice 1 — `cascade-pgwire` Core (`error.rs`, `msg/*`, `codec/*`)**
   - *Golden-byte vectors*: exact PG 18 wire bytes for every frontend & backend message — `StartupMessage` (3.0 & 3.2), `SSLRequest`, `GSSENCRequest`, `CancelRequest` (3.0 16B & 3.2 variable-length), `NegotiateProtocolVersion`, `AuthenticationOk`/`CleartextPassword`/`MD5Password`/`SASL`/`SASLContinue`/`SASLFinal`, `PasswordMessage`/`SASLInitialResponse`/`SASLResponse`, `ParameterStatus`, `BackendKeyData` (3.0 & 3.2), `ReadyForQuery` (`I`/`T`/`E`), `Query`, `Parse`, `Bind`, `Describe` (`'S'` & `'P'`), `Execute`, `Close` (`'S'` & `'P'`), `Flush`, `Sync`, `ParseComplete`, `BindComplete`, `CloseComplete`, `NoData`, `EmptyQueryResponse`, `ParameterDescription`, `RowDescription` (all 6 fields), `DataRow` (NULL `-1` vs empty `0` vs binary/text), `CommandComplete`, `PortalSuspended`, `CopyInResponse`/`CopyOutResponse`/`CopyData`/`CopyDone`/`CopyFail`, `ErrorResponse` (all fields + NUL terminators), `NoticeResponse`, `NotificationResponse`, `Terminate`.
   - *Codec & malformed-input invariants*: round-trip encode → decode for every message; `FrameDecoder` rejects declared length `> max_frame_bytes` (`08P01` *before* allocation), length `< 4` (`08P01`), `Bind` param length `< -1` (`08P01`), missing NUL terminator in C-string fields (`08P01`), invalid UTF-8 in SQL/startup strings (`22021`/`08P01`), and `FunctionCall` (`'F'`, `0A000`); `ByteAtATime` incremental decode produces identical messages; `shrink_idle_buffers()` reduces capacity back to initial floor.

2. **Slice 2 — `cascade-pgwire` Transport, Startup & Auth (`transport.rs`, `startup.rs`, `auth/*`, `conn.rs`)**
   - *Startup & TLS policy*: `GSSENCRequest` (`'N'`) → `SSLRequest` (`'S'`) → TLS → `StartupMessage`; reverse order (`SSLRequest` `'N'` → `GSSENCRequest` `'N'`); `TlsPolicy::Required` rejects plaintext `StartupMessage` (`28000`); `TlsPolicy::Disabled` replies `'N'` to `SSLRequest`; duplicate `SSLRequest` → `08P01`; `SSLRequest` after TLS active → `08P01`; `CancelRequest` before and after TLS; omitted `database` defaults to `user`; missing `user` → `28000`; unsupported major version (`2.0`/`4.0`) → fatal `0A000`/`08P01`; newer minor (`3.3`) or `_pq_.foo` → `NegotiateProtocolVersion`; `options=-c search_path=app --statement_timeout=5000` parsing; `client_encoding=UTF8`/`UNICODE` ok, `LATIN1` → `0A000`; `replication=true` → `0A000`; `PipelinedLeftover` returned intact in `StartupOutcome::Startup { leftover }`.
   - *TLS & Auth*: `rustls` self-signed TLS 1.3 handshake + `tls-server-end-point` channel-binding token extraction; `SCRAM-SHA-256` happy path & bad password (`28P01`); `SCRAM-SHA-256-PLUS` with local TLS token and with forwarded token (mismatch → `28P01`); `MD5` happy path & bad password with `SeededRng`; dummy SCRAM flow produces valid challenge then `28P01`.
   - *Connection driver (`conn.rs`)*: cancel-safety test (drop `read_msg()` mid-frame under `ByteAtATime` on simulated `async_wake`, flush `NotificationResponse`, resume `read_msg()` with zero lost bytes); `send_fatal_and_close()` emits `FATAL` `ErrorResponse` with **no** `ReadyForQuery` and closes stream; `WriteBackpressure(1)` flushes cleanly without unbounded growth.

3. **Slice 3 — `cascade-session` Local Path (`config.rs`, `state/*`, `protocol/{simple,extended}.rs`, `session.rs`, `acceptor.rs`)**
   - *Acceptor & Admission*: boot gate `57P03`; `max_connections` hard cap `53300`; `max_concurrent_handshakes` bound; `hide_unknown_database = false` → `3D000`, `true` → dummy SCRAM + `28P01`; post-auth `superuser_reserved` rejects non-superuser (`53300`) and admits superuser; post-auth `NegotiateProtocolVersion` emitted after `AuthenticationOk`; `authentication_timeout` under `FaultyStream::StallAfter` via `FakeRt`.
   - *Simple & Extended Query*: empty query → `EmptyQueryResponse`; multi-statement implicit txn stops on first error; `CREATE DATABASE` inside txn → `25001`; `FailedTxn` (`'E'`) rejects normal queries with `25P02` until `ROLLBACK`; `Parse("")` overwrites unnamed, `Parse("s1")` duplicate → `42P05`; `Bind("")` overwrites unnamed, `Bind("p1")` duplicate → `42P03`; `Bind` 0/1/N format codes & bad count → `08P01`; `Describe('S')` vs `Describe('P')` response shapes; `Close` on nonexistent → `CloseComplete`; `Flush` (`'H'`) flushes mid-pipeline without `ReadyForQuery` or implicit commit; `Execute` with `max_rows > 0` (`PortalSuspended` + resume, and non-row-returning completes immediately); DDL schema-version bump invalidates prepared statement; pipelined `Parse+Bind+Execute+Sync` with error skips until `Sync`; `Terminate` (`'X'`) mid-txn rolls back with no response.
   - *State & Lifecycle*: `SET` / `SET LOCAL` rollback reverts GUC and emits `ParameterStatus`; `DISCARD ALL` / `RESET ALL` / `DEALLOCATE ALL`; read-only session rejects write with `25006`; `statement_timeout`, `idle_session_timeout`, and runtime reaper trigger via `FakeRt`; `shrink_idle_buffers()` invoked after `ReadyForQuery`; `Rt::should_yield()` yields during large row stream; W3C `traceparent` extraction + `serialize` span phase; RAII guards decrement counters even on panic.

4. **Slice 4 — Hardening, Distributed & Real Drivers (`protocol/copy.rs`, `cancel.rs`, `activity.rs`, `proxy.rs`)**
   - *COPY*: `COPY IN` text/CSV/binary streaming, 0-row `COPY IN` (`COPY 0`), `CopyFail` rollback, unexpected non-`Copy*` message mid-copy (`08P01`), mid-stream `QueryService` error draining `CopyData` until `CopyDone`/`Sync`; `COPY OUT` backpressure; `COPY` via extended query (`Parse`/`Bind`/`Execute`).
   - *Cancel*: Protocol 3.0 bit-packed `pid` round-trip (node + slot) & Protocol 3.2 variable-length key; constant-time secret validation (wrong secret ignored); local `Rt::submit_to` cancel → `57014`; cross-node `cascade-net-api` cancel forwarding.
   - *Activity & Proxy & Drain*: `ActivityRegistry::scan()` via `submit_to` fan-in filters by `DatabaseId` (unless monitoring role) and reports to `UsageSink`; `proxy.rs` forwards `leftover` + `channel_binding` token and drops cleanly on leader failure; graceful drain sends `57P01` to idle sessions and waits for `InFlightGuard` on active ones.
   - *Real driver smoke suite*: `psql` (PG 18), `psycopg`, `pgx`, `node-postgres`, and JDBC against `cascade-session` + `FakeQueryService`.

### 5.2. Implementation Slices
1. **Slice 1 (`cascade-pgwire` core)**: `error.rs`, `msg/*`, `codec/*` + golden-byte & `FaultyStream` framing tests. *(Zero external runtime/SQL deps; buildable immediately.)*
2. **Slice 2 (`cascade-pgwire` transport & auth)**: `transport.rs` (`rustls`), `startup.rs`, `auth/*`, `conn.rs` + in-memory TLS/SCRAM/MD5/cancel-safety tests.
3. **Slice 3 (`cascade-session` local path)**: `config.rs`, `state/*`, `protocol/{simple,extended}.rs`, `session.rs`, `acceptor.rs` + fake `QueryService` + `psql`/`psycopg`/`pgx` tests.
4. **Slice 4 (hardening & distributed)**: `protocol/copy.rs`, `cancel.rs`, `activity.rs`, `proxy.rs`, graceful drain & runtime integration.
