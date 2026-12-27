//! A loopback proxy in front of the disposable Redis, so a test can hold back
//! replies or drop live connections without touching the shared server.

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::watch,
};

pub struct RedisProxy {
    pub port: u16,
    delay_ms: Arc<AtomicU64>,
    cut: watch::Sender<()>,
}

impl RedisProxy {
    /// `None` when no disposable Redis is configured, like the fixture.
    pub async fn start() -> Option<Self> {
        let upstream = super::services::test_port("IB_TEST_REDIS_PORT")?;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let delay_ms = Arc::new(AtomicU64::new(0));
        let cut = watch::channel(()).0;
        tokio::spawn({
            let (delay_ms, cut) = (delay_ms.clone(), cut.clone());
            async move {
                while let Ok((client, _)) = listener.accept().await {
                    let server = TcpStream::connect(("127.0.0.1", upstream)).await.unwrap();
                    let (delay_ms, mut cut) = (delay_ms.clone(), cut.subscribe());
                    tokio::spawn(async move {
                        let (mut from_client, mut to_client) = client.into_split();
                        let (mut from_server, mut to_server) = server.into_split();
                        let replies = async {
                            let mut buffer = [0; 4096];
                            while let Ok(read) = from_server.read(&mut buffer).await {
                                let delay = delay_ms.load(Ordering::SeqCst);
                                tokio::time::sleep(Duration::from_millis(delay)).await;
                                if read == 0 || to_client.write_all(&buffer[..read]).await.is_err()
                                {
                                    break;
                                }
                            }
                        };
                        tokio::select! {
                            _ = tokio::io::copy(&mut from_client, &mut to_server) => {}
                            () = replies => {}
                            _ = cut.changed() => {}
                        }
                    });
                }
            }
        });
        Some(Self {
            port,
            delay_ms,
            cut,
        })
    }

    /// Hold back every following reply. Redis still executes at once.
    pub fn delay_replies(&self, delay: Duration) {
        let millis = u64::try_from(delay.as_millis()).unwrap();
        self.delay_ms.store(millis, Ordering::SeqCst);
    }

    /// Close every live connection. New ones are accepted normally.
    pub fn drop_connections(&self) {
        self.cut.send_replace(());
    }
}
