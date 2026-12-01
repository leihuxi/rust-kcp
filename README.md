# KCP Rust

[![Crates.io](https://img.shields.io/crates/v/kcp-tokio.svg)](https://crates.io/crates/kcp-tokio)
[![Documentation](https://docs.rs/kcp-tokio/badge.svg)](https://docs.rs/kcp-tokio)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)

A high-performance async Rust implementation of KCP - A Fast and Reliable ARQ Protocol built on top of Tokio.

## Features

- **Async-First Design**: Built from ground up for async/await with Tokio integration
- **Zero-Copy**: Efficient buffer management using the `bytes` crate
- **Connection-Oriented**: High-level connection abstractions (`KcpStream`, `KcpListener`)
- **Backpressure Both Ways**: Bounded send/receive paths — a fast writer over a
  slow link blocks instead of growing memory without bound; received data is
  never dropped after being acknowledged
- **Graceful Close**: Drains and acknowledges in-flight data before shutdown so
  the tail of a stream isn't lost
- **Event-Driven Scheduling**: Sleeps until the next real protocol deadline
  instead of polling every interval — idle connections cost almost nothing
- **Monotonic Clock**: RTT/RTO immune to wall-clock (NTP) jumps
- **Protocol Compatible**: Interoperable with the original C KCP and `tokio_kcp`
- **Observability**: Integrated tracing support and per-stream `stats()`
- **Multiple Performance Modes**: Normal, Fast, Turbo, Gaming presets

## Installation

Add this to your `Cargo.toml`:

```toml
[dependencies]
kcp-tokio = "0.7"
tokio = { version = "1.0", features = ["full"] }
```

### Optional features

| Feature | Default | What it does |
|---------|---------|--------------|
| `tokio` | on | Tokio runtime integration (`KcpStream`, `KcpListener`, `UdpTransport`) |
| `batch-io` | off | Batched UDP I/O via [quinn-udp](https://docs.rs/quinn-udp): GSO on send, `recvmmsg` + GRO on receive (Linux). Roughly 7x bulk throughput on Linux loopback. Requires Rust 1.88+ |

```toml
kcp-tokio = { version = "0.7", features = ["batch-io"] }
```

## Quick Start

### Client

```rust
use kcp_tokio::{KcpConfig, KcpStream};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = KcpConfig::new().fast_mode();
    let mut stream = KcpStream::connect("127.0.0.1:12345".parse()?, config).await?;

    // Send data
    stream.write_all(b"Hello, KCP!").await?;

    // Receive response
    let mut buffer = [0u8; 1024];
    let n = stream.read(&mut buffer).await?;
    println!("Received: {}", String::from_utf8_lossy(&buffer[..n]));

    Ok(())
}
```

### Server

```rust
use kcp_tokio::{KcpConfig, KcpListener};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = KcpConfig::realtime();
    let mut listener = KcpListener::bind("127.0.0.1:12345".parse()?, config).await?;

    println!("Server listening on 127.0.0.1:12345");

    while let Ok((mut stream, addr)) = listener.accept().await {
        println!("New connection from {}", addr);
        tokio::spawn(async move {
            let mut buf = [0u8; 1024];
            while let Ok(n) = stream.read(&mut buf).await {
                if n == 0 { break; }
                let _ = stream.write_all(&buf[..n]).await;
            }
        });
    }

    Ok(())
}
```

## Architecture

```
┌─────────────────────────────────────────────────────────────┐
│                    Application Layer                         │
│              (User code using KcpStream/KcpListener)         │
├─────────────────────────────────────────────────────────────┤
│                    High-Level API Layer                      │
│                  KcpStream    KcpListener                    │
│           (AsyncRead/AsyncWrite, TCP-like interface)         │
├─────────────────────────────────────────────────────────────┤
│                    Protocol Core Layer                       │
│                       KcpEngine                              │
│        (ARQ logic, congestion control, retransmission)       │
├─────────────────────────────────────────────────────────────┤
│                    Common Layer                              │
│         KcpSegment, KcpHeader, BufferPool, Constants         │
├─────────────────────────────────────────────────────────────┤
│                    Transport Layer                           │
│          Generic Transport trait (UDP default)               │
└─────────────────────────────────────────────────────────────┘
```

## Configuration

### Performance Presets

```rust
// Gaming - ultra-low latency (3ms update interval)
let config = KcpConfig::gaming();

// Real-time communication (8ms update interval)
let config = KcpConfig::realtime();

// File transfer - high throughput
let config = KcpConfig::file_transfer();

// Testing with packet loss simulation
let config = KcpConfig::testing(0.1); // 10% packet loss
```

### Performance Modes

| Mode | Update Interval | Resend | Congestion Control | Use Case |
|------|----------------|--------|-------------------|----------|
| Normal | 40ms | 0 | Yes | General purpose |
| Fast | 8ms | 2 | Yes | Low latency |
| Turbo | 4ms | 1 | No | Maximum speed |
| Gaming | 3ms | 1 | No | Real-time games |

### Custom Configuration

```rust
use std::time::Duration;

let config = KcpConfig::new()
    .fast_mode()
    .window_size(128, 128)
    .mtu(1400)
    .connect_timeout(Duration::from_secs(10))
    .keep_alive(Some(Duration::from_secs(30)))
    .stream_mode(true);
```

## Examples

```bash
# Run performance test server
cargo run --example perf_test_server -- 127.0.0.1:12345 gaming

# Run performance test client
cargo run --example perf_test_client -- 127.0.0.1:12345

# Run simple echo example
cargo run --example simple_echo
```

## Testing

```bash
# Run all tests
cargo test

# Run resilience tests (packet loss, reorder, concurrent connections)
cargo test --test resilience_test

# Run benchmarks
cargo bench

# Run with logging
RUST_LOG=debug cargo test -- --nocapture

# Run clippy
cargo clippy --all-targets -- --deny clippy::all
```

## Documentation

Detailed documentation is available in the [`doc/`](doc/) directory:

| Document | Description |
|----------|-------------|
| [ARCHITECTURE.md](doc/ARCHITECTURE.md) | System architecture and design |
| [MODULES.md](doc/MODULES.md) | Module reference and APIs |
| [USAGE.md](doc/USAGE.md) | Usage guide and examples |
| [TESTING.md](doc/TESTING.md) | Testing guide |

## Performance

KCP provides significant latency improvements over TCP:

- **30-40% lower latency** in typical network conditions
- **Better performance** on lossy networks
- **Configurable trade-offs** between latency and bandwidth

### Optimizations in this Implementation

- **Actor-based lock-free architecture**: KcpEngine runs in a single dedicated tokio task, eliminating `Arc<Mutex<>>` contention
- **Generic Transport trait**: Associated `Addr` type with RPITIT — zero heap allocation on hot path (no `Pin<Box<dyn Future>>`)
- **DashMap for packet routing**: Listener uses lock-free concurrent hashmap on the hot path
- **Datagram batching**: `send()` queues and `flush()` packs small messages into shared MTU-sized datagrams; the outbound buffer is recycled via `BytesMut::split`, not reallocated per datagram
- **BTreeMap receive buffer**: O(log n) insertion for out-of-order packets (vs O(n) linear scan)
- **Zero-copy segment encoding**: Flush avoids cloning segments, encodes by reference
- **Cached timestamps**: Single syscall per `input()` call instead of 3+
- **Pre-allocated buffers**: `VecDeque::with_capacity` based on window sizes, avoiding grow overhead on send burst
- **Zero-copy packet handling** with `bytes` crate
- Grouped state structs for better cache locality
- Configurable update intervals (3-40ms)
- Batch ACK processing: queued input packets are absorbed before one flush, so ACKs share datagrams
- Optional batched UDP I/O (`batch-io`): GSO / `recvmmsg` + GRO through `Transport::send_many` / `recv_batch`

## Use Cases

- **Gaming**: Ultra-low latency for real-time multiplayer
- **VoIP/Video**: Real-time communication
- **Live Streaming**: Low-latency data delivery
- **File Transfer**: Reliable bulk data transfer
- **IoT**: Efficient communication for constrained devices

## Compatibility

- **Protocol**: Compatible with [original C KCP](https://github.com/skywind3000/kcp)
- **Rust**: Edition 2021, stable toolchain
- **Tokio**: 1.0+

## License

MIT License - see [LICENSE](LICENSE) file.

## Contributing

Contributions are welcome! Please feel free to submit a Pull Request.

## Resources

- [Original KCP Protocol](https://github.com/skywind3000/kcp)
- [KCP Protocol Documentation](https://github.com/skywind3000/kcp/blob/master/README.en.md)
- [Tokio Documentation](https://tokio.rs/)

## Benchmarks

Criterion benchmarks measure engine-level throughput and latency:

```bash
cargo bench
```

| Benchmark | Description |
|-----------|-------------|
| `engine_throughput` | 10/100/500 x 1KB messages |
| `engine_small_messages` | 1000 x 64B messages |
| `engine_large_message` | Single 16KB/64KB message fragmentation + reassembly |

The criterion benches exercise the bare engine only. `bulk_bench` measures end
to end through the async layer and real UDP sockets, which is where the time
actually goes (system calls, not protocol logic):

```bash
cargo run --release --example bulk_bench
cargo run --release --example bulk_bench --features batch-io
```

Median of 15 runs, loopback, fast mode with 1024-segment windows:

| Platform | Configuration | Bulk (AsyncWrite) | 64B send/recv |
|----------|---------------|-------------------|---------------|
| Linux aarch64 (Docker) | default | ~190 MB/s | ~1.25M msg/s |
| Linux aarch64 (Docker) | `batch-io` | ~1330 MB/s | ~1.30M msg/s |
| macOS (Apple Silicon) | default | ~265 MB/s | ~1.00M msg/s |
| macOS (Apple Silicon) | `batch-io` | ~365 MB/s | ~1.17M msg/s |

## Version History

- **v0.7.2**: survives ICMP receive errors (Windows), no overflow panics at sequence/clock wrap, keep-alive detects a vanished peer while writing, input batching, and opt-in `batch-io` (GSO / `recvmmsg` + GRO, ~7x bulk throughput on Linux)
- **v0.7.1**: `KcpListener` routes sessions by `(addr, conv)`, so reconnecting from the same source port works immediately (#7)
- **v0.7.0**: Close-semantics and liveness fixes (graceful shutdown drain, dead-peer detection, fragment-deadlock fail-fast, IPv6 clients, config validation on main APIs); send-path performance (datagram batching, poll_write fast path, O(n) stream-mode merge); removed decorative buffer_pool/metrics modules
- **v0.4.0**: Extract kcp-core as standalone protocol crate, restructure source layout (src/ → kcp/, flatten async_kcp/)
- **v0.3.7**: Fix ACK window/UNA fields, generic Transport trait with RPITIT, resilience tests, criterion benchmarks
- **v0.3.4**: Engine refactoring, lock-free buffer pools, documentation
- **v0.3.3**: Performance optimizations, sub-millisecond latency
- **v0.3.1**: Full async support, comprehensive configuration
- **v0.2.x**: Performance improvements and bug fixes
- **v0.1.x**: Initial implementation
