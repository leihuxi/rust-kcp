//! End-to-end loopback benchmark through the async layer (listener, actor,
//! UDP sockets), which the criterion benches over the bare engine don't cover.
//!
//! Measures one-way bulk throughput via `AsyncWrite` and the 64-byte message
//! rate via `send`/`recv`. Run with:
//!
//! ```text
//! cargo run --release --example bulk_bench
//! ```
use kcp_tokio::{KcpConfig, KcpListener, KcpStream};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn cfg() -> KcpConfig {
    KcpConfig::new().fast_mode().window_size(1024, 1024).keep_alive(None)
}

async fn bulk(total: usize, chunk: usize) -> f64 {
    let mut l = KcpListener::bind("127.0.0.1:0".parse().unwrap(), cfg()).await.unwrap();
    let addr = *l.local_addr();
    let srv = tokio::spawn(async move {
        let (mut s, _) = l.accept().await.unwrap();
        let mut buf = vec![0u8; 65536];
        let mut got = 0;
        let start = Instant::now();
        while got < total {
            got += s.read(&mut buf).await.unwrap();
        }
        start.elapsed()
    });
    let mut c = KcpStream::connect(addr, cfg()).await.unwrap();
    let data = vec![7u8; chunk];
    let mut sent = 0;
    while sent < total {
        c.write_all(&data).await.unwrap();
        sent += chunk;
    }
    let el = tokio::time::timeout(Duration::from_secs(60), srv).await.unwrap().unwrap();
    total as f64 / el.as_secs_f64() / 1e6
}

async fn msgs(n: usize, size: usize) -> f64 {
    let mut l = KcpListener::bind("127.0.0.1:0".parse().unwrap(), cfg()).await.unwrap();
    let addr = *l.local_addr();
    let srv = tokio::spawn(async move {
        let (mut s, _) = l.accept().await.unwrap();
        let start = Instant::now();
        for _ in 0..n {
            s.recv().await.unwrap().unwrap();
        }
        start.elapsed()
    });
    let c = KcpStream::connect(addr, cfg()).await.unwrap();
    let data = vec![7u8; size];
    for _ in 0..n {
        c.send(&data).await.unwrap();
    }
    let el = tokio::time::timeout(Duration::from_secs(60), srv).await.unwrap().unwrap();
    n as f64 / el.as_secs_f64()
}

#[tokio::main]
async fn main() {
    for _ in 0..3 {
        let mb = bulk(256 << 20, 64 << 10).await;
        let rate = msgs(200_000, 64).await;
        println!("bulk {:.0} MB/s   64B msgs {:.0}k msg/s", mb, rate / 1e3);
    }
}
