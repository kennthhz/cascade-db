# 08-wire: TDD Coding Task Breakdown (`cascade-pgwire` & `cascade-session`)

**Status:** Finalized v1.1, 2026-12-12 (adds explicit Goal + Exit Criteria per task and full PG 18 wire/design coverage).
**Design:** [wire-design.md](wire-design.md) (v0.2) | **Requirements:** [wire-requirements.md](wire-requirements.md) (v1.3).
**Methodology:** Strict **Red → Green → Gate** TDD. Every task begins by writing failing tests against public API stubs, implements the minimal code to pass, and verifies its exit criteria before moving on.

---

## Slice 1 — `cascade-pgwire` Core (Pure Codec, Zero Runtime/SQL Deps)

- **T1.1 — Error types & message ASTs (`error.rs`, `msg/frontend.rs`, `msg/backend.rs`)**
  - *Goal*: Lock down all PG 18 frontend/backend message types, `WireError`, `ErrorFields`, and `WireRng`.
  - *Red*: Write unit tests for `ErrorFields` (`ERROR` vs `FATAL`, SQLSTATE + optional fields), `FieldDesc` (6-field `RowDescription`), `TxnStatus`, `CancelKey` (3.0 & 3.2), and `ProtocolVersion` (`3.0`, `3.2`).
  - *Green*: Implement `error.rs`, `msg/mod.rs`, `msg/frontend.rs`, `msg/backend.rs`, and `lib.rs` constants/`WireRng`.
  - *Exit Criteria*: `cargo test -p cascade-pgwire` green; `cargo clippy -p cascade-pgwire --all-targets -- -D warnings` clean.

- **T1.2 — Frame encoder & golden-byte tests (`codec/encode.rs`)**
  - *Goal*: Encode every `BackendMsg` byte-for-byte identically to PostgreSQL 18 with bounded, shrinkable buffers.
  - *Red*: Write golden-byte tests for every `BackendMsg` (`AuthenticationOk`/`Cleartext`/`MD5`/`SASL*`, `NegotiateProtocolVersion`, `ParameterStatus`, `BackendKeyData` 3.0 & 3.2, `ReadyForQuery`, `ParseComplete`, `BindComplete`, `CloseComplete`, `NoData`, `EmptyQueryResponse`, `ParameterDescription`, `RowDescription` 6 fields, `DataRow` NULL `-1`/empty `0`/binary, `CommandComplete`, `PortalSuspended`, `Copy*Response`, `ErrorResponse`, `NoticeResponse`, `NotificationResponse`), plus high-water flush trigger and `shrink_idle_buffers()`.
  - *Green*: Implement bounded, coalescing `FrameEncoder`.
  - *Exit Criteria*: All golden-byte & buffer-shrink tests pass; zero clippy warnings.

- **T1.3 — Frame decoder & `FaultyStream` tests (`codec/decode.rs`, `testutil`)**
  - *Goal*: Decode every `FrontendMsg` incrementally and safely reject malformed/oversized frames.
  - *Red*: Write round-trip tests (all frontend messages incl. `PasswordMessage`/`SASL*`/`Close`/`Describe`), startup vs regular phase tests, `max_frame_bytes` rejection (`08P01` before alloc), length `< 4` (`08P01`), `Bind` param length `< -1` (`08P01`), missing NUL terminator (`08P01`), invalid UTF-8 (`22021`/`08P01`), `FunctionCall` (`'F'`, `0A000`), and `ByteAtATime` incremental decode tests.
  - *Green*: Implement bounded, cancel-safe `FrameDecoder` + `testutil::{SeededRng, FaultyStream}`.
  - *Exit Criteria*: All round-trip, malformed-input, and `ByteAtATime` tests pass; zero clippy warnings.

- **T1.4 — Slice 1 Gate**
  - *Goal*: Verify `cascade-pgwire` core compiles cleanly with zero runtime/SQL deps.
  - *Exit Criteria*: `cargo test -p cascade-pgwire` and `cargo clippy -p cascade-pgwire --all-targets -- -D warnings` green.

---

## Slice 2 — `cascade-pgwire` Transport, Startup, Auth & Connection Driver

- **T2.1 — Async `PgStream` & `rustls` TLS (`transport.rs`)**
  - *Goal*: Wrap any `AsyncRead + AsyncWrite` with `rustls` TLS 1.2/1.3 upgrade and channel-binding extraction.
  - *Red*: Write in-memory duplex tests for plaintext I/O, TLS 1.3 upgrade with self-signed cert, `tls-server-end-point` SHA-256 token extraction, `TlsPolicy::{Disabled, Optional, Required}`, and `WriteBackpressure(1)` flush.
  - *Green*: Implement `PgStream<S>` (`Plain | Tls(rustls::ServerConnection)`).
  - *Exit Criteria*: All transport/TLS/backpressure tests pass; zero clippy warnings.

- **T2.2 — Startup packet state machine (`startup.rs`)**
  - *Goal*: Implement the complete PG 18 startup negotiation state machine preserving pipelined `leftover` bytes.
  - *Red*: Write tests for `GSSENCRequest` (`'N'`) + `SSLRequest` (`'S'`/`'N'`) in both orders, `TlsPolicy::Required` rejecting plaintext (`28000`), duplicate `SSLRequest` (`08P01`), `SSLRequest` after TLS (`08P01`), `CancelRequest` before/after TLS, omitted `database` defaulting to `user`, missing `user` (`28000`), unsupported major (`2.0`/`4.0` → fatal), minor `3.3` / `_pq_.foo` → `NegotiateProtocolVersion`, `options` `-c`/`--`, `client_encoding` (`UTF8`/`UNICODE` ok, `LATIN1` → `0A000`), `replication=true` → `0A000`, and `PipelinedLeftover` preservation.
  - *Green*: Implement `startup.rs` returning `StartupOutcome::{Startup { msg, leftover }, Cancel(key)}`.
  - *Exit Criteria*: All startup state-machine tests pass; zero clippy warnings.

- **T2.3 — Authentication (`auth/mod.rs`, `auth/scram.rs`, `auth/md5.rs`)**
  - *Goal*: Implement constant-time, zeroizing SCRAM-SHA-256/`-PLUS`, MD5, and dummy SCRAM using injected `WireRng`.
  - *Red*: Write deterministic (`SeededRng`) tests for `SCRAM-SHA-256` (ok + bad password `28P01`), `SCRAM-SHA-256-PLUS` (local TLS token + forwarded edge token + mismatch `28P01`), `MD5` (ok + bad password), and dummy SCRAM flow (valid challenge → `28P01`).
  - *Green*: Implement `auth/mod.rs`, `auth/scram.rs`, `auth/md5.rs`.
  - *Exit Criteria*: All auth tests pass with deterministic seeds; zero clippy warnings.

- **T2.4 — `PgConnection<S>` driver & cancel-safety (`conn.rs`)**
  - *Goal*: Deliver the `!Send`, cancel-safe wire connection driver with `FATAL` close and async notice hook.
  - *Red*: Write tests proving `read_msg()` is strictly cancel-safe (drop mid-frame under `ByteAtATime`, flush `NotificationResponse`, resume with zero lost bytes), `send_fatal_and_close()` emits `FATAL` with no `ReadyForQuery` and closes stream, `enqueue_async`/`flush_async_if_idle` framing safety, and `!Send` static assertion.
  - *Green*: Implement `PgConnection<S>`.
  - *Exit Criteria*: All cancel-safety, `FATAL`, and `!Send` tests pass; zero clippy warnings.

- **T2.5 — Slice 2 Gate**
  - *Goal*: Verify complete `cascade-pgwire` crate passes all unit, golden-byte, and `FaultyStream` tests.
  - *Exit Criteria*: `cargo test -p cascade-pgwire` and `cargo clippy -p cascade-pgwire --all-targets -- -D warnings` green.

---

## Slice 3 — `cascade-session` Local Path (Acceptor, State & Query Protocols)

- **T3.1 — Crate scaffold, config, RAII guards & session fakes (`lib.rs`, `config.rs`, `testutil`)**
  - *Goal*: Establish `cascade-session` crate, `SessionConfig`, `HandoffPayload`, RAII guards, and all test fakes.
  - *Red*: Write tests for `FakeQueryService`, `FakeCredentialSource`, `FakePlacer`, `FakeRt`, and panic-unwind tests proving `ConnGaugeGuard`, `InFlightGuard`, `CancelGuard`, and `ActivityGuard` decrement/unregister on unwind.
  - *Green*: Create `crates/08-wire/cascade-session`, implement `config.rs`, `HandoffPayload`, RAII guards, and fakes.
  - *Exit Criteria*: `cargo test -p cascade-session` green; zero clippy warnings.

- **T3.2 — Session state, prepared/portal registries & transactional GUCs (`state/*`)**
  - *Goal*: Implement lock-free per-core session state with PostgreSQL-faithful lifetimes and GUC rollback.
  - *Red*: Write tests for unnamed overwrite vs named duplicate (`42P05`/`42P03`), `Close` no-op, portal transaction-end cleanup, DDL schema-version invalidation, `SET`/`SET LOCAL` rollback + `ParameterStatus` diff emission, `DISCARD ALL`/`RESET ALL`/`DEALLOCATE ALL`, and W3C `traceparent` extraction from `application_name`.
  - *Green*: Implement `state/mod.rs`, `state/prepared.rs`, `state/guc.rs`.
  - *Exit Criteria*: All state/prepared/GUC tests pass; zero clippy warnings.

- **T3.3 — Simple & Extended Query protocol loops (`protocol/simple.rs`, `protocol/extended.rs`)**
  - *Goal*: Drive `QueryService` for all simple and extended query flows with cooperative yielding and `serialize` tracing.
  - *Red*: Write tests for empty query, multi-statement implicit txn + stop-on-error, `CREATE DATABASE` in txn (`25001`), `FailedTxn` (`'E'`) rejecting queries with `25P02` until `ROLLBACK`, read-only write refusal (`25006`), pipelined `Parse+Bind+Describe+Execute+Sync`, error-skip-until-`Sync`, `Flush` (`'H'`) mid-pipeline without `ReadyForQuery`, `Bind` 0/1/N format codes + bad count (`08P01`), `Describe('S')` vs `Describe('P')`, `Execute` `max_rows` (`PortalSuspended` + non-row-returning completion), `Terminate` (`'X'`) mid-txn rollback, `Rt::should_yield()`, and `serialize` span phase.
  - *Green*: Implement `protocol/simple.rs` and `protocol/extended.rs`.
  - *Exit Criteria*: All simple & extended query tests pass; zero clippy warnings.

- **T3.4 — Per-core `Session` & Housekeeper `Acceptor` (`session.rs`, `acceptor.rs`)**
  - *Goal*: Wire end-to-end connection accept → hand-off → auth → query loop with all timeouts, limits, and runtime hooks.
  - *Red*: Write end-to-end tests for boot gate (`57P03`), `max_connections` (`53300`), `max_concurrent_handshakes`, `hide_unknown_database` (`3D000` vs dummy SCRAM `28P01`), hand-off before auth with `leftover` bytes, post-auth `superuser_reserved` (`53300`), post-auth `NegotiateProtocolVersion` emission, per-DB `server_version`, `shrink_idle_buffers()` after `ReadyForQuery`, `authentication_timeout`, `statement_timeout`, `idle_session_timeout`, runtime reaper trigger via `FakeRt`, TCP keepalives, and `!Send` static assertion.
  - *Green*: Implement `acceptor.rs` and `session.rs`.
  - *Exit Criteria*: All acceptor & session lifecycle tests pass; zero clippy warnings.

- **T3.5 — Slice 3 Gate**
  - *Goal*: Verify local `cascade-session` path is green end-to-end against fakes.
  - *Exit Criteria*: `cargo test -p cascade-session` and `cargo clippy -p cascade-session --all-targets -- -D warnings` green.

---

## Slice 4 — Hardening, Distributed & Driver Compatibility

- **T4.1 — `COPY IN` & `COPY OUT` (`protocol/copy.rs`)**
  - *Goal*: Implement streaming `COPY` with backpressure and mid-stream error resynchronization in simple & extended query.
  - *Red*: Write tests for `COPY IN` text/CSV/binary, 0-row `COPY IN` (`COPY 0`), `CopyFail` rollback, unexpected non-`Copy*` message mid-copy (`08P01`), mid-stream `QueryService` error draining `CopyData` until `CopyDone`/`Sync`, `COPY OUT` backpressure, and `COPY` via extended query.
  - *Green*: Implement `protocol/copy.rs` and wire into `simple.rs` + `extended.rs`.
  - *Exit Criteria*: All `COPY` tests pass; zero clippy warnings.

- **T4.2 — Cross-node `CancelRegistry` (`cancel.rs`)**
  - *Goal*: Support local and cross-node query cancellation for both protocol 3.0 and PG 18 protocol 3.2 keys.
  - *Red*: Write tests for protocol 3.0 bit-packed `pid` + 32-bit secret, protocol 3.2 variable-length key, constant-time secret check (wrong secret ignored), local `Rt::submit_to` cancel (`57014`), and cross-node `cascade-net-api` forwarding.
  - *Green*: Implement `cancel.rs` (`Send + Sync`, injected `WireRng`).
  - *Exit Criteria*: All cancel tests pass; zero clippy warnings.

- **T4.3 — `ActivityRegistry` (`pg_stat_activity`), `proxy.rs` & graceful drain**
  - *Goal*: Complete lock-free `pg_stat_activity`, whole-session proxying, and `57P01` graceful drain.
  - *Red*: Write tests for Tier A per-core activity slots + `submit_to` fan-in `SystemViewProvider::scan()` (DB-filtered vs monitoring role) + `UsageSink` reporting; `proxy.rs` forwarding `leftover` + `channel_binding` token and dropping cleanly on leader failure; graceful drain (`57P01` on idle, wait on `InFlightGuard` for active).
  - *Green*: Implement `activity.rs`, `proxy.rs`, and drain integration in `session.rs`.
  - *Exit Criteria*: All activity, proxy, and drain tests pass; zero clippy warnings.

- **T4.4 — Real Driver Compatibility Suite & Final Gate**
  - *Goal*: Prove real PostgreSQL 18 clients speak cleanly to `cascade-session` + `cascade-pgwire`.
  - *Exit Criteria*: `psql` (PG 18), `psycopg`, `pgx`, `node-postgres`, and JDBC smoke tests pass against `cascade-session` + `FakeQueryService`; full workspace `cargo test` and `cargo clippy --workspace --all-targets -- -D warnings` green.
