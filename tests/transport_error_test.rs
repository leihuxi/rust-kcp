//! Transient transport errors must not tear down the receive loops.
//!
//! On Windows, an ICMP "port unreachable" reply to an earlier datagram makes
//! the next `recv_from` on that UDP socket fail with `ConnectionReset`. That
//! error says nothing about the socket itself, so the listener and the client
//! recv task must skip it and keep receiving.

use kcp_tokio::{KcpConfig, KcpListener, KcpStream, Transport};
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UdpSocket;
use tokio::time::timeout;

/// UDP transport whose first `fail` receives return `ConnectionReset`.
struct FlakyTransport {
    socket: UdpSocket,
    fail: Mutex<usize>,
}

impl FlakyTransport {
    async fn bind(fail: usize) -> Arc<Self> {
        Arc::new(Self {
            socket: UdpSocket::bind("127.0.0.1:0").await.unwrap(),
            fail: Mutex::new(fail),
        })
    }
}

impl Transport for FlakyTransport {
    type Addr = SocketAddr;

    async fn send_to(&self, buf: &[u8], target: &SocketAddr) -> io::Result<usize> {
        self.socket.send_to(buf, target).await
    }

    async fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        {
            let mut fail = self.fail.lock().unwrap();
            if *fail > 0 {
                *fail -= 1;
                return Err(io::Error::from(io::ErrorKind::ConnectionReset));
            }
        }
        self.socket.recv_from(buf).await
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }
}

async fn echo_once(mut client: KcpStream<impl Transport>) {
    client.write_all(b"hello").await.unwrap();
    client.flush().await.unwrap();
    let mut buf = [0u8; 16];
    let n = timeout(Duration::from_secs(3), client.read(&mut buf))
        .await
        .expect("no echo within 3s")
        .unwrap();
    assert_eq!(&buf[..n], b"hello");
}

fn spawn_echo<T: Transport>(mut listener: KcpListener<T>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 64];
        let n = s.read(&mut buf).await.unwrap();
        s.write_all(&buf[..n]).await.unwrap();
        s.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn listener_survives_connection_reset() {
    let transport = FlakyTransport::bind(3).await;
    let listener = KcpListener::with_transport(transport, KcpConfig::new().fast_mode())
        .await
        .unwrap();
    let addr = *listener.local_addr();
    let server = spawn_echo(listener);

    let client = KcpStream::connect(addr, KcpConfig::new().fast_mode()).await.unwrap();
    echo_once(client).await;
    server.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn client_survives_connection_reset() {
    let listener = KcpListener::bind("127.0.0.1:0".parse().unwrap(), KcpConfig::new().fast_mode())
        .await
        .unwrap();
    let addr = *listener.local_addr();
    let server = spawn_echo(listener);

    let transport = FlakyTransport::bind(3).await;
    let client = KcpStream::connect_with_transport(transport, addr, KcpConfig::new().fast_mode())
        .await
        .unwrap();
    echo_once(client).await;
    server.await.unwrap();
}
