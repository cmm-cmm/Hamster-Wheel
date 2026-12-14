//! Upgrade origin: answers any request with 101 websocket, then echoes bytes.
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[tokio::main(flavor = "current_thread")]
async fn main() {
    let addr = std::env::args().nth(1).unwrap_or("127.0.0.1:3911".into());
    let listener = tokio::net::TcpListener::bind(&addr).await.unwrap();
    loop {
        let (mut s, _) = listener.accept().await.unwrap();
        s.set_nodelay(true).ok();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            let mut head = Vec::new();
            loop {
                let n = match s.read(&mut buf).await { Ok(0) | Err(_) => return, Ok(n) => n };
                head.extend_from_slice(&buf[..n]);
                if let Some(end) = head.windows(4).position(|w| w == b"\r\n\r\n") {
                    let rest = head.split_off(end + 4);
                    if s.write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n").await.is_err() { return; }
                    if !rest.is_empty() && s.write_all(&rest).await.is_err() { return; }
                    break;
                }
            }
            loop {
                let n = match s.read(&mut buf).await { Ok(0) | Err(_) => return, Ok(n) => n };
                if s.write_all(&buf[..n]).await.is_err() { return; }
            }
        });
    }
}
