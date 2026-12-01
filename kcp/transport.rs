//! Abstract transport layer for KCP
//!
//! The [`Transport`] trait allows KCP to run over any async datagram transport,
//! not just UDP. Enable the `tokio` feature (on by default) for the built-in
//! [`UdpTransport`] implementation backed by `tokio::net::UdpSocket`.

use bytes::Bytes;
use std::fmt::{Debug, Display};
use std::future::Future;
use std::hash::Hash;
use std::io;

/// Marker trait for address types used by [`Transport`] implementations.
///
/// Any type satisfying the required bounds automatically implements `Addr`
/// via the blanket impl. This keeps bound lists short elsewhere.
pub trait Addr: Clone + Eq + Hash + Send + Sync + Debug + Display + 'static {}

impl<T: Clone + Eq + Hash + Send + Sync + Debug + Display + 'static> Addr for T {}

/// Async datagram transport used by [`KcpStream`](crate::stream::KcpStream)
/// and [`KcpListener`](crate::listener::KcpListener).
///
/// Implementors provide send/receive operations addressed by an associated
/// [`Addr`] type. The built-in [`UdpTransport`] uses `SocketAddr`.
pub trait Transport: Send + Sync + 'static {
    /// The address type used to identify endpoints.
    type Addr: Addr;

    /// Send `buf` to `target`, returning the number of bytes written.
    fn send_to<'a>(
        &'a self,
        buf: &'a [u8],
        target: &'a Self::Addr,
    ) -> impl Future<Output = io::Result<usize>> + Send + 'a;

    /// Receive a datagram into `buf`, returning `(bytes_read, source_address)`.
    fn recv_from<'a>(
        &'a self,
        buf: &'a mut [u8],
    ) -> impl Future<Output = io::Result<(usize, Self::Addr)>> + Send + 'a;

    /// Return the local address this transport is bound to.
    fn local_addr(&self) -> io::Result<Self::Addr>;

    /// Send several datagrams to `target`, in order.
    ///
    /// The engine produces its output in bursts (data segments plus packed
    /// ACKs), so a transport that can submit many datagrams per system call
    /// should override this. The default calls [`send_to`](Self::send_to)
    /// once per datagram, attempts every datagram even if one fails (UDP is
    /// lossy anyway and KCP retransmits), and returns the last error.
    fn send_many<'a>(
        &'a self,
        bufs: &'a [Bytes],
        target: &'a Self::Addr,
    ) -> impl Future<Output = io::Result<()>> + Send + 'a {
        async move {
            let mut result = Ok(());
            for buf in bufs {
                if let Err(e) = self.send_to(buf, target).await {
                    result = Err(e);
                }
            }
            result
        }
    }

    /// Receive one or more datagrams, appending each to `out`.
    ///
    /// Waits until at least one datagram is available. `scratch` is a
    /// reusable buffer owned by the caller; implementations may resize it.
    /// The default receives a single datagram via
    /// [`recv_from`](Self::recv_from).
    ///
    /// The receive loops call this inside `tokio::select!`, so it must be
    /// cancel-safe: if the future is dropped before completing, no datagram
    /// may be lost.
    fn recv_batch<'a>(
        &'a self,
        scratch: &'a mut Vec<u8>,
        out: &'a mut Vec<(Bytes, Self::Addr)>,
    ) -> impl Future<Output = io::Result<()>> + Send + 'a {
        async move {
            if scratch.len() < MAX_DATAGRAM {
                scratch.resize(MAX_DATAGRAM, 0);
            }
            let (n, addr) = self.recv_from(scratch).await?;
            out.push((Bytes::copy_from_slice(&scratch[..n]), addr));
            Ok(())
        }
    }
}

/// Largest UDP payload; receive buffers must hold at least this much.
pub(crate) const MAX_DATAGRAM: usize = 65536;

/// True for `recv_from` errors that describe an earlier datagram rather than
/// the socket itself, so the receive loop should skip them and keep going.
///
/// On Windows, an ICMP "port unreachable" reply to something we sent makes
/// the next `recv_from` fail with `ConnectionReset` (WSAECONNRESET). On a
/// server socket that one vanished client would otherwise stop the receive
/// loop for every session. Linux reports `ConnectionRefused` the same way on
/// connected sockets.
pub(crate) fn is_transient_recv_error(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::Interrupted
            | io::ErrorKind::WouldBlock
    )
}

// ---------------------------------------------------------------------------
// UdpTransport — default implementation backed by tokio::net::UdpSocket
// ---------------------------------------------------------------------------

#[cfg(feature = "tokio")]
mod udp {
    use super::*;
    use std::net::SocketAddr;
    use tokio::net::UdpSocket;

    /// Default [`Transport`] implementation wrapping a `tokio::net::UdpSocket`.
    ///
    /// With the `batch-io` feature, bursts are sent and received with fewer
    /// system calls via [`quinn-udp`](https://docs.rs/quinn-udp): UDP GSO on
    /// send and `recvmmsg` + GRO on receive (Linux; other platforms fall back
    /// to one datagram per call). With `batch-io` enabled, receive through
    /// [`Transport::recv_batch`] rather than `recv_from`: GRO may coalesce
    /// several datagrams into one buffer, which only `recv_batch` splits.
    pub struct UdpTransport {
        socket: UdpSocket,
        #[cfg(feature = "batch-io")]
        state: Option<quinn_udp::UdpSocketState>,
    }

    impl UdpTransport {
        /// Bind a new UDP socket to `addr`.
        pub async fn bind(addr: impl tokio::net::ToSocketAddrs) -> io::Result<Self> {
            let socket = UdpSocket::bind(addr).await?;
            Ok(Self::new(socket))
        }

        /// Wrap an existing `UdpSocket`.
        pub fn new(socket: UdpSocket) -> Self {
            Self {
                // Batch I/O is an optimisation: if the socket can't be
                // configured for it, keep working one datagram at a time.
                #[cfg(feature = "batch-io")]
                state: quinn_udp::UdpSocketState::new((&socket).into()).ok(),
                socket,
            }
        }
    }

    impl Transport for UdpTransport {
        type Addr = SocketAddr;

        async fn send_to(&self, buf: &[u8], target: &SocketAddr) -> io::Result<usize> {
            self.socket.send_to(buf, target).await
        }

        async fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
            self.socket.recv_from(buf).await
        }

        fn local_addr(&self) -> io::Result<SocketAddr> {
            self.socket.local_addr()
        }

        #[cfg(feature = "batch-io")]
        async fn send_many(&self, bufs: &[Bytes], target: &SocketAddr) -> io::Result<()> {
            match &self.state {
                Some(state) if state.max_gso_segments() > 1 => {
                    batch::send_gso(&self.socket, state, bufs, *target).await
                }
                _ => {
                    let mut result = Ok(());
                    for buf in bufs {
                        if let Err(e) = self.socket.send_to(buf, target).await {
                            result = Err(e);
                        }
                    }
                    result
                }
            }
        }

        #[cfg(feature = "batch-io")]
        async fn recv_batch(
            &self,
            scratch: &mut Vec<u8>,
            out: &mut Vec<(Bytes, SocketAddr)>,
        ) -> io::Result<()> {
            match &self.state {
                Some(state) => batch::recv(&self.socket, state, scratch, out).await,
                None => {
                    if scratch.len() < MAX_DATAGRAM {
                        scratch.resize(MAX_DATAGRAM, 0);
                    }
                    let (n, addr) = self.socket.recv_from(scratch).await?;
                    out.push((Bytes::copy_from_slice(&scratch[..n]), addr));
                    Ok(())
                }
            }
        }
    }

    #[cfg(feature = "batch-io")]
    mod batch {
        use super::*;
        use quinn_udp::{RecvMeta, Transmit, UdpSocketState, BATCH_SIZE};
        use std::io::IoSliceMut;
        use tokio::io::Interest;

        /// Kernel limit on the total payload of one GSO send.
        const MAX_GSO_BYTES: usize = 65000;

        /// Length of the longest prefix of `bufs` that one GSO send can carry:
        /// segments of equal size, except that the last may be shorter.
        pub(super) fn gso_run(bufs: &[Bytes], max_segments: usize) -> usize {
            let seg = bufs[0].len();
            let mut total = 0;
            let mut n = 0;
            for b in bufs.iter().take(max_segments) {
                if b.len() > seg || total + b.len() > MAX_GSO_BYTES {
                    break;
                }
                total += b.len();
                n += 1;
                if b.len() < seg {
                    break; // a short segment must be the last one
                }
            }
            n.max(1)
        }

        pub(super) async fn send_gso(
            socket: &UdpSocket,
            state: &UdpSocketState,
            bufs: &[Bytes],
            target: SocketAddr,
        ) -> io::Result<()> {
            let mut result = Ok(());
            let mut joined = Vec::new();
            let mut rest = bufs;
            while !rest.is_empty() {
                let n = gso_run(rest, state.max_gso_segments());
                let (run, tail) = rest.split_at(n);
                rest = tail;

                let contents: &[u8] = if n == 1 {
                    &run[0]
                } else {
                    joined.clear();
                    for b in run {
                        joined.extend_from_slice(b);
                    }
                    &joined
                };
                let transmit = Transmit {
                    destination: target,
                    ecn: None,
                    contents,
                    segment_size: (n > 1).then(|| run[0].len()),
                    src_ip: None,
                };
                let sent = socket
                    .async_io(Interest::WRITABLE, || state.try_send(socket.into(), &transmit))
                    .await;
                if let Err(e) = sent {
                    // GSO can be refused at runtime (e.g. by the NIC driver);
                    // fall back to plain sends so this burst still goes out.
                    result = Err(e);
                    for b in run {
                        if let Err(e) = socket.send_to(b, target).await {
                            result = Err(e);
                        }
                    }
                }
            }
            result
        }

        pub(super) async fn recv(
            socket: &UdpSocket,
            state: &UdpSocketState,
            scratch: &mut Vec<u8>,
            out: &mut Vec<(Bytes, SocketAddr)>,
        ) -> io::Result<()> {
            // One full-size slot per batch entry: with GRO a slot can hold
            // many coalesced datagrams, so it must fit the largest burst.
            if scratch.len() < BATCH_SIZE * MAX_DATAGRAM {
                scratch.resize(BATCH_SIZE * MAX_DATAGRAM, 0);
            }
            let mut meta = [RecvMeta::default(); BATCH_SIZE];
            let count = {
                let mut slices: Vec<IoSliceMut<'_>> = scratch
                    .chunks_mut(MAX_DATAGRAM)
                    .take(BATCH_SIZE)
                    .map(IoSliceMut::new)
                    .collect();
                socket
                    .async_io(Interest::READABLE, || {
                        state.recv(socket.into(), &mut slices, &mut meta)
                    })
                    .await?
            };
            for (i, m) in meta.iter().take(count).enumerate() {
                let slot = &scratch[i * MAX_DATAGRAM..i * MAX_DATAGRAM + m.len];
                let stride = if m.stride == 0 { m.len } else { m.stride };
                for dgram in slot.chunks(stride.max(1)) {
                    out.push((Bytes::copy_from_slice(dgram), m.addr));
                }
            }
            Ok(())
        }

        #[cfg(test)]
        mod tests {
            use super::gso_run;
            use bytes::Bytes;

            fn bufs(lens: &[usize]) -> Vec<Bytes> {
                lens.iter().map(|&n| Bytes::from(vec![0u8; n])).collect()
            }

            #[test]
            fn gso_run_groups_equal_segments_and_one_short_tail() {
                assert_eq!(gso_run(&bufs(&[1400, 1400, 1400, 600, 1400]), 64), 4);
                assert_eq!(gso_run(&bufs(&[1400, 1400, 1500]), 64), 2);
                assert_eq!(gso_run(&bufs(&[24]), 64), 1);
                assert_eq!(gso_run(&bufs(&[1400; 10]), 4), 4);
                // Total payload is capped below the kernel's 64 KiB limit.
                assert_eq!(gso_run(&bufs(&[1400; 100]), 128), 46);
            }
        }
    }
}

#[cfg(feature = "tokio")]
pub use udp::UdpTransport;
