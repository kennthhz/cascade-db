# 08-wire: Functional Requirements (`cascade-pgwire` & `cascade-session`)

**Status:** Finalized v1.3, 2026-12-12.
**Scope:** L9 Front End — `cascade-pgwire` and `cascade-session`. `cascade-notify` and `cascade-subscriber` are deferred to a later pass; this document preserves clean hooks for both.
**Locked Decisions:**
- **Implementation:** Hand-rolled `cascade-pgwire` (no external `pgwire` crate), tailored to the `!Send` thread-per-core `io_uring` runtime.
- **PostgreSQL Baseline:** PostgreSQL 18 (`server_version` 18.x, wire protocol 3.0 and 3.2 / `NegotiateProtocolVersion`).
- **TLS:** Pure Rust via `rustls` (no OpenSSL FFI).

---

## 1. Transport, Framing, Backpressure & Connection Lifecycle (`cascade-pgwire`)

- **FR-1.1 — PostgreSQL Wire Protocol v3.0 & v3.2 (PG 18).**
  - Listen on TCP port 5432 (configurable).
  - Support protocol version `3.0` (`196608`) and PG 18 protocol version `3.2` (`196610`, variable-length cancel keys).
  - Emit `NegotiateProtocolVersion` (`v`) when a client requests a newer minor version or unrecognized `_pq_.` startup options, cleanly downgrading to the highest supported minor version.
  - Reject unsupported major versions with `ErrorResponse` (`0A000` / `08P01`) and close the connection.
- **FR-1.2 — Generic Async Stream Abstraction.**
  - `cascade-pgwire` operates over any injected `AsyncRead + AsyncWrite` stream (no direct `std::net` or `glommio` calls, per Architecture Rule 4), enabling in-memory stream and recorded-trace testing.
- **FR-1.3 — Message Framing & Size Limits.**
  - Decode all frontend messages: startup packets (4-byte length + 4-byte code/version, no type tag) and regular messages (1-byte tag + 4-byte big-endian length).
  - Enforce a configurable maximum incoming message size to prevent OOM from malformed or hostile frames; reject oversized frames with `08P01` (`protocol_violation`) and terminate the connection.
  - Coalesce outgoing backend messages (e.g., `RowDescription` + `DataRow`s + `CommandComplete` + `ReadyForQuery`) to minimize I/O submissions per round trip.
- **FR-1.4 — Bounded Buffers, Backpressure & Cooperative Yielding.**
  - Enforce bounded per-connection read and write buffers (configurable high-water mark).
  - Apply async backpressure to `QueryService` row streams and `COPY OUT` streams when the client is slow to read, preventing unbounded memory growth.
  - Check `Rt::should_yield()` during wire serialization loops so large result sets do not starve short queries sharing the same core.
- **FR-1.5 — Unsupported Legacy & Deferred Messages.**
  - Reject legacy `FunctionCall` (`F`) and `replication` startup parameters (`replication=true`/`database`) with a clean `ErrorResponse` (`0A000` `feature_not_supported`) rather than crashing or hanging.
- **FR-1.6 — Graceful & Abrupt Termination.**
  - On frontend `Terminate` (`X`) or unexpected EOF / socket error, cleanly roll back any open transaction, release all session resources (portals, prepared statements, temp tables, advisory locks, notification hooks), and close the socket without panicking or leaking per-core state.
- **FR-1.7 — Graceful Shutdown & Node Drain.**
  - Support graceful drain on `SIGTERM` / rolling upgrade: stop accepting new connections, close idle sessions with `57P01` (`admin_shutdown`), wait up to a configurable drain timeout for in-flight transactions to complete, then cancel and close remaining sessions.

---

## 2. Startup, TLS & Authentication (`cascade-pgwire`)

- **FR-2.1 — Startup Packet State Machine (`SSLRequest`, `GSSENCRequest`, `CancelRequest`).**
  - Allow at most one `GSSENCRequest` (`80877104` → reply `'N'`) and one `SSLRequest` (`80877103` → reply `'S'` and upgrade via `rustls` TLS 1.2/1.3 when enabled, or `'N'` when disabled) in either order, followed by either `StartupMessage` or `CancelRequest` (`CancelRequest` is accepted both before and after TLS upgrade).
  - Sending `SSLRequest` twice or after TLS is already active is a protocol violation (`08P01`).
  - Support configurable TLS policies: `disabled`, `optional`, `required`.
- **FR-2.2 — Startup Parameters & `options`.**
  - Parse `StartupMessage` key-value pairs: `user` (required), `database` (defaults to `user` if omitted), `application_name`, `client_encoding`, `options`, `default_transaction_read_only`, and other session GUCs.
  - Parse `-c key=value` and `--key=value` GUC overrides inside the `options` parameter.
  - Accept `UTF8` / `UNICODE` for `client_encoding` in v1; reject unsupported encodings cleanly with `0A000` (`feature_not_supported`) rather than silently corrupting bytes.
  - Reject missing `user` (`28000`); handle unknown `database` per FR-5.2 (`3D000` when `hide_unknown_database = false`, or dummy SCRAM + `28P01` when `hide_unknown_database = true`).
- **FR-2.3 — Handshake Timeout.**
  - Enforce a configurable `authentication_timeout` (via injected `Rt` timer) from TCP accept through completion of authentication to protect against slowloris / half-open connections.
- **FR-2.4 — Authentication Methods & Security.**
  - **SCRAM-SHA-256** (default, mandatory): full SASL exchange (`AuthenticationSASL` → `SASLInitialResponse` → `AuthenticationSASLContinue` → `SASLResponse` → `AuthenticationSASLFinal` → `AuthenticationOk`). Support `SCRAM-SHA-256-PLUS` (`tls-server-end-point` channel binding) whenever client TLS is active, using either the local TLS session or the channel-binding token forwarded by the edge node (FR-5.2).
  - **MD5 password** (legacy driver compatibility): `AuthenticationMD5Password` with a 4-byte random salt from the injected RNG.
  - **Cleartext / Trust**: optional, disabled by default (local development/testing only).
  - Fetch role verifiers exclusively through `CredentialSource` (`cascade-catalog-api`).
  - **Security invariants**:
    - Use constant-time comparison for SCRAM and MD5 proofs.
    - Resist user enumeration: return `28P01` (`invalid_password`) for both unknown users and wrong passwords, issuing a deterministic dummy SCRAM challenge for unknown users so the protocol flow does not leak role existence.
    - Zeroize secret keys, passwords, and nonces on drop.
- **FR-2.5 — Post-Auth Handshake.**
  - Send `AuthenticationOk`.
  - Emit initial `ParameterStatus` messages expected by standard drivers (`libpq`, JDBC, `pgx`, `psycopg`, `node-postgres`): `server_version` (from the database's configured PostgreSQL behavior version per [architecture-design.md §4.12](../../../docs/architecture-design.md#L692), defaulting to `18.x`), `server_encoding` (`UTF8`), `client_encoding` (`UTF8`), `DateStyle`, `TimeZone`, `integer_datetimes` (`on`), `standard_conforming_strings` (`on`), `is_superuser`, `application_name`, `default_transaction_read_only`.
  - Send `BackendKeyData` (`pid`, `secret_key` — 32-bit in protocol 3.0, variable-length up to 256 bytes in protocol 3.2).
  - Send `ReadyForQuery` (`'I'` — idle).

---

## 3. Simple & Extended Query Protocols (`cascade-pgwire` + `cascade-session`)

- **FR-3.1 — Simple Query Protocol (`Query` / `'Q'`).**
  - Empty query → `EmptyQueryResponse` + `ReadyForQuery`.
  - Multi-statement strings separated by `;` execute in order inside an implicit transaction block (unless explicit `BEGIN`/`COMMIT` is present), stopping on the first error.
  - Non-transactional commands (`CREATE DATABASE`, `DROP DATABASE`, routed to `ClusterControl`) fail with `25001` (`active_sql_transaction`) if run inside an explicit transaction block or multi-statement simple query.
  - Emit `RowDescription` (if returning rows), zero or more text-format `DataRow`s, `CommandComplete` (with accurate PostgreSQL command tags: `SELECT N`, `INSERT 0 N`, `UPDATE N`, `DELETE N`, `CREATE TABLE`, etc.), and a single `ReadyForQuery` at the end.
- **FR-3.2 — Extended Query Protocol.**
  - **`Parse` (`P`)**: parse SQL via `QueryService`, merge client-supplied parameter OIDs with inferred types, store in session state, reply `ParseComplete`.
    - Unnamed statement (`""`) silently overwrites any previous unnamed statement.
    - Named statement that already exists fails with `42P05` (`duplicate_prepared_statement`).
  - **`Bind` (`B`)**: bind parameter values (text/binary/NULL) and result format codes to a portal, reply `BindComplete`.
    - Format code rules: `0` codes = all text; `1` code = broadcast to all params/columns; `N` codes = 1-to-1; any other count = `08P01` (`protocol_violation`).
    - Unnamed portal (`""`) silently overwrites any previous unnamed portal; duplicate named portal fails with `42P03` (`duplicate_cursor`).
  - **`Describe` (`D`)**:
    - Statement (`'S'`): `ParameterDescription` followed by `RowDescription` (all format codes = `0` text) or `NoData`.
    - Portal (`'P'`): **only** `RowDescription` (with the bound result format codes) or `NoData` — never `ParameterDescription`.
  - **`Execute` (`E`)**: execute portal up to `max_rows` (`0` = unlimited), emitting `DataRow`s encoded via `cascade-pgtypes` in the requested format (text or binary). Emit `PortalSuspended` if rows remain, otherwise `CommandComplete`. Non-row-returning statements (`INSERT`/`UPDATE`/`DELETE` without `RETURNING`) execute to completion and emit `CommandComplete` even when `max_rows > 0`.
  - **Lifetimes**: named prepared statements survive across transactions (until `Close`, `DEALLOCATE`, `DISCARD`, or session end); portals (without `WITH HOLD`) are automatically closed at transaction end (`COMMIT`/`ROLLBACK`, or `Sync` for implicit transactions).
  - **`Close` (`C`)**: close named/unnamed statement or portal, reply `CloseComplete`. Closing a nonexistent statement or portal **succeeds** with `CloseComplete` (matching PostgreSQL).
  - **`Flush` (`H`)**: flush all pending outgoing bytes immediately without ending the message batch.
  - **`Sync` (`S`)**: end implicit transaction (commit if clean, rollback if errored), clear error-skip state, and emit `ReadyForQuery`.
- **FR-3.3 — `RowDescription` Metadata Fidelity.**
  - Populate all 6 fields per column from `QueryService` metadata: `table_oid`, `column_attnum`, `type_oid`, `type_size`, `type_mod` (`atttypmod`), and `format_code`.
- **FR-3.4 — Prepared Statement Invalidation on DDL.**
  - Re-validate or invalidate cached prepared statement plans and `Describe` metadata when underlying catalog schema changes (via `QueryService` schema/plan versioning).
- **FR-3.5 — Pipelining & Error Recovery.**
  - Support pipelined extended-query batches sent in a single TCP segment.
  - On error during extended query, emit `ErrorResponse` and **ignore all subsequent frontend messages until `Sync`**.
- **FR-3.6 — Transaction Status Reporting.**
  - Every `ReadyForQuery` accurately reports `'I'` (idle), `'T'` (in transaction block), or `'E'` (failed transaction block).
- **FR-3.7 — Server-Side Cursors.**
  - Support `DECLARE CURSOR` / `FETCH` / `MOVE` / `CLOSE` and extended-query `Execute` resumption after `PortalSuspended`.

---

## 4. COPY Protocol (`cascade-pgwire` + `cascade-session`)

- **FR-4.1 — `COPY ... FROM STDIN` (`COPY IN`).**
  - Emit `CopyInResponse` (format + column count + per-column format codes).
  - Stream `CopyData` (`d`) chunks into `QueryService` with bounded buffering/backpressure.
  - Complete on `CopyDone` (`c`) → `CommandComplete` (`COPY N`).
  - Abort on `CopyFail` (`f`) → `ErrorResponse` and roll back the statement/transaction.
  - **Mid-stream error resynchronization**: if `QueryService` errors while `COPY IN` is active, emit `ErrorResponse` and drain/discard incoming `CopyData` until `CopyDone`/`CopyFail` (or `Sync` in extended query) so the wire stream stays synchronized.
- **FR-4.2 — `COPY ... TO STDOUT` (`COPY OUT`).**
  - Emit `CopyOutResponse`, stream `CopyData` chunks from `QueryService` with backpressure, and finish with `CopyDone` + `CommandComplete`.
- **FR-4.3 — Formats & Extended Query Support.**
  - Support PostgreSQL text, CSV, and binary formats (delegating encoding/decoding to `cascade-pgtypes`).
  - Support `COPY` invoked via both Simple Query (`Q`) and Extended Query (`Parse`/`Bind`/`Execute`).

---

## 5. Session State, Acceptor Hand-off, Placement & Proxying (`cascade-session`)

- **FR-5.1 — Connection Admission Limits.**
  - Enforce configurable `max_connections` (per node) with reserved superuser slots; reject excess connections with SQLSTATE `53300` (`too_many_connections`).
- **FR-5.2 — Acceptor Hand-off & Whole-Session Proxying.**
  - The acceptor runs on a housekeeper core, handles the startup state machine (FR-2.1), resolves `DatabaseId` from a local non-blocking metadata/placement cache (never blocking the accept loop on disk/network I/O) and `SessionIntent` (read-only if `default_transaction_read_only = on` or connected via a read-only endpoint; read-write otherwise). If the database name is unknown, return `3D000` when `hide_unknown_database = false` (single-box OSS default for ORM compatibility) or run a dummy SCRAM challenge before returning `28P01` when `hide_unknown_database = true` (multi-tenant managed service default).
  - Call `ConnectionPlacer::place(db, intent)`:
    - **`Local(core)`**: hand off the socket + parsed startup parameters to `core` via `Rt::hand_off` **before** running authentication and emitting `ReadyForQuery` (preventing in-flight query bytes from racing the hand-off). The session runs on `core` for its entire lifetime (`!Send`).
    - **`Proxy(leader_node)`** (managed service only): proxy the connection to the leader node immediately after `StartupMessage`. The edge node terminates client TLS and forwards the stream plus the `tls-server-end-point` channel-binding token (when TLS is active) over `cascade-net-api` to the leader, where the leader runs authentication against its local `CredentialSource` (preserving `SCRAM-SHA-256-PLUS` with zero remote catalog RPCs). If the leader moves or fails, drop the proxied connection cleanly so the client reconnects.
- **FR-5.3 — Per-Connection State & Transactional GUCs.**
  - Maintain per-core, lock-free session state: prepared statements, portals, session GUCs (`SET`, `SET LOCAL`, `SET TRANSACTION`, `SHOW`, `RESET`), current transaction handle, and `OpCtx`.
  - Session GUCs are transaction- and savepoint-aware: `SET` inside a rolled-back transaction reverts to its pre-transaction value; `SET LOCAL` reverts at transaction end or `ROLLBACK TO SAVEPOINT`. Emit `ParameterStatus` whenever a tracked GUC changes or reverts.
- **FR-5.4 — Session Reset Commands & Pooler-Free Semantics.**
  - Support `DISCARD ALL`, `DISCARD PLANS`, `DISCARD TEMP`, `RESET ALL`, and `DEALLOCATE ALL`.
  - Preserve full session semantics across transactions without a pooler: session prepared statements, temporary tables (`cascade-temptable`), session advisory locks, and `SET` parameters.
- **FR-5.5 — Read-Only Session Enforcement.**
  - A session placed as read-only rejects write statements with SQLSTATE `25006` (`read_only_sql_transaction`).
- **FR-5.6 — Timeouts & Dead-Peer Detection.**
  - Enforce `statement_timeout` (via `OpCtx::deadline`), `idle_in_transaction_session_timeout`, and `idle_session_timeout` using the injected `Rt` clock/sleep.
  - Enable configurable TCP keepalives on client sockets to detect half-open dead peers.
- **FR-5.7 — Async Delivery Hook (for deferred `cascade-notify`).**
  - Provide a frame-safe wake/delivery hook in `cascade-session` + `cascade-pgwire` so asynchronous `NotificationResponse` (`A`), `NoticeResponse` (`N`), and `ParameterStatus` (`S`) messages can wake an idle session and flush only at complete message boundaries without interleaving mid-frame.

---

## 6. Query Cancellation, Errors & Diagnostics (`cascade-pgwire` + `cascade-session`)

- **FR-6.1 — Cross-Node Routable Query Cancellation.**
  - Handle `CancelRequest` (`80877102`, `pid`, `secret_key`) on a new TCP connection.
  - Support both protocol 3.0 and PG 18 protocol 3.2 cancel keys:
    - **Protocol 3.2**: embed full routing metadata (`NodeId`, `CoreId`, local session ID) plus secret in the variable-length cancel key (up to 256 bytes).
    - **Protocol 3.0**: bit-pack compact routing metadata (`node_index` + local connection slot) into the 32-bit `pid` alongside the 32-bit `secret_key`, staying within the 32-bit budget at 50k connections/node.
  - In single-box mode, `CancelRequest` dispatches locally to the owning core via `Rt::submit_to`. In disaggregated mode, any node receiving `CancelRequest` routes it to the owning node via `cascade-net-api` and then to the owning core via `Rt::submit_to`. Validate the secret key in constant time, signal cancellation, and close the cancel connection without replying. Cancelled queries terminate with SQLSTATE `57014` (`query_canceled`).
- **FR-6.2 — Structured `ErrorResponse` (`ERROR` vs. `FATAL`) & `NoticeResponse`.**
  - Map all contract errors via `cascade-error` into PostgreSQL `ErrorResponse` fields: `S` (Severity), `V` (non-localized Severity), `C` (5-char SQLSTATE), `M` (Message), and optional `D` (Detail), `H` (Hint), `P` (Position), `s`/`t`/`c`/`n` (schema/table/column/constraint names).
  - Recoverable `ERROR` responses are followed by `ReadyForQuery` (at `Sync` or end of simple query). `FATAL` responses (`28P01`, `53300`, `57P01`, `08P01`) are **never** followed by `ReadyForQuery`; flush `ErrorResponse` and close the socket immediately.
  - Support `NoticeResponse` (`N`) for warnings, `RAISE NOTICE`, and informational messages.

---

## 7. Observability, Multi-Tenancy & System Views (`cascade-session`)

- **FR-7.1 — Tenant Context Propagation ([product-definition.md §8.1](../../../docs/product-definition.md#L297-L300)).**
  - Attach `DatabaseId` (and optional `TenantId`) to `OpCtx` from the startup handshake onward and pass it into every `QueryService` call.
  - Report per-database connection counts and session activity to `UsageSink` (`cascade-telemetry`).
- **FR-7.2 — Tracing & Structured Logs ([product-definition.md §8.2](../../../docs/product-definition.md#L311-L325)).**
  - Start a parent tracing span per query; extract W3C trace context from `application_name` when present.
  - Record the `serialize` query lifecycle phase and emit structured JSON logs with `trace_id`, `span_id`, `database_id`, and `query_id`.
- **FR-7.3 — `pg_stat_activity` Provider.**
  - Implement `SystemViewProvider` (`cascade-sysview-api`) in `cascade-session` to publish live connection state (`pid`, `datname`, `usename`, `application_name`, `state`, `query`, `query_start`, `xact_start`, `wait_event`, etc.) without blocking the hot path, filtered to the caller's database unless the caller holds a monitoring role.

---

## 8. Architectural, Layering & Verification Constraints

- **FR-8.1 — Layering & Isolation.**
  - `cascade-pgwire` and `cascade-session` depend only on L0 (`cascade-types`, `cascade-error`, `cascade-telemetry`, `cascade-sysview-api`, `cascade-rt-api`, `cascade-net-api`), L6 (`cascade-catalog-api`), L7 (`cascade-dataplane` contracts), and L8 (`cascade-query-api`, `cascade-pgtypes`). No direct dependencies on L8/L5/L2 implementations.
- **FR-8.2 — Thread Affinity (Architecture Rule 10).**
  - `cascade-pgwire` and per-connection state in `cascade-session` are `!Send` (single-core).
  - `SystemViewProvider` and the cancellation registry/router are `Send + Sync`.
- **FR-8.3 — Verification & Scale.**
  - Byte-exact golden tests for all wire messages (protocol 3.0 & 3.2, `NegotiateProtocolVersion`, `GSSENCRequest`, `SSLRequest`, SCRAM-SHA-256 / `-PLUS`, MD5, simple/extended query, `COPY`, `ErrorResponse`, `CancelRequest`).
  - Driver compatibility tests against `libpq`/`psql` (PG 18), `psycopg`, `pgx`, `node-postgres`, and JDBC (first against a scripted fake `QueryService`, then full stack).
  - Connection-scale target: 50,000 concurrent connections per node ([architecture-design.md](../../../docs/architecture-design.md#L782)).
