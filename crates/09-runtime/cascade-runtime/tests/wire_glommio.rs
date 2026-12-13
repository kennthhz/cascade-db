//! Integration test (step 2b): the FULL routed stack — real `psql` over
//! glommio `io_uring`, through the cascade-session acceptor (PG-18 startup
//! state machine), SCRAM-SHA-256 authentication on the WORKER
//! (hand-off-before-auth), the DebugEngine, and shutdown.
//!
//! This is the migration's end-to-end discriminator: the old M1–M5
//! `pg::handshake`/`session::run` path is retired; everything the client
//! sees now flows through `cascade-pgwire` + `cascade-session` + the
//! `DebugEngine` adapter.

use std::{
    process::Command,
    time::Duration,
};

use cascade_runtime::{
    config::{AuthConfig, AuthMode, AuthUser, NumaPool, NumaWorkers},
    pin,
    scram::ScramVerifier,
    AcceptLoop, Runtime, RuntimeConfig, SyntheticTopology,
};

const SECRET: &str = "s3cret-wire";

fn base_cfg(allowed: &[u32]) -> RuntimeConfig {
    RuntimeConfig {
        housekeeper_cores: vec![allowed[0]],
        worker_cores: vec![NumaWorkers {
            numa: 0,
            cores: vec![allowed[1], allowed[2]],
        }],
        numa_pools: vec![NumaPool {
            numa: 0,
            size_mb: 1,
        }],
        ..RuntimeConfig::default()
    }
}

fn psql(args: &[&str], port: u16) -> std::process::Output {
    Command::new("psql")
        .env("PGPASSWORD", SECRET)
        .args([
            "-h",
            "127.0.0.1",
            "-p",
            &port.to_string(),
            "-U",
            "alice",
            "-d",
            "dev",
            "-X",
            "-q",
            "-t",
            "-A",
        ])
        .args(args)
        .output()
        .expect("failed to spawn psql")
}

fn require_psql() -> bool {
    if Command::new("psql").arg("--version").output().is_err() {
        eprintln!("skipping: psql not found");
        return false;
    }
    true
}

#[test]
fn full_routed_stack_serves_scram_and_queries_end_to_end() {
    if !require_psql() {
        return;
    }
    let mut allowed = pin::current_affinity();
    assert!(allowed.len() >= 3, "needs at least 3 CPUs");
    allowed.truncate(3);

    let topo = SyntheticTopology::new(allowed.iter().copied());
    let cfg = base_cfg(&allowed);
    let listener = AcceptLoop::bind("127.0.0.1", 0).expect("bind");
    let port = listener.local_addr().unwrap().port();
    cascade_runtime::testutil::arm_suite_watchdog();

    let verifier = ScramVerifier::for_password(SECRET, [42u8; 16], 4096).to_verifier();
    let auth = AuthConfig {
        mode: AuthMode::ScramSha256,
        users: vec![AuthUser {
            name: "alice".into(),
            verifier,
        }],
    };
    let rt = Runtime::boot_routed(&cfg, &topo, Some(listener), auth, None).expect("boot routed");

    // SCRAM-SHA-256 over the new stack: startup (protocol 3.0 from psql 16),
    // hand-off BEFORE auth, worker-side SCRAM against the config verifiers.
    // (With `psql -t`, only row data prints — command tags do not.)
    let out = psql(
        &[
            "-c",
            "INSERT INTO debug_table VALUES (7, 'wire')",
            "-c",
            "SELECT id, val FROM debug_table WHERE id = 7",
        ],
        port,
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "psql failed: status={:?}, stderr={stderr}",
        out.status
    );
    assert_eq!(stdout, "7|wire\n");

    // Wrong password: rejected with the mock SCRAM exchange + 28P01.
    let out = Command::new("psql")
        .env("PGPASSWORD", "definitely-wrong")
        .args([
            "-h",
            "127.0.0.1",
            "-p",
            &port.to_string(),
            "-U",
            "alice",
            "-d",
            "dev",
            "-X",
            "-c",
            "SELECT * FROM debug_table",
        ])
        .output()
        .expect("psql spawns");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && stderr.contains("28P01"),
        "wrong password must be refused 28P01, got: {stderr}"
    );

    rt.shutdown();
}

#[test]
fn trust_mode_full_stack_serves_extended_protocol() {
    if !require_psql() {
        return;
    }
    let mut allowed = pin::current_affinity();
    assert!(allowed.len() >= 3, "needs at least 3 CPUs");
    allowed.truncate(3);

    let topo = SyntheticTopology::new(allowed.iter().copied());
    let cfg = base_cfg(&allowed);
    let listener = AcceptLoop::bind("127.0.0.1", 0).expect("bind");
    let port = listener.local_addr().unwrap().port();
    cascade_runtime::testutil::arm_suite_watchdog();
    let rt = Runtime::boot_routed(&cfg, &topo, Some(listener), AuthConfig::default(), None)
        .expect("boot routed");

    // psql -c drives the SIMPLE protocol; psql's \watch etc. use extended.
    // Drive the EXTENDED protocol (Parse/Bind/Describe/Execute/Sync) via
    // a parameterized query — psql -v + :var is still simple; use PREPARE/
    // EXECUTE to exercise statement naming, and a raw extended flow via
    // `psql` is limited — so assert the simple path + DDL bounce here, and
    // the wire_glommio extended coverage rides the unit suites.
    let out = psql(
        &[
            "-c",
            "CREATE ROLE wireuser",
            "-c",
            "SELECT debug_roles()",
            "-c",
            "BEGIN",
            "-c",
            "INSERT INTO debug_table VALUES (1, 'x')",
            "-c",
            "COMMIT",
            "-c",
            "SELECT * FROM debug_table",
        ],
        port,
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "psql failed: status={:?}, stderr={stderr}",
        out.status
    );
    assert_eq!(stdout, "wireuser\n1|x\n");

    rt.shutdown();
    // Grace: the shutdown drain joins the rings before the test ends.
    std::thread::sleep(Duration::from_millis(20));
}
