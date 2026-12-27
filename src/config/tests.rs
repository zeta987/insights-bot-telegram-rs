use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

use super::telegram_http_settings;

/// The first `failures` connection attempts never reach a server.
#[derive(Clone, Default)]
struct Unreachable {
    failures: usize,
    attempts: Arc<AtomicUsize>,
}

impl Resolve for Unreachable {
    fn resolve(&self, _: Name) -> Resolving {
        let down = self.attempts.fetch_add(1, Ordering::SeqCst) < self.failures;
        Box::pin(async move {
            if down {
                return Err("synthetic outage".into());
            }
            let addrs: Addrs = Box::new(std::iter::once(SocketAddr::from(([127, 0, 0, 1], 0))));
            Ok(addrs)
        })
    }
}

/// Counts requests whose bytes arrived, then sends `reply` and closes.
async fn server(reply: &'static str) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let received = Arc::new(AtomicUsize::new(0));
    let count = received.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut buffer = [0; 1024];
            if socket.read(&mut buffer).await.is_ok_and(|n| n > 0) {
                count.fetch_add(1, Ordering::SeqCst);
                let _ = socket.write_all(reply.as_bytes()).await;
            }
        }
    });
    (format!("http://telegram.test:{port}/sendMessage"), received)
}

const OK: &str = "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok";

#[tokio::test]
async fn telegram_client_reopens_a_connection_that_never_opened() {
    let (url, received) = server(OK).await;
    let network = Unreachable {
        failures: 2,
        ..Default::default()
    };
    let client = telegram_http_settings()
        .dns_resolver(Arc::new(network.clone()))
        .build()
        .unwrap();

    let response = client.post(url).form(&[("text", "recap")]).send().await;

    assert_eq!(response.unwrap().status(), 200);
    assert_eq!(network.attempts.load(Ordering::SeqCst), 3);
    assert_eq!(received.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn telegram_client_stops_after_three_failed_connections() {
    let network = Unreachable {
        failures: usize::MAX,
        ..Default::default()
    };
    let client = telegram_http_settings()
        .dns_resolver(Arc::new(network.clone()))
        .build()
        .unwrap();

    let error = client
        .post("http://telegram.test/sendMessage")
        .form(&[("text", "recap")])
        .send()
        .await
        .unwrap_err();

    assert!(error.is_connect());
    assert_eq!(network.attempts.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn telegram_client_never_repeats_a_request_that_was_sent() {
    // An empty reply loses the answer. The others are definite responses.
    for reply in [
        "",
        "HTTP/1.1 502 Bad Gateway\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
        "HTTP/1.1 429 Too Many Requests\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
    ] {
        let (url, received) = server(reply).await;
        let client = telegram_http_settings()
            .dns_resolver(Arc::new(Unreachable::default()))
            .build()
            .unwrap();

        let result = client.post(url).form(&[("text", "recap")]).send().await;

        assert_eq!(result.is_err(), reply.is_empty());
        assert_eq!(received.load(Ordering::SeqCst), 1, "{reply}");
    }
}
