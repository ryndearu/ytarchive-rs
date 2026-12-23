use std::fs;
use std::future::Future;
use std::net::SocketAddr;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::http::Http;
use crate::types::Options;

/// Unique temporary directory deleted automatically on drop.
pub struct TestDir(PathBuf);

impl TestDir {
    pub fn new(tag: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("ytarchive-rs-{tag}-{}-{id}", std::process::id()));
        if path.exists() {
            fs::remove_dir_all(&path).unwrap();
        }
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Deref for TestDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for TestDir {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).ok();
    }
}

/// Shared default `Http` client so tests load the OS root certificates once.
pub fn client() -> Http {
    static CLIENT: OnceLock<Http> = OnceLock::new();
    CLIENT.get_or_init(|| Http::new(&Options::default(), Default::default()).unwrap()).clone()
}

/// Serves HTTP/1.1 (with keep-alive) on 127.0.0.1 until the test's runtime
/// stops. `respond` gets the request line and headers and returns the whole
/// response, or `None` to hang up without one (a transport error).
#[expect(clippy::disallowed_methods, reason = "a server belongs to no stream")]
pub async fn serve<Respond, Reply>(respond: Respond) -> SocketAddr
where
    Respond: Fn(String) -> Reply + Send + Sync + 'static,
    Reply: Future<Output = Option<Vec<u8>>> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let respond = Arc::new(respond);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let respond = respond.clone();
            tokio::spawn(async move {
                let mut buffer = [0u8; 4096];
                loop {
                    let mut count = 0;
                    let end = loop {
                        if let Some(pos) = buffer[..count].windows(4).position(|window| window == b"\r\n\r\n") {
                            break pos + 4;
                        }
                        if count == buffer.len() {
                            return;
                        }
                        match socket.read(&mut buffer[count..]).await {
                            Ok(0) | Err(_) => return,
                            Ok(read) => count += read,
                        }
                    };
                    let request = String::from_utf8_lossy(&buffer[..end]).into_owned();
                    let Some(response) = respond(request).await else {
                        return;
                    };
                    if socket.write_all(&response).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    addr
}

pub fn path(request: &str) -> &str {
    request.split_whitespace().nth(1).unwrap_or("/")
}

/// `headers` are extra `name: value\r\n` lines.
pub fn response(status: &str, headers: &str, body: &[u8]) -> Vec<u8> {
    let mut bytes = format!("HTTP/1.1 {status}\r\n{headers}content-length: {}\r\n\r\n", body.len()).into_bytes();
    bytes.extend_from_slice(body);
    bytes
}
