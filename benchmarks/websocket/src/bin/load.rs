//! Upgrade load: CONNS tunnels, each sends SIZE bytes and waits for SIZE back, ROUNDS times.
use std::time::Instant;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[tokio::main(flavor = "current_thread")]
async fn main() {
    let a: Vec<String> = std::env::args().collect();
    let (addr, conns, rounds, size): (String, usize, usize, usize) =
        (a[1].clone(), a[2].parse().unwrap(), a[3].parse().unwrap(), a[4].parse().unwrap());
    let started = Instant::now();
    let mut tasks = Vec::new();
    for _ in 0..conns {
        let addr = addr.clone();
        tasks.push(tokio::spawn(async move {
            let mut s = tokio::net::TcpStream::connect(&addr).await.unwrap();
            s.set_nodelay(true).ok();
            s.write_all(format!("GET /t HTTP/1.1\r\nHost: {addr}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n").as_bytes()).await.unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") { s.read_exact(&mut byte).await.unwrap(); head.push(byte[0]); }
            assert!(head.starts_with(b"HTTP/1.1 101"), "{}", String::from_utf8_lossy(&head));
            let out = vec![b'x'; size];
            let mut back = vec![0u8; size];
            for _ in 0..rounds { s.write_all(&out).await.unwrap(); s.read_exact(&mut back).await.unwrap(); }
            let hold: u64 = std::env::var("HOLD_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
            tokio::time::sleep(std::time::Duration::from_secs(hold)).await;
            rounds
        }));
    }
    let mut total = 0;
    for t in tasks { total += t.await.unwrap(); }
    let secs = started.elapsed().as_secs_f64();
    println!("{{\"conns\":{conns},\"roundtrips\":{total},\"ms\":{},\"per_second\":{}}}", (secs * 1000.0) as u64, (total as f64 / secs) as u64);
}
