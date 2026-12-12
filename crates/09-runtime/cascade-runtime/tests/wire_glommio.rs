//! Integration test: `cascade-session` + `cascade-pgwire` running natively on
//! `cascade-runtime`'s `glommio` (`io_uring`) executor with real `psql` over TCP.

use std::{
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32},
    },
    thread,
};

use cascade_pgwire::{StartupConfig, WireRng};
use cascade_runtime::{
    pg::{AuthPolicy, AuthedUser},
    tierc::{Catalog, ClusterSnapshot},
    wire_adapter::{
        RuntimeCredAdapter, RuntimeDebugQueryAdapter, RuntimePlacerAdapter, RuntimeRtAdapter,
    },
};
use cascade_session::{
    AcceptAction, Acceptor, CancelRegistry, CoreId, NodeId, Session, SessionConfig,
};
use glommio::{LocalExecutorBuilder, Placement as ExecPlacement, net::TcpListener};

struct TestRng(u64);
impl WireRng for TestRng {
    fn fill_bytes(&mut self, dest: &mut [u8]) {
        for b in dest {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1);
            *b = (self.0 >> 32) as u8;
        }
    }
}

#[test]
fn cascade_session_runs_on_glommio_io_uring_with_real_psql() {
    if Command::new("psql").arg("--version").output().is_err() {
        eprintln!("skipping glommio psql test: psql not found");
        return;
    }

    let (port_tx, port_rx) = std::sync::mpsc::channel::<u16>();

    let server = thread::spawn(move || {
        LocalExecutorBuilder::new(ExecPlacement::Unbound)
            .spawn(move || async move {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let port = listener.local_addr().unwrap().port();
                port_tx.send(port).unwrap();

                let stream = listener.accept().await.unwrap();
                let peer = stream.peer_addr().unwrap();

                // Build RuntimeCredAdapter from cascade-runtime's AuthPolicy (SCRAM-SHA-256).
                let verifier = cascade_runtime::scram::ScramVerifier::for_password(
                    "s3cret",
                    *b"0123456789abcdef",
                    4096,
                );
                let mut users = std::collections::HashMap::new();
                users.insert(
                    "alice".into(),
                    AuthedUser {
                        name: "alice".into(),
                        verifier,
                    },
                );
                let policy = AuthPolicy::ScramSha256(users);
                let creds = RuntimeCredAdapter::from_auth_policy(&policy, "18.1");

                let catalog = Arc::new(Catalog::new(ClusterSnapshot::build(
                    cascade_runtime::NumaAffinity::Cross,
                    &[0],
                )));
                let placer = RuntimePlacerAdapter::new(catalog, CoreId(0));
                let live = Arc::new(AtomicU32::new(0));
                let inflight = Arc::new(AtomicU32::new(0));
                let cfg = SessionConfig::default();
                let acceptor = Acceptor::new(cfg.clone(), StartupConfig::default(), live);
                let cancel_reg = CancelRegistry::new(NodeId(1));
                let mut rng = TestRng(42);

                let AcceptAction::HandOff {
                    core,
                    payload,
                    conn_guard,
                } = acceptor
                    .accept_one(stream, peer, false, &placer, &mut rng)
                    .await
                    .unwrap()
                else {
                    panic!("expected HandOff");
                };

                let (cancel_key, _flag, _cguard) =
                    cancel_reg.register(core, payload.startup.version, &mut rng);
                let mut sess = Session::authenticate_and_start(
                    payload,
                    cfg,
                    conn_guard,
                    inflight,
                    &creds,
                    cancel_key,
                    &mut rng,
                )
                .await
                .unwrap()
                .expect("SCRAM auth must succeed on glommio");

                let mut qs = RuntimeDebugQueryAdapter::default();
                let rt = RuntimeRtAdapter::new(
                    core,
                    Arc::new(AtomicBool::new(false)),
                    Arc::new(AtomicBool::new(false)),
                );
                sess.run(&mut qs, &rt).await.unwrap();
            })
            .unwrap()
            .join()
            .unwrap();
    });

    let port = port_rx.recv().unwrap();
    let out = Command::new("psql")
        .env("PGPASSWORD", "s3cret")
        .args([
            "-h",
            "127.0.0.1",
            "-p",
            &port.to_string(),
            "-U",
            "alice",
            "-d",
            "app",
            "-X",
            "-q",
            "-t",
            "-A",
            "-c",
            "SELECT 1",
        ])
        .output()
        .expect("failed to spawn psql");

    server.join().unwrap();

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "psql failed: status={:?}, stderr={stderr}",
        out.status
    );
    assert_eq!(stdout, "1\n");
}
