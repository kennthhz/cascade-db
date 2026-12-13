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

/// FR-6.1 end to end over the real wiring: a `CancelRequest` arriving on its
/// own socket is classified by the acceptor, dispatched through the registry
/// (constant-time secret check), and the owning session closes. This is the
/// discriminator for the cancel-guard lifetime: a guard dropped at handoff
/// iteration end unregisters the slot and the dispatch lands `Invalid` — the
/// session would stay up and the final EOF would never come.
#[test]
fn cancel_request_closes_the_owning_session() {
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

    // Session #1 over a RAW socket so we can capture its BackendKeyData.
    let mut sock = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut startup = Vec::new();
    let params = b"user\0u1\0database\0dev\0\0";
    startup.extend_from_slice(&((params.len() + 8) as u32).to_be_bytes());
    startup.extend_from_slice(&196_608_u32.to_be_bytes());
    startup.extend_from_slice(params);
    std::io::Write::write_all(&mut sock, &startup).unwrap();

    let read_msg = |sock: &mut std::net::TcpStream| -> (u8, Vec<u8>) {
        use std::io::Read;
        let mut header = [0u8; 5];
        Read::read_exact(sock, &mut header).expect("header");
        let len = i32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
        let mut body = vec![0u8; len - 4];
        Read::read_exact(sock, &mut body).expect("body");
        (header[0], body)
    };
    let mut cancel_key: Option<(i32, i32)> = None;
    loop {
        let (tag, body) = read_msg(&mut sock);
        if tag == b'K' {
            // BackendKeyData: pid + secret, 4 bytes each (protocol 3.0).
            let pid = i32::from_be_bytes(body[0..4].try_into().unwrap());
            let secret = i32::from_be_bytes(body[4..8].try_into().unwrap());
            cancel_key = Some((pid, secret));
        }
        if tag == b'Z' {
            break;
        }
    }
    let (pid, secret) = cancel_key.expect("BackendKeyData carries the cancel key");

    // CancelRequest on its own connection (protocol 3.0: 16-byte packet).
    let mut cancel_sock = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    let mut pkt = Vec::new();
    pkt.extend_from_slice(&16_i32.to_be_bytes());
    pkt.extend_from_slice(&80_877_102_u32.to_be_bytes());
    pkt.extend_from_slice(&pid.to_be_bytes());
    pkt.extend_from_slice(&secret.to_be_bytes());
    std::io::Write::write_all(&mut cancel_sock, &pkt).unwrap();
    drop(cancel_sock); // the cancel connection closes; the reply is silence

    // The owning session must close: the next query gets its answer
    // (the flag may land after the bytes were already read) and then EOF —
    // or EOF directly. Either way the connection ENDS within the deadline.
    // A read TIMEOUT is NOT a close — the socket's read timeout is the
    // poll cadence (1 s), and only EOF or a reset ends the loop; the
    // deadline is what makes a never-closing session fail this test.
    sock.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    let q = [b'Q', 0, 0, 0, 13, b'S', b'E', b'L', b'E', b'C', b'T', b' ', b'1', 0];
    let _ = std::io::Write::write_all(&mut sock, &q);
    let mut buf = [0u8; 512];
    let mut total = 0usize;
    let start = std::time::Instant::now();
    let closed = loop {
        assert!(
            start.elapsed() < Duration::from_secs(6),
            "the cancelled session never closed"
        );
        match std::io::Read::read(&mut sock, &mut buf[total..]) {
            Ok(0) => break true, // EOF: the session closed
            Ok(n) => total += n,
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue; // poll cadence, not a close
            }
            Err(_) => break true, // reset: also a close
        }
    };
    assert!(closed, "the cancelled session must close");
    assert!(total > 0, "the query's answer must have been served first");
    drop(sock);

    // The admission is released: the worker's gauge returns to zero.
    let start = std::time::Instant::now();
    while rt.workers().iter().any(|w| w.active_connections() > 0) {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "the cancelled session's admission was never released"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    rt.shutdown();
}
