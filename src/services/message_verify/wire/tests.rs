//! Exercise the production sender and TL wrappers with synthetic inputs.
//! The independent gotd peer enforces the sequence and full nesting.
#[path = "../../../../tests/support/go_archive.rs"]
mod go_archive;

use super::{Disconnect, Login, VerifyError, authenticate, into_active};
use crate::services::message_verify::{AccessHash, MessagePage};
use grammers_mtproto::transport::Full;
use grammers_mtsender::{ServerAddr, connect_with_auth};
use std::{
    io::{BufRead, BufReader},
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::Duration,
};
use tokio::time::{Instant, timeout};

struct Peer(Child);
impl Drop for Peer {
    fn drop(&mut self) {
        if self.0.try_wait().is_ok_and(|status| status.is_none()) {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

fn spawn_peer(
    archive: PathBuf,
) -> (
    Peer,
    tempfile::TempDir,
    BufReader<std::process::ChildStdout>,
    SocketAddr,
) {
    let (dir, exe) = go_archive::build(
        &archive,
        include_bytes!("../../../../tests/support/mtproto/peer.go"),
    );
    let mut launch = Command::new(exe);
    launch.current_dir(dir.path()).env_clear();
    // Windows needs the system directory to initialize Winsock. Keep the
    // rest of the invoking shell's environment outside the peer.
    #[cfg(windows)]
    launch.env("SystemRoot", std::env::var_os("SystemRoot").unwrap());
    let mut peer = Peer(
        launch
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut reader = BufReader::new(peer.0.stdout.take().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    if !line.starts_with("PORT ") {
        let status = peer.0.try_wait().unwrap().and_then(|s| s.code());
        panic!(
            "test server startup failed (reported rejection: {}, code: {status:?})",
            line.trim() == "REJECT"
        );
    }
    let port: u16 = line
        .trim()
        .strip_prefix("PORT ")
        .expect("peer listen port")
        .parse()
        .unwrap();
    assert!(!matches!(port, 0 | 5432 | 6379));
    (
        peer,
        dir,
        reader,
        SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
    )
}

#[tokio::test]
async fn a_stalled_command_releases_the_next_request_even_after_its_caller_leaves() {
    // Keep the socket open without answering any request. Establish TCP
    // before pausing time so the clock cannot race the loopback handshake.
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    assert!(!matches!(address.port(), 5432 | 6379));
    let sender = connect_with_auth(Full::new(), ServerAddr::Tcp { address }, [0x42; 256])
        .await
        .unwrap();
    let (_silent_peer, _) = listener.accept().await.unwrap();
    let active = into_active(sender, None);
    tokio::time::pause();
    let start = Instant::now();
    let requests = async {
        assert!(
            timeout(Duration::from_secs(5), active.rpc.get_messages(&[1]))
                .await
                .is_err()
        );
        assert_eq!(
            active.rpc.get_messages(&[2]).await,
            Err(VerifyError::Unavailable)
        );
    };
    let (reason, ()) = timeout(Duration::from_secs(31), async {
        tokio::join!(active.driver, requests)
    })
    .await
    .expect("the stalled connection retained the next command");
    assert_eq!(reason, Disconnect::Transient);
    assert!(start.elapsed() >= Duration::from_secs(30));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn encrypted_loopback_enforces_all_wrappers_through_idle_ping_and_reconnect() {
    let Some(archive) = std::env::var_os("IB_TEST_MTP_ARCHIVE") else {
        assert_ne!(
            std::env::var("IB_REQUIRE_SERVICES").as_deref(),
            Ok("1"),
            "missing isolated Go archive for MTProto fixture"
        );
        eprintln!("skipping optional MTProto peer without IB_TEST_MTP_ARCHIVE");
        return;
    };
    let (mut peer, _dir, reader, address) =
        tokio::task::spawn_blocking(move || spawn_peer(archive.into()))
            .await
            .unwrap();
    let log =
        std::thread::spawn(move || reader.lines().map(|line| line.unwrap()).collect::<Vec<_>>());
    let login = Login {
        api_id: 9001,
        api_hash: "fixture-application".into(),
        token: "42:fixture-only".into(),
        bot_id: 42,
    };
    let start = Instant::now();
    let test = async {
        for n in 0..2 {
            let mut sender =
                connect_with_auth(Full::new(), ServerAddr::Tcp { address }, [0x42; 256])
                    .await
                    .unwrap();
            authenticate(&mut sender, &login, n == 1)
                .await
                .expect("wrapped test login");
            let active = into_active(sender, None);
            let driver = tokio::spawn(active.driver);
            if n == 0 {
                assert!(
                    active
                        .rpc
                        .get_channels(77, AccessHash(0))
                        .await
                        .unwrap()
                        .is_empty()
                );
                assert_eq!(
                    active
                        .rpc
                        .get_channel_messages(77, AccessHash(17), &[1, 2])
                        .await
                        .unwrap(),
                    MessagePage::NotModified
                );
                assert_eq!(
                    active.rpc.get_messages(&[7]).await.unwrap(),
                    MessagePage::NotModified
                );
                // This is a real protocol interval. The server rejects a call
                // before it has seen PingDelayDisconnect on this connection.
                tokio::time::sleep(Duration::from_secs(62)).await;
            }
            assert_eq!(
                active.rpc.get_messages(&[42]).await.unwrap(),
                MessagePage::NotModified
            );
            if n == 1 {
                // The peer keeps the TCP connection open even after revocation.
                // Only the final RPC should make the driver leave its dispatch loop.
                for expected in [VerifyError::Unavailable, VerifyError::ChannelInvalid] {
                    assert_eq!(
                        active.rpc.get_channels(77, AccessHash(0)).await,
                        Err(expected)
                    );
                }
                assert_eq!(
                    active
                        .rpc
                        .get_channel_messages(77, AccessHash(17), &[1, 2])
                        .await,
                    Err(VerifyError::Unavailable)
                );
                assert_eq!(
                    active
                        .rpc
                        .get_channel_messages(77, AccessHash(17), &[1, 2])
                        .await,
                    Ok(MessagePage::NotModified)
                );
                assert_eq!(
                    active.rpc.get_channels(77, AccessHash(0)).await,
                    Err(VerifyError::Unavailable)
                );
                assert_eq!(
                    timeout(Duration::from_secs(5), driver)
                        .await
                        .unwrap()
                        .unwrap(),
                    Disconnect::Revoked
                );
                continue;
            }
            drop(active.rpc);
            timeout(Duration::from_secs(5), driver)
                .await
                .unwrap()
                .unwrap();
        }
    };
    timeout(Duration::from_secs(120), test)
        .await
        .expect("local wire test timed out");
    assert!(start.elapsed() >= Duration::from_secs(60));
    assert!(
        peer.0.wait().unwrap().success(),
        "local peer rejected a frame"
    );
    let events = log.join().unwrap();
    let sequence: Vec<_> = events
        .iter()
        .map(String::as_str)
        .filter(|event| !matches!(*event, "ACK" | "CONTAINER" | "SALTS"))
        .collect();
    assert_eq!(
        sequence,
        [
            "CONNECT",
            "INIT",
            "SELF",
            "LOGIN",
            "SELF",
            "CHANNELS",
            "CHANNEL_MESSAGES",
            "BASIC_MESSAGES",
            "PING",
            "BASIC_MESSAGES",
            "CONNECT",
            "INIT",
            "SELF",
            "SELF",
            "BASIC_MESSAGES",
            "PRIVATE",
            "INVALID",
            "MESSAGE_ERROR",
            "RECOVERED",
            "REVOKED"
        ]
    );
    assert!(events.iter().any(|e| e == "ACK"));
    assert!(events.iter().any(|e| e == "CONTAINER"));
    eprintln!(
        "MTProto test peer accepted {:?} over {} whole seconds",
        events,
        start.elapsed().as_secs()
    );
}
