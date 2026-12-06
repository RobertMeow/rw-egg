use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Currently open client connections on the public port (for memory diagnostics).
pub static OPEN_CONNECTIONS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub struct Multiplexer {
    port: u16,
    api_snis: Vec<String>,
    xray_proxy_port: u16,
    api_internal_port: u16,
}

impl Multiplexer {
    pub fn new(
        port: u16,
        api_snis: Vec<String>,
        xray_proxy_port: u16,
        api_internal_port: u16,
    ) -> Self {
        Self { port, api_snis, xray_proxy_port, api_internal_port }
    }

    pub async fn run(self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let listener = TcpListener::bind(format!("0.0.0.0:{}", self.port)).await?;
        tracing::info!("Multiplexer listening on 0.0.0.0:{}", self.port);

        let api_snis = std::sync::Arc::new(self.api_snis);
        let xray_port = self.xray_proxy_port;
        let api_port = self.api_internal_port;

        loop {
            let (stream, addr) = listener.accept().await?;
            let api_snis = api_snis.clone();

            tokio::spawn(async move {
                OPEN_CONNECTIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let _guard = scopeguard(|| {
                    OPEN_CONNECTIONS.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                });
                if let Err(e) = handle_connection(stream, addr, &api_snis, xray_port, api_port).await {
                    tracing::debug!("Connection from {addr} error: {e}");
                }
            });
        }
    }
}

async fn handle_connection(
    mut stream: TcpStream,
    addr: std::net::SocketAddr,
    api_snis: &[String],
    xray_port: u16,
    api_port: u16,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    stream.set_nodelay(true)?;

    // Read the TLS ClientHello bytes to extract SNI.
    // Idle connections are held open until the first byte arrives (the panel
    // opens a TCP connection and waits before speaking TLS, and the upstream
    // Node.js server keeps such connections alive). Once data starts flowing,
    // the rest of the ClientHello must arrive within 2s; we buffer up to 8 KiB.
    const FIRST_BYTE_TIMEOUT: Duration = Duration::from_secs(120);
    const HELLO_TIMEOUT: Duration = Duration::from_millis(2000);

    let mut buf = Vec::with_capacity(8192);
    let mut tmp = [0u8; 1024];
    let started = Instant::now();
    let mut deadline = started + FIRST_BYTE_TIMEOUT;

    loop {
        let timeout = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(timeout, stream.read(&mut tmp)).await {
            Ok(Ok(0)) => {
                if buf.is_empty() {
                    tracing::info!("{addr} closed without sending data after {:?}", started.elapsed());
                    return Ok(());
                }
                break;
            }
            Ok(Ok(n)) => {
                if buf.is_empty() {
                    deadline = Instant::now() + HELLO_TIMEOUT;
                }
                buf.extend_from_slice(&tmp[..n]);
                if crate::sni::inspect(&buf) != crate::sni::ClientHello::Incomplete || buf.len() >= 8192 {
                    break;
                }
            }
            Ok(Err(e)) => return Err(e.into()),
            Err(_) => {
                if buf.is_empty() {
                    tracing::info!("{addr} idle for {:?} without data; closing", started.elapsed());
                    return Ok(());
                }
                break;
            }
        }
    }

    // A TLS ClientHello without SNI is the panel connecting by IP address
    // (upstream node doesn't look at SNI at all). Proxy clients (Reality/TLS)
    // always send SNI, so this doesn't steal xray traffic.
    let (is_api, sni) = match crate::sni::inspect(&buf) {
        crate::sni::ClientHello::Tls(None) => (true, None),
        crate::sni::ClientHello::Tls(Some(sni)) => {
            (api_snis.iter().any(|s| s.eq_ignore_ascii_case(&sni)), Some(sni))
        }
        _ => (false, None),
    };

    if is_api {
        tracing::info!("API connection from {addr} (SNI: {}) -> API", sni.as_deref().unwrap_or("<none>"));
        let mut api_stream = TcpStream::connect(format!("127.0.0.1:{api_port}")).await?;
        api_stream.write_all(&buf).await?;
        tokio::io::copy_bidirectional(&mut stream, &mut api_stream).await?;
    } else {
        tracing::debug!(
            "Proxy connection from {addr} (SNI: {:?}) -> xray:{xray_port}",
            sni
        );
        let mut xray_stream = match TcpStream::connect(format!("127.0.0.1:{xray_port}")).await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(
                    "Failed to connect to xray (from {addr}, SNI: {sni:?}, first byte: {:?}, {} bytes): {e}",
                    buf.first(),
                    buf.len()
                );
                return Err(e.into());
            }
        };
        xray_stream.write_all(&buf).await?;
        tokio::io::copy_bidirectional(&mut stream, &mut xray_stream).await?;
    }

    Ok(())
}

struct Guard<F: FnMut()>(F);
impl<F: FnMut()> Drop for Guard<F> {
    fn drop(&mut self) {
        (self.0)()
    }
}
fn scopeguard<F: FnMut()>(f: F) -> Guard<F> {
    Guard(f)
}
