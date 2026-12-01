//! KCP protocol engine core — pure synchronous, no runtime dependencies

use crate::config::KcpCoreConfig;
use crate::error::{KcpCoreError, KcpCoreResult};
use crate::protocol::*;

use bytes::{Bytes, BytesMut};
use std::collections::{BTreeMap, VecDeque};

// Tracing: real macros when the feature is on, no-ops when off.
#[cfg(feature = "tracing")]
use tracing::{info, trace, warn};

#[cfg(not(feature = "tracing"))]
mod no_trace {
    macro_rules! info  { ($($t:tt)*) => {} }
    macro_rules! trace { ($($t:tt)*) => {} }
    macro_rules! warn  { ($($t:tt)*) => {} }
    pub(crate) use {info, trace, warn};
}
#[cfg(not(feature = "tracing"))]
use no_trace::{info, trace, warn};

/// RTT calculation state
#[derive(Debug, Default)]
struct RttState {
    avg: u32,     // Smoothed RTT
    var: u32,     // RTT variance
    rto: u32,     // Retransmission timeout
    min_rto: u32, // Minimum RTO
}

/// Window control state
#[derive(Debug)]
struct WindowState {
    snd: u32,      // Send window size
    rcv: u32,      // Receive window size
    rmt: u32,      // Remote window size
    cwnd: u32,     // Congestion window
    ssthresh: u32, // Slow start threshold
    incr: u32,     // Increment for congestion avoidance
}

/// Probe state for window probing
#[derive(Debug, Default)]
struct ProbeState {
    flags: u32,
    wait: u32,
    ts: Timestamp,
}

/// Synchronous KCP engine implementing the core protocol logic.
///
/// All methods are synchronous. Output packets are buffered in `output_queue`
/// and must be drained by the caller via [`drain_output`](Self::drain_output).
pub struct KcpEngine {
    // Core
    conv: ConvId,
    config: KcpCoreConfig,

    // Sequence numbers
    snd_una: SeqNum,
    snd_nxt: SeqNum,
    rcv_nxt: SeqNum,

    // Timing and window
    rtt: RttState,
    wnd: WindowState,
    probe: ProbeState,

    // Buffers
    snd_queue: VecDeque<KcpSegment>,
    rcv_queue: VecDeque<KcpSegment>,
    snd_buf: VecDeque<KcpSegment>,
    rcv_buf: BTreeMap<SeqNum, KcpSegment>,
    ack_list: Vec<(SeqNum, Timestamp)>,

    // Output queue (replaces OutputFn)
    output_queue: Vec<Bytes>,
    // Segments pending emission — packed up to `mtu` per UDP datagram,
    // matching the canonical skywind3000 KCP behaviour.
    out_buf: BytesMut,

    // State
    stats: KcpStats,
    last_update: Timestamp,
    last_activity: Timestamp,
    /// Last time a segment for this conversation arrived. Unlike
    /// `last_activity`, local sends don't touch it, so it measures how long
    /// the peer has been silent.
    last_recv: Timestamp,
    dead_link: u32,
}

impl KcpEngine {
    /// Create a new KCP engine
    pub fn new(conv: ConvId, config: impl Into<KcpCoreConfig>) -> Self {
        let mut config = config.into();
        // mss() computes `mtu - IKCP_OVERHEAD`; an mtu at or below the header
        // size would underflow (panic in debug, wrap to a ~4G mss in release).
        // Clamp here so every later use of mtu/mss is safe.
        config.mtu = config.mtu.max(constants::IKCP_OVERHEAD + 1);
        let min_rto = if config.nodelay.nodelay {
            constants::IKCP_RTO_NDL
        } else {
            constants::IKCP_RTO_MIN
        };

        Self {
            conv,
            snd_una: 0,
            snd_nxt: 0,
            rcv_nxt: 0,

            rtt: RttState {
                avg: 0,
                var: 0,
                rto: constants::IKCP_RTO_DEF,
                min_rto,
            },

            wnd: WindowState {
                snd: config.snd_wnd,
                rcv: config.rcv_wnd,
                rmt: constants::IKCP_WND_RCV,
                // Start at the full send window rather than canonical KCP's
                // slow-start `cwnd = 0`. KCP deliberately trades bandwidth for
                // latency, so an initial burst up to `snd_wnd` matches this
                // library's low-latency goal; the real fix is that `update_cwnd`
                // now only *grows* cwnd when an ACK advances snd_una, and a loss
                // still drops it into proper congestion avoidance.
                cwnd: config.snd_wnd,
                ssthresh: constants::IKCP_THRESH_INIT,
                incr: 0,
            },

            probe: ProbeState::default(),

            snd_queue: VecDeque::with_capacity(config.snd_wnd as usize),
            rcv_queue: VecDeque::with_capacity(config.rcv_wnd as usize),
            snd_buf: VecDeque::with_capacity(config.snd_wnd as usize),
            rcv_buf: BTreeMap::new(),
            ack_list: Vec::with_capacity(config.rcv_wnd as usize),

            output_queue: Vec::with_capacity(config.snd_wnd as usize),
            out_buf: BytesMut::with_capacity(config.mtu as usize),

            stats: KcpStats::default(),
            last_update: current_timestamp(),
            last_activity: current_timestamp(),
            last_recv: current_timestamp(),
            dead_link: config.max_retries,

            config,
        }
    }

    /// Start the engine
    pub fn start(&mut self) -> KcpCoreResult<()> {
        info!(conv = %self.conv, "KCP engine started");
        Ok(())
    }

    /// Current conversation ID.
    pub fn conv(&self) -> ConvId {
        self.conv
    }

    /// Override the conversation ID. Used by the server-side handshake where
    /// the listener allocates a new non-zero `conv` after a client connects
    /// with `conv=0` (the tokio_kcp handshake convention). All subsequent
    /// outgoing segments will carry the new `conv`.
    pub fn set_conv(&mut self, conv: ConvId) {
        self.conv = conv;
    }

    /// Drain buffered output packets. The caller is responsible for sending
    /// each `Bytes` over the transport.
    pub fn drain_output(&mut self) -> Vec<Bytes> {
        std::mem::take(&mut self.output_queue)
    }

    /// Queue data for sending through KCP.
    ///
    /// Like canonical KCP's `ikcp_send`, this only queues — the caller drives
    /// emission via [`flush`](Self::flush) (or [`update`](Self::update)).
    /// Queuing several messages before one flush lets them share MTU-packed
    /// datagrams instead of paying one datagram per message.
    pub fn send(&mut self, data: Bytes) -> KcpCoreResult<()> {
        self.last_activity = current_timestamp();
        if data.is_empty() {
            return Ok(());
        }

        let mss = self.mss() as usize;
        let mut data = data;

        // Stream mode: try to merge into the last queued segment
        if self.config.stream_mode {
            if let Some(last) = self.snd_queue.back_mut() {
                let old_len = last.data.len();
                if old_len < mss {
                    let capacity = mss - old_len;
                    let extend = std::cmp::min(data.len(), capacity);
                    // Append in place when we hold the only reference; the
                    // first append migrates the data once into an mss-capacity
                    // buffer, so N small appends cost O(n) total instead of
                    // re-copying the accumulated segment every time (O(n²)).
                    let mut buf = match std::mem::take(&mut last.data).try_into_mut() {
                        Ok(buf) => buf,
                        Err(shared) => {
                            let mut buf = BytesMut::with_capacity(mss);
                            buf.extend_from_slice(&shared);
                            buf
                        }
                    };
                    buf.extend_from_slice(&data[..extend]);
                    last.data = buf.freeze();
                    last.header.len = last.data.len() as u32;
                    data = data.slice(extend..);
                    if data.is_empty() {
                        self.stats.bytes_sent += extend as u64;
                        return Ok(());
                    }
                }
            }
        }

        let count = if data.len() <= mss {
            1
        } else {
            data.len().div_ceil(mss)
        };

        // A message whose fragment count exceeds the receiver's window can
        // never be reassembled (the receive queue fills before the fragment
        // chain completes) and deadlocks the connection. The peer's window is
        // not knowable here, so assume symmetric configuration and bound by
        // our own `rcv_wnd` — failing fast beats a silent protocol deadlock.
        let max_frags = self.config.rcv_wnd.min(constants::IKCP_WND_RCV) as usize;
        if count > max_frags {
            return Err(KcpCoreError::buffer(format!(
                "Message needs {count} fragments, exceeding the {max_frags} the receive window can reassemble"
            )));
        }

        // Fragment the data
        let mut offset = 0;
        for i in 0..count {
            let size = std::cmp::min(mss, data.len() - offset);
            let fragment = data.slice(offset..offset + size);

            let mut segment = KcpSegment::push(self.conv, 0, fragment);

            // Set fragment number (remaining fragments) — only in message mode
            if !self.config.stream_mode {
                segment.header.frg = (count - i - 1) as u8;
            }

            self.snd_queue.push_back(segment);
            offset += size;
        }

        self.stats.bytes_sent += data.len() as u64;

        trace!(
            conv = %self.conv,
            bytes = data.len(),
            fragments = count,
            "Data queued for sending"
        );

        Ok(())
    }

    /// Receive data from KCP
    pub fn recv(&mut self) -> KcpCoreResult<Option<Bytes>> {
        if self.rcv_queue.is_empty() {
            return Ok(None);
        }

        // Check if we have a complete message
        let peek_size = self.peek_size();
        if peek_size <= 0 {
            return Ok(None);
        }

        // Assemble the message from fragments
        let mut data = BytesMut::with_capacity(peek_size as usize);
        let mut recovered = false;

        // Check if we were window-limited before
        if self.rcv_queue.len() >= self.wnd.rcv as usize {
            recovered = true;
        }

        while let Some(segment) = self.rcv_queue.front() {
            if data.len() + segment.data.len() > peek_size as usize {
                break;
            }

            let segment = self.rcv_queue.pop_front().unwrap();
            data.extend_from_slice(&segment.data);

            if segment.header.frg == 0 {
                break; // Last fragment
            }
        }

        if data.is_empty() {
            return Ok(None);
        }

        self.stats.bytes_received += data.len() as u64;

        // Move segments from receive buffer to receive queue
        self.move_to_recv_queue();

        // Trigger window update if we recovered space
        if recovered && self.rcv_queue.len() < self.wnd.rcv as usize {
            self.probe.flags |= constants::IKCP_ASK_TELL;
        }

        trace!(
            conv = %self.conv,
            bytes = data.len(),
            "Data received"
        );

        // Freeze the data and return it
        let result = data.freeze();
        Ok(Some(result))
    }

    /// Process incoming packet
    pub fn input(&mut self, data: Bytes) -> KcpCoreResult<()> {
        let current = current_timestamp();
        self.last_activity = current;
        if data.len() < KcpHeader::SIZE {
            return Err(KcpCoreError::protocol("Packet too small"));
        }

        let original_size = data.len();
        // Snapshot snd_una before processing so we can tell whether any ACK in
        // this packet advanced it — the condition canonical KCP uses to gate
        // congestion-window growth.
        let prev_una = self.snd_una;
        let mut buf = data;
        let mut flag = false;
        let mut max_ack = 0;
        let mut latest_ts: Timestamp = 0;

        // Process all segments in the packet
        while buf.len() >= KcpHeader::SIZE {
            // Peek at header to determine segment size, then slice exact range
            // (Bytes::slice is O(1) ref-count vs clone's O(n) copy)
            let mut header_buf = buf.clone();
            let header = match KcpHeader::decode(&mut header_buf) {
                Some(h) => h,
                None => break,
            };
            let seg_len = KcpHeader::SIZE + header.len as usize;
            if buf.len() < seg_len {
                break;
            }
            let segment = match KcpSegment::decode(buf.slice(..seg_len)) {
                Some(seg) => seg,
                None => break,
            };
            buf = buf.slice(seg_len..);

            // Verify conversation ID — skip this segment but keep processing the rest
            if segment.header.conv != self.conv {
                warn!(
                    conv = %self.conv,
                    packet_conv = %segment.header.conv,
                    "Conversation ID mismatch, skipping segment"
                );
                continue;
            }

            // Only a segment for our conversation proves the peer is alive.
            self.last_recv = current;

            // Update remote window
            self.wnd.rmt = segment.header.wnd as u32;

            // Process UNA (unacknowledged sequence number)
            self.parse_una(segment.header.una);

            match segment.header.cmd {
                constants::IKCP_CMD_ACK => {
                    // Process ACK. Use wrapping time_diff (not a raw `>=`) so the
                    // RTT sample survives the u32 millisecond clock wrapping.
                    if time_diff(current, segment.header.ts) >= 0 {
                        self.update_ack(time_diff(current, segment.header.ts));
                    }

                    self.parse_ack(segment.header.sn);

                    // Track the sn of the newest ACK *by timestamp* so fast-
                    // resend counters only react to freshly acknowledged
                    // segments, not reordered duplicates.
                    if !flag {
                        flag = true;
                        max_ack = segment.header.sn;
                        latest_ts = segment.header.ts;
                    } else if seq_after(segment.header.sn, max_ack)
                        && time_diff(segment.header.ts, latest_ts) > 0
                    {
                        max_ack = segment.header.sn;
                        latest_ts = segment.header.ts;
                    }
                }

                constants::IKCP_CMD_PUSH => {
                    // Process data segment
                    if seq_before(segment.header.sn, self.rcv_nxt.wrapping_add(self.wnd.rcv)) {
                        // Add ACK
                        self.ack_push(segment.header.sn, segment.header.ts);

                        if !seq_before(segment.header.sn, self.rcv_nxt) {
                            self.parse_data(segment);
                        }
                    }
                }

                constants::IKCP_CMD_WASK => {
                    // Window probe request
                    self.probe.flags |= constants::IKCP_ASK_TELL;
                }

                constants::IKCP_CMD_WINS => {
                    // Window probe response - no action needed
                }

                _ => {
                    warn!(
                        conv = %self.conv,
                        cmd = segment.header.cmd,
                        "Unknown command"
                    );
                }
            }
        }

        // Single shrink_buf after all segments processed
        self.shrink_buf();

        // Process fast ACK
        if flag {
            self.parse_fastack(max_ack, latest_ts);
        }

        // Update congestion window — only grows if this packet's ACKs advanced snd_una.
        self.update_cwnd(prev_una);

        self.stats.packets_received += 1;

        trace!(
            conv = %self.conv,
            size = original_size,
            "Packet processed"
        );

        Ok(())
    }

    /// Flush pending data and ACKs
    pub fn flush(&mut self) -> KcpCoreResult<()> {
        let current = current_timestamp();

        // Flush ACKs
        self.flush_acks()?;

        // Handle window probing
        self.handle_window_probe(current)?;

        // Move data from send queue to send buffer
        self.move_to_send_buf(current);

        // Flush data segments
        self.flush_data_segments(current)?;

        // Push any remaining packed segments out as a final UDP datagram.
        self.flush_out_buf();

        // Update congestion control
        self.update_congestion_control();

        Ok(())
    }

    /// Milliseconds until the engine next needs a [`flush`](Self::flush).
    ///
    /// Lets the async driver sleep until the next real deadline instead of
    /// polling every fixed interval — for many idle connections that is the
    /// difference between N wakeups per interval and almost none. Returns:
    /// - `0` if there is an ACK or window probe to send right now;
    /// - otherwise the soonest retransmit deadline in `snd_buf`, and the window
    ///   probe deadline when the remote window is closed;
    /// - a large idle value when nothing is scheduled (the caller still caps the
    ///   wait by its own keep-alive period).
    pub fn check(&self) -> u32 {
        let current = current_timestamp();

        if !self.ack_list.is_empty() || self.probe.flags != 0 {
            return 0;
        }

        let mut next = u32::MAX;
        for seg in &self.snd_buf {
            let d = time_diff(seg.resendts, current).max(0) as u32;
            next = next.min(d);
        }
        if self.wnd.rmt == 0 && self.probe.ts != 0 {
            let d = time_diff(self.probe.ts, current).max(0) as u32;
            next = next.min(d);
        }

        if next == u32::MAX {
            30_000 // fully idle; caller caps by keep-alive
        } else {
            next
        }
    }

    /// Update KCP state (called periodically)
    pub fn update(&mut self) -> KcpCoreResult<()> {
        let current = current_timestamp();

        // Wrapping difference: survives the u32 millisecond clock wrapping.
        // A negative diff (last_update ahead of now) resets the baseline.
        let diff = time_diff(current, self.last_update);
        if diff < 0 {
            self.last_update = current;
        } else if diff as u32 >= self.config.nodelay.interval {
            self.last_update = current;
            self.flush()?;
        }

        Ok(())
    }

    /// Get current statistics
    pub fn stats(&self) -> &KcpStats {
        &self.stats
    }

    /// Check if connection is alive.
    ///
    /// A connection is considered dead when any in-flight segment has been
    /// retransmitted `dead_link` times without acknowledgement — the same
    /// per-segment criterion that makes `flush` raise `ConnectionLost`. (The
    /// previous implementation used a cumulative retransmission counter that
    /// never reset, so any long-lived connection eventually reported dead.)
    pub fn is_dead(&self) -> bool {
        self.snd_buf.iter().any(|seg| seg.xmit >= self.dead_link)
    }

    /// Number of application messages queued for sending but not yet moved into
    /// the in-flight send buffer. Used by the async layer to apply write
    /// backpressure — `snd_queue` is otherwise unbounded and a fast writer over
    /// a slow link would grow it without limit (OOM).
    pub fn send_queue_len(&self) -> usize {
        self.snd_queue.len()
    }

    /// True while any outbound data is still queued (`snd_queue`) or sent but
    /// unacknowledged (`snd_buf`). The async layer uses this on graceful close
    /// to keep flushing/retransmitting until the peer has acknowledged
    /// everything, so the tail of a stream isn't dropped when the window is full.
    pub fn has_unsent_data(&self) -> bool {
        !self.snd_queue.is_empty() || !self.snd_buf.is_empty()
    }

    /// Milliseconds since last send or receive activity
    pub fn idle_ms(&self) -> u32 {
        current_timestamp().wrapping_sub(self.last_activity)
    }

    /// Milliseconds since a segment for this conversation last arrived.
    ///
    /// Use this, not [`idle_ms`](Self::idle_ms), for dead-peer detection:
    /// local writes reset `idle_ms`, so a peer that vanished while the
    /// application keeps writing would never look idle.
    pub fn recv_idle_ms(&self) -> u32 {
        current_timestamp().wrapping_sub(self.last_recv)
    }

    /// Trigger a window probe to keep the connection alive
    pub fn keep_alive_probe(&mut self) -> KcpCoreResult<()> {
        self.probe.flags |= constants::IKCP_ASK_SEND;
        self.flush()
    }

    // Private helper methods

    fn peek_size(&self) -> i32 {
        if self.rcv_queue.is_empty() {
            return -1;
        }

        let seg = &self.rcv_queue[0];
        if seg.header.frg == 0 {
            return seg.data.len() as i32;
        }

        // `frg` is attacker-controlled wire data; add in usize so `frg == 255`
        // can't overflow the u8 (which panicked in debug, wrapped to 0 in release).
        if self.rcv_queue.len() < seg.header.frg as usize + 1 {
            return -1;
        }

        let mut length = 0;
        for segment in &self.rcv_queue {
            length += segment.data.len();
            if segment.header.frg == 0 {
                break;
            }
        }

        length as i32
    }

    fn parse_una(&mut self, una: SeqNum) {
        while let Some(segment) = self.snd_buf.front() {
            if seq_before(segment.header.sn, una) {
                self.snd_buf.pop_front();
            } else {
                break;
            }
        }
    }

    fn parse_ack(&mut self, sn: SeqNum) {
        if seq_before(sn, self.snd_una) || !seq_before(sn, self.snd_nxt) {
            return;
        }

        // snd_buf is ordered by sn, so binary search replaces the linear scan
        // (noticeable under large windows). time_diff is a wrapping-safe
        // ordering within one window's span.
        if let Ok(pos) = self
            .snd_buf
            .binary_search_by(|s| time_diff(s.header.sn, sn).cmp(&0))
        {
            self.snd_buf.remove(pos);
        }
    }

    fn parse_fastack(&mut self, sn: SeqNum, ts: Timestamp) {
        if seq_before(sn, self.snd_una) || !seq_before(sn, self.snd_nxt) {
            return;
        }

        for segment in &mut self.snd_buf {
            if !seq_before(segment.header.sn, sn) {
                break;
            }
            // Only count fastack for segments whose own ts is older than the
            // acking segment's ts — avoids inflating fastack from reordered
            // ACKs for already-resent segments.
            if time_diff(ts, segment.header.ts) >= 0 {
                segment.fastack += 1;
            }
        }
    }

    fn parse_data(&mut self, newseg: KcpSegment) {
        let sn = newseg.header.sn;

        if !seq_before(sn, self.rcv_nxt.wrapping_add(self.wnd.rcv)) || seq_before(sn, self.rcv_nxt) {
            return;
        }

        // O(log n) insert with automatic dedup
        self.rcv_buf.entry(sn).or_insert(newseg);

        // Move consecutive segments to receive queue
        self.move_to_recv_queue();
    }

    fn move_to_recv_queue(&mut self) {
        while let Some(segment) = self.rcv_buf.remove(&self.rcv_nxt) {
            if self.rcv_queue.len() >= self.wnd.rcv as usize {
                self.rcv_buf.insert(self.rcv_nxt, segment);
                break;
            }
            self.rcv_queue.push_back(segment);
            self.rcv_nxt = self.rcv_nxt.wrapping_add(1);
        }
    }

    fn ack_push(&mut self, sn: SeqNum, ts: Timestamp) {
        self.ack_list.push((sn, ts));
    }

    fn update_ack(&mut self, rtt: i32) {
        // Clamp the sample: a peer can echo a bogus `ts`, yielding a huge rtt
        // that would overflow the `7 * avg + rtt` smoothing below. Bound it to
        // a sane maximum (and never below 0) before it touches the estimators.
        let rtt = rtt.clamp(0, constants::IKCP_RTO_MAX as i32);
        if self.rtt.avg == 0 {
            self.rtt.avg = rtt as u32;
            self.rtt.var = rtt as u32 / 2;
        } else {
            let delta = if rtt > self.rtt.avg as i32 {
                rtt - self.rtt.avg as i32
            } else {
                self.rtt.avg as i32 - rtt
            };

            self.rtt.var = (3 * self.rtt.var + delta as u32) / 4;
            self.rtt.avg = (7 * self.rtt.avg + rtt as u32) / 8;

            if self.rtt.avg < 1 {
                self.rtt.avg = 1;
            }
        }

        // Canonical skywind3000 KCP: rto = srtt + max(interval, 4 * rttvar).
        // The previous `avg + 4 * max(var, interval)` inflated RTO by ~4x when
        // interval > var (common under normal-mode defaults), slowing recovery.
        let rto = self.rtt.avg + self.config.nodelay.interval.max(4 * self.rtt.var);
        self.rtt.rto = rto.clamp(self.rtt.min_rto, constants::IKCP_RTO_MAX);

        self.stats.rtt = self.rtt.avg;
        self.stats.rtt_var = self.rtt.var;
        self.stats.rto = self.rtt.rto;
    }

    fn shrink_buf(&mut self) {
        if let Some(segment) = self.snd_buf.front() {
            self.snd_una = segment.header.sn;
        } else {
            self.snd_una = self.snd_nxt;
        }
    }

    fn flush_acks(&mut self) -> KcpCoreResult<()> {
        if self.ack_list.is_empty() {
            return Ok(());
        }

        let wnd = self.wnd_unused() as u16;
        let una = self.rcv_nxt;

        // Drain ack_list into a temporary to avoid borrow conflict with self
        let acks: Vec<_> = self.ack_list.drain(..).collect();
        for (sn, ts) in acks {
            let mut seg = KcpSegment::ack(self.conv, sn, ts);
            seg.header.wnd = wnd;
            seg.header.una = una;
            self.output_segment(seg)?;
        }

        Ok(())
    }

    fn handle_window_probe(&mut self, current: Timestamp) -> KcpCoreResult<()> {
        if self.wnd.rmt == 0 {
            if self.probe.wait == 0 {
                self.probe.wait = constants::IKCP_PROBE_INIT;
                self.probe.ts = current.wrapping_add(self.probe.wait);
            } else if time_diff(current, self.probe.ts) >= 0 {
                if self.probe.wait < constants::IKCP_PROBE_INIT {
                    self.probe.wait = constants::IKCP_PROBE_INIT;
                }
                self.probe.wait += self.probe.wait / 2;
                if self.probe.wait > constants::IKCP_PROBE_LIMIT {
                    self.probe.wait = constants::IKCP_PROBE_LIMIT;
                }
                self.probe.ts = current.wrapping_add(self.probe.wait);
                self.probe.flags |= constants::IKCP_ASK_SEND;
            }
        } else {
            self.probe.ts = 0;
            self.probe.wait = 0;
        }

        // Send probe packets
        if (self.probe.flags & constants::IKCP_ASK_SEND) != 0 {
            let segment = self.create_probe_segment(constants::IKCP_CMD_WASK);
            self.output_segment(segment)?;
        }

        if (self.probe.flags & constants::IKCP_ASK_TELL) != 0 {
            let segment = self.create_probe_segment(constants::IKCP_CMD_WINS);
            self.output_segment(segment)?;
        }

        self.probe.flags = 0;
        Ok(())
    }

    fn move_to_send_buf(&mut self, current: Timestamp) {
        let cwnd = std::cmp::min(self.wnd.snd, self.wnd.rmt);
        let cwnd = if self.config.nodelay.no_congestion_control {
            cwnd
        } else {
            std::cmp::min(self.wnd.cwnd, cwnd)
        };

        while time_diff(self.snd_nxt, self.snd_una.wrapping_add(cwnd)) < 0 {
            if let Some(mut segment) = self.snd_queue.pop_front() {
                segment.header.conv = self.conv;
                segment.header.cmd = constants::IKCP_CMD_PUSH;
                segment.header.wnd = self.wnd_unused() as u16;
                segment.header.ts = current;
                segment.header.sn = self.snd_nxt;
                segment.header.una = self.rcv_nxt;
                segment.resendts = current;
                segment.rto = self.rtt.rto;
                segment.fastack = 0;
                segment.xmit = 0;

                self.snd_buf.push_back(segment);
                self.snd_nxt = self.snd_nxt.wrapping_add(1);
            } else {
                break;
            }
        }
    }

    fn flush_data_segments(&mut self, current: Timestamp) -> KcpCoreResult<()> {
        let resend = if self.config.nodelay.resend > 0 {
            self.config.nodelay.resend
        } else {
            u32::MAX
        };

        let rtomin = if self.config.nodelay.nodelay {
            0
        } else {
            self.rtt.rto / 8
        };

        let (send_indices, lost, change) =
            self.mark_segments_for_send(current, resend, rtomin);

        for i in send_indices {
            let is_dead = self.snd_buf[i].xmit >= self.dead_link;
            // Clone is O(1) — `Bytes` is a refcounted view over the payload.
            let segment = self.snd_buf[i].clone();
            self.output_segment(segment)?;

            if is_dead {
                return Err(KcpCoreError::connection_lost());
            }
        }

        self.update_congestion_on_loss(lost, change, resend);

        Ok(())
    }

    /// Scan snd_buf and determine which segments need (re)transmission.
    /// Returns (indices to send, lost flag, change flag).
    fn mark_segments_for_send(
        &mut self,
        current: Timestamp,
        resend: u32,
        rtomin: u32,
    ) -> (Vec<usize>, bool, bool) {
        let mut lost = false;
        let mut change = false;
        let mut send_indices: Vec<usize> = Vec::new();
        let wnd_unused = self.wnd_unused() as u16;
        let rcv_nxt = self.rcv_nxt;

        for (i, segment) in self.snd_buf.iter_mut().enumerate() {
            let mut needsend = false;

            if segment.xmit == 0 {
                needsend = true;
                segment.xmit = 1;
                segment.rto = self.rtt.rto;
                segment.resendts = current.wrapping_add(segment.rto).wrapping_add(rtomin);
            } else if time_diff(current, segment.resendts) >= 0 {
                needsend = true;
                segment.xmit += 1;
                self.stats.retransmissions += 1;

                if self.config.nodelay.nodelay {
                    let step = if self.config.nodelay.no_congestion_control {
                        self.rtt.rto
                    } else {
                        segment.rto
                    };
                    segment.rto = segment.rto.saturating_add(step / 2);
                } else {
                    segment.rto = segment
                        .rto
                        .saturating_add(std::cmp::max(segment.rto, self.config.nodelay.interval));
                }

                segment.resendts = current.wrapping_add(segment.rto);
                lost = true;
            } else if segment.fastack >= resend
                && (segment.xmit <= constants::IKCP_FASTACK_LIMIT
                    || constants::IKCP_FASTACK_LIMIT == 0)
            {
                needsend = true;
                segment.xmit += 1;
                segment.fastack = 0;
                segment.resendts = current.wrapping_add(segment.rto);
                self.stats.fast_retransmissions += 1;
                change = true;
            }

            if needsend {
                segment.header.ts = current;
                segment.header.wnd = wnd_unused;
                segment.header.una = rcv_nxt;
                send_indices.push(i);
            }
        }

        (send_indices, lost, change)
    }

    /// Update congestion window after segment transmission.
    fn update_congestion_on_loss(&mut self, lost: bool, change: bool, resend: u32) {
        if change {
            let inflight = self.snd_nxt.wrapping_sub(self.snd_una);
            self.wnd.ssthresh = inflight / 2;
            if self.wnd.ssthresh < constants::IKCP_THRESH_MIN {
                self.wnd.ssthresh = constants::IKCP_THRESH_MIN;
            }
            self.wnd.cwnd = self.wnd.ssthresh + resend;
            self.wnd.incr = self.wnd.cwnd * self.mss();
        }

        if lost {
            self.wnd.ssthresh = std::cmp::max(self.wnd.cwnd / 2, constants::IKCP_THRESH_MIN);
            self.reset_cwnd();
        }

        if self.wnd.cwnd < 1 {
            self.reset_cwnd();
        }
    }

    fn update_cwnd(&mut self, prev_una: SeqNum) {
        if seq_after(self.snd_una, prev_una) && self.wnd.cwnd < self.wnd.rmt {
            let mss = self.mss();
            if self.wnd.cwnd < self.wnd.ssthresh {
                self.wnd.cwnd += 1;
                self.wnd.incr += mss;
            } else {
                if self.wnd.incr < mss {
                    self.wnd.incr = mss;
                }
                self.wnd.incr += (mss * mss) / self.wnd.incr + (mss / 16);
                if (self.wnd.cwnd + 1) * mss <= self.wnd.incr {
                    self.wnd.cwnd = if mss > 0 {
                        self.wnd.incr.div_ceil(mss)
                    } else {
                        1
                    };
                }
            }
            if self.wnd.cwnd > self.wnd.rmt {
                self.wnd.cwnd = self.wnd.rmt;
                self.wnd.incr = self.wnd.rmt * mss;
            }
        }
    }

    fn update_congestion_control(&mut self) {
        self.stats.snd_wnd = self.wnd.snd;
        self.stats.rcv_wnd = self.wnd.rcv;
        self.stats.cwnd = self.wnd.cwnd;
        self.stats.snd_buf_size = self.snd_buf.len() as u32;
        self.stats.rcv_buf_size = self.rcv_buf.len() as u32;
    }

    /// Append a segment to the pending output buffer, flushing the buffer to
    /// the output queue first if the new segment would overflow one MTU.
    /// Multiple segments share a single UDP datagram up to `mtu` bytes.
    fn output_segment(&mut self, segment: KcpSegment) -> KcpCoreResult<()> {
        let need = segment.size();
        if self.out_buf.len() + need > self.config.mtu as usize && !self.out_buf.is_empty() {
            self.output_queue.push(self.out_buf.split().freeze());
            // reserve() reclaims the previous allocation once the sent Bytes
            // are dropped, instead of allocating a fresh buffer per datagram.
            self.out_buf.reserve(self.config.mtu as usize);
        }
        segment.encode(&mut self.out_buf);
        self.stats.packets_sent += 1;
        Ok(())
    }

    /// Flush any bytes sitting in `out_buf` to the output queue. Must be
    /// called at the end of every `flush()` pass so buffered segments actually
    /// leave the engine.
    fn flush_out_buf(&mut self) {
        if !self.out_buf.is_empty() {
            self.output_queue.push(self.out_buf.split().freeze());
            self.out_buf.reserve(self.config.mtu as usize);
        }
    }

    fn wnd_unused(&self) -> u32 {
        if self.rcv_queue.len() < self.wnd.rcv as usize {
            self.wnd.rcv - self.rcv_queue.len() as u32
        } else {
            0
        }
    }

    /// Maximum segment size (MTU - overhead)
    #[inline]
    fn mss(&self) -> u32 {
        self.config.mtu - constants::IKCP_OVERHEAD
    }

    /// Reset congestion window to initial state
    #[inline]
    fn reset_cwnd(&mut self) {
        self.wnd.cwnd = 1;
        self.wnd.incr = self.mss();
    }

    /// Create a probe segment with common fields set
    fn create_probe_segment(&self, cmd: u8) -> KcpSegment {
        let mut segment = KcpSegment::new(self.conv, cmd, Bytes::new());
        segment.header.wnd = self.wnd_unused() as u16;
        segment.header.una = self.rcv_nxt;
        segment
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl KcpEngine {
        /// Start both directions at `sn` so tests can cross the u32 wrap.
        fn set_initial_sn(&mut self, sn: SeqNum) {
            self.snd_una = sn;
            self.snd_nxt = sn;
            self.rcv_nxt = sn;
        }
    }

    fn pump(a: &mut KcpEngine, b: &mut KcpEngine) {
        for _ in 0..8 {
            a.flush().unwrap();
            for p in a.drain_output() {
                b.input(p).unwrap();
            }
            b.flush().unwrap();
            for p in b.drain_output() {
                a.input(p).unwrap();
            }
        }
    }

    /// Sequence numbers crossing u32::MAX must not overflow (a debug-build
    /// panic) and data must still arrive intact and in order.
    #[test]
    fn sequence_numbers_wrap_around_u32_max() {
        let start = u32::MAX - 5;
        let mut a = KcpEngine::new(1, KcpCoreConfig::default());
        let mut b = KcpEngine::new(1, KcpCoreConfig::default());
        a.set_initial_sn(start);
        b.set_initial_sn(start);

        // Small messages plus one multi-fragment message straddling the wrap.
        let mut sent = Vec::new();
        for i in 0..4u8 {
            sent.push(Bytes::from(vec![i; 100]));
        }
        sent.push(Bytes::from((0..5000u32).map(|i| i as u8).collect::<Vec<_>>()));
        for i in 4..40u8 {
            sent.push(Bytes::from(vec![i; 100]));
        }
        for m in &sent {
            a.send(m.clone()).unwrap();
        }

        let mut got = Vec::new();
        for _ in 0..20 {
            pump(&mut a, &mut b);
            while let Some(m) = b.recv().unwrap() {
                got.push(m);
            }
            if got.len() == sent.len() {
                break;
            }
        }

        assert_eq!(got, sent);
        assert!(a.snd_nxt < start, "snd_nxt should have wrapped");
        assert!(!a.has_unsent_data(), "everything should be acknowledged");
    }
}
