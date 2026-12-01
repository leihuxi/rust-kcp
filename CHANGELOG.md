# Changelog

All notable changes to this project are documented here.

## [kcp-tokio 0.7.2] / [kcp-core 0.3.1] — 2026-12-01

### Fixed

- **Receive loops survive ICMP errors**: on Windows, an ICMP "port
  unreachable" reply makes the next `recv_from` fail with `ConnectionReset`.
  The listener used to stop receiving for *every* session on that error, and
  the client recv task stopped too. Both now skip `ConnectionReset`,
  `ConnectionRefused`, `Interrupted` and `WouldBlock` and keep receiving.
- **No overflow panics at sequence / clock wrap** (kcp-core): sequence-number
  and timestamp arithmetic now uses wrapping operations, so debug builds no
  longer panic when `sn` crosses `u32::MAX` or the u32 millisecond clock wraps
  (~49.7 days of uptime). Per-segment RTO backoff saturates instead of
  overflowing with a large `max_retries`. `update()` and `idle_ms()` handle the
  clock wrap too.
- **Dead-peer detection while writing**: keep-alive used `idle_ms()`, which
  local writes reset, so a peer that vanished while the application kept
  writing was never detected by keep-alive. The actor now uses the new
  `KcpEngine::recv_idle_ms()`, which only counts segments received for this
  conversation.

### Performance

- **Input batching**: the actor absorbs up to 64 already-queued packets per
  wakeup before flushing once, so ACKs share MTU-packed datagrams instead of
  costing one `sendto` per received packet. Loopback bulk throughput on macOS
  went from ~180 to ~265 MB/s and the 64-byte message rate from ~790k to
  ~1000k msg/s; echo latency is unchanged.
- **`batch-io` feature** (opt-in): `UdpTransport` sends and receives bursts
  through [quinn-udp](https://docs.rs/quinn-udp): UDP GSO on send and
  `recvmmsg` + GRO on receive on Linux.
  Measured with `bulk_bench` (Linux aarch64 in Docker on Apple Silicon,
  loopback, median of 15 runs): bulk throughput ~190 -> ~1330 MB/s; the
  64-byte message rate is unchanged (~1.25M msg/s). On macOS, which has no
  GSO, bulk still rose from ~265 to ~365 MB/s via the receive path. Off by
  default; requires Rust 1.88+ when enabled.

### Added

- `Transport::send_many` and `Transport::recv_batch`, with default
  implementations on top of `send_to` / `recv_from`, so custom transports keep
  working unchanged and can override them to batch system calls.
- `examples/bulk_bench.rs`: end-to-end loopback benchmark through the async
  layer (`cargo run --release --example bulk_bench`).

### Added (kcp-core)

- `KcpEngine::recv_idle_ms()`: milliseconds since the peer last sent a segment
  for this conversation.

## [kcp-tokio 0.7.1] — 2026-11-27

### Fixed

- **Reconnecting from the same source port** (#7): `KcpListener` now routes
  sessions by `(peer_addr, conv)` instead of peer address alone. A new session
  from an address that already has a (possibly stale) session is accepted
  immediately instead of being dropped until the old server actor timed out
  (3× `keep_alive`) and `cleanup_interval` elapsed. A packet that hits a dead
  session unregisters it on the spot. conv=0 (tokio_kcp) handshakes keep an
  `(addr, 0)` alias until the peer switches to the server-assigned conv.
- `KcpListener::remove_active_connection` now removes every session of the
  address from the routing map as well as the connection state.
- A failed `accept()` clears its pending entry so the peer can retry.

## [kcp-tokio 0.7.0] / [kcp-core 0.3.0] — 2026-06-10

A correctness pass over close semantics, liveness, and configuration safety,
plus a performance pass over the send path. No wire-format changes.

### Changed (kcp-core semantics)

- **`KcpEngine::send()` no longer flushes internally** — it only queues, like
  canonical KCP's `ikcp_send`; the caller drives emission via `flush()` /
  `update()`. The async actor still flushes in the same event-loop turn, so
  stream latency is unchanged, but messages queued together now share
  MTU-packed datagrams instead of paying one datagram each.

### Performance

Criterion (engine benches, same machine, before → after):
`64B × 1000` messages +26% throughput, `1KB × 500` +20%, large single
messages unchanged.

- **Datagram batching**: the actor absorbs all writes already queued in the
  channel before flushing once; consecutive small messages share datagrams.
- **`poll_write` fast path**: hands each MSS chunk off with `try_send` —
  the per-chunk boxed future is now only allocated under real backpressure.
- **Stream-mode merge is O(n) total**: appends in place via
  `Bytes::try_into_mut` into an mss-capacity buffer instead of re-copying
  the accumulated segment on every small write (was O(n²)).
- **Outbound buffer recycling**: datagrams are carved off `out_buf` with
  `split()`/`reserve()` instead of allocating a fresh `BytesMut` each time.
- **`parse_ack` binary search**: snd_buf is sn-ordered; the linear scan is
  replaced with a wrapping-safe binary search.

### Removed

- **`buffer_pool` module**: it was decorative — the receive path never used
  it and `Bytes::freeze` ownership prevents round-tripping; the one real
  call site now uses a plain `BytesMut`. Drops the `crossbeam-queue`
  dependency.
- **`metrics` module**: the library never updated the global metrics (only
  the perf examples did); per-stream `stats()` remains the supported API.
- `bytes` minimum version is now 1.7 (for `Bytes::try_into_mut`).

### Fixed (reliability & robustness)

- **Tail loss on `shutdown()` + drop**: `poll_shutdown` now waits for the
  actor's graceful drain (peer ACKs all in-flight data, or the linger deadline
  passes) instead of returning immediately, and `Drop` no longer aborts the
  actor mid-drain. `AsyncWriteExt::shutdown().await` followed by drop is now
  loss-free; the client `recv_task` exits on its own once the actor is gone.
- **Server-side connection leak for silently-vanished peers**: keep-alive
  probes are not retransmitted and never counted toward `dead_link`, so an
  idle connection to a dead peer previously lived forever. The actor now
  closes the connection after three silent keep-alive windows.
- **Protocol deadlock from over-fragmented messages**: a message needing more
  fragments than the receive window can hold can never be reassembled.
  `send()` now rejects it up front (bounded by `min(IKCP_WND_RCV, rcv_wnd)`,
  assuming symmetric peer configuration) instead of deadlocking the stream.
- **Config validation on the main APIs**: `KcpStream::connect*` and
  `KcpListener::bind`/`with_transport` now run `KcpConfig::validate()`;
  previously only the `KcpConfig::connect()/listen()` wrappers did.
- **`mtu` ≤ 24 underflow**: `KcpEngine::new` clamps the MTU above the header
  size; `mtu - IKCP_OVERHEAD` no longer panics (debug) or wraps (release).
- **IPv6 clients**: `KcpStream::connect` binds in the target's address family;
  connecting to a v6 server previously failed on every `send_to`.
- **Buffered data lost on close**: `poll_read` drains the local read buffer
  before honoring the closed flag.

## [kcp-tokio 0.6.0] / [kcp-core 0.2.0] — 2026-06-05

A correctness, robustness, and architecture release. No wire-format changes —
interoperable with previous versions and the canonical C KCP / `tokio_kcp`.

### Fixed (reliability & robustness)

- **Receive-side data loss under backpressure**: the actor no longer drops an
  already-ACKed message when the application read channel is full. Capacity is
  reserved before a message leaves the engine, so undeliverable data stays
  queued (and keeps the receive window honest) instead of being lost.
- **`is_dead()` false positives**: replaced a cumulative retransmission counter
  that never reset (so any long-lived connection eventually reported dead) with
  the canonical per-segment dead-link check.
- **Congestion-window growth gating**: `update_cwnd` now grows the window only
  when an ACK actually advances `snd_una` (matching canonical KCP), instead of
  comparing a sequence number against the window size.
- **Remote panic on malformed `frg`**: a peer-controlled fragment count of 255
  no longer overflows in `peek_size` (panicked in debug, wrapped in release).
- **RTT estimator hardening**: RTT samples use wrapping time arithmetic and are
  clamped, so a bogus echoed timestamp can't skip samples or overflow the
  smoothing math.
- **Keep-alive probe storm**: probes are throttled to one per keep-alive window
  instead of firing every update tick.
- **Listener input validation**: datagrams whose command byte isn't a valid KCP
  command no longer open phantom pending connections.
- **Window size validation**: `KcpConfig::validate` rejects windows above the
  u16 wire field (65535) instead of silently truncating advertised windows.
- **Error predicate**: `ConnectionError::Lost` is no longer reported as both
  recoverable and fatal.

### Added

- **Send-side flow control**: writes flow through a bounded channel with an
  engine high-water mark; `poll_write` / `KcpStream::send` apply real
  backpressure instead of growing the send queue without bound (OOM on a fast
  writer over a slow link). Outbound stream writes are chunked to one MSS, and
  `send()` fails fast on an oversized single message.
- **Graceful close drain**: on close the actor keeps flushing and
  retransmitting until the peer has acknowledged all in-flight data (or a linger
  deadline passes), so the tail of a stream is no longer dropped.
- **Event-driven scheduling**: `KcpEngine::check()` reports the next deadline and
  the driver sleeps until then instead of waking every fixed interval — idle
  connections cost almost nothing, and retransmits fire at RTO precision.
- **`KcpConfig::simulate_packet_loss`** is now wired into the send path (was a
  silent no-op), so the `testing()` preset actually exercises retransmission.
- New `KcpEngine` methods: `check`, `send_queue_len`, `has_unsent_data`.

### Changed

- **Monotonic clock**: KCP timestamps are now derived from a monotonic source
  rather than the wall clock, so NTP steps / clock changes no longer corrupt
  RTT/RTO mid-connection.
