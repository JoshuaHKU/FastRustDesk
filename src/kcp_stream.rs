use hbb_common::{
    anyhow,
    bytes::{Bytes, BytesMut},
    bytes_codec::BytesCodec,
    config, log,
    tcp::{DynTcpStream, FramedStream},
    tokio::{self, net::UdpSocket, sync::mpsc, sync::oneshot},
    tokio_util, ResultType, Stream,
};
use kcp_sys::{
    endpoint::KcpEndpoint,
    packet_def::{KcpPacket, KcpPacketHeader},
    stream,
};
use std::{net::SocketAddr, sync::Arc};

pub struct KcpStream {
    _endpoint: KcpEndpoint,
    stop_sender: Option<oneshot::Sender<()>>,
    /// LOCAL FORK (1.9 P1-d): path probe requests to the FEC pump; only the
    /// fast (candidate / relay) sessions have one.
    probe_tx: Option<mpsc::Sender<ProbeReq>>,
}

impl KcpStream {
    fn create_framed(stream: stream::KcpStream, local_addr: Option<SocketAddr>) -> Stream {
        Stream::Tcp(FramedStream(
            tokio_util::codec::Framed::new(DynTcpStream(Box::new(stream)), BytesCodec::new()),
            local_addr.unwrap_or(config::Config::get_any_listen_addr(true)),
            None,
            0,
        ))
    }

    pub async fn accept(
        udp_socket: Arc<UdpSocket>,
        timeout: std::time::Duration,
        init_packet: Option<BytesMut>,
    ) -> ResultType<(Self, Stream)> {
        let mut endpoint = KcpEndpoint::new();
        endpoint.run().await;

        let (input, output) = (
            endpoint.input_sender(),
            endpoint
                .output_receiver()
                .ok_or_else(|| anyhow::anyhow!("Failed to get output receiver"))?,
        );
        let (stop_sender, stop_receiver) = oneshot::channel();
        if let Some(packet) = init_packet {
            if packet.len() >= std::mem::size_of::<KcpPacketHeader>() {
                input.send(packet.into()).await?;
            }
        }
        Self::kcp_io(udp_socket.clone(), input, output, stop_receiver).await;

        let conn_id = tokio::time::timeout(timeout, endpoint.accept()).await??;
        if let Some(stream) = stream::KcpStream::new(&endpoint, conn_id) {
            Ok((
                Self {
                    _endpoint: endpoint,
                    stop_sender: Some(stop_sender),
                    probe_tx: None,
                },
                Self::create_framed(stream, udp_socket.local_addr().ok()),
            ))
        } else {
            Err(anyhow::anyhow!("Failed to create KcpStream"))
        }
    }

    pub async fn connect(
        udp_socket: Arc<UdpSocket>,
        timeout: std::time::Duration,
    ) -> ResultType<(Self, Stream)> {
        let mut endpoint = KcpEndpoint::new();
        endpoint.run().await;

        let (input, output) = (
            endpoint.input_sender(),
            endpoint
                .output_receiver()
                .ok_or_else(|| anyhow::anyhow!("Failed to get output receiver"))?,
        );
        let (stop_sender, stop_receiver) = oneshot::channel();
        Self::kcp_io(udp_socket.clone(), input, output, stop_receiver).await;

        let conn_id = endpoint.connect(timeout, 0, 0, Bytes::new()).await?;
        if let Some(stream) = stream::KcpStream::new(&endpoint, conn_id) {
            Ok((
                Self {
                    _endpoint: endpoint,
                    stop_sender: Some(stop_sender),
                    probe_tx: None,
                },
                Self::create_framed(stream, udp_socket.local_addr().ok()),
            ))
        } else {
            Err(anyhow::anyhow!("Failed to create KcpStream"))
        }
    }

    async fn kcp_io(
        udp_socket: Arc<UdpSocket>,
        input: mpsc::Sender<KcpPacket>,
        mut output: mpsc::Receiver<KcpPacket>,
        mut stop_receiver: oneshot::Receiver<()>,
    ) {
        let udp = udp_socket.clone();
        tokio::spawn(async move {
            let mut buf = vec![0; 1500];
            loop {
                tokio::select! {
                    _ = &mut stop_receiver => {
                        log::debug!("KCP io loop received stop signal");
                        break;
                    }
                    Some(data) = output.recv() => {
                        if let Err(e) = udp.send(&data.inner()).await {
                            log::debug!("KCP send error: {:?}", e);
                            break;
                        }
                    }
                    result = udp.recv_from(&mut buf) => {
                        match result {
                            Ok((size, _)) => {
                                if size < std::mem::size_of::<KcpPacketHeader>() {
                                    continue;
                                }
                                input
                                    .send(BytesMut::from(&buf[..size]).into())
                                    .await.ok();
                            }
                            Err(e) => {
                                log::debug!("KCP recv_from error: {:?}", e);
                                break;
                            }
                        }
                    }
                    else => {
                        log::debug!("KCP endpoint input closed");
                        break;
                    }
                }
            }
        });
    }
}

impl Drop for KcpStream {
    fn drop(&mut self) {
        if let Some(sender) = self.stop_sender.take() {
            let _ = sender.send(());
        }
    }
}

// ---------------------------------------------------------------------------
// LOCAL FORK (FastRustDesk 1.9, P1-b): KCP for private-address candidates,
// with an XOR forward-error-correction layer under it.
//
// KCP alone keeps throughput on a lossy path (2.84 Mbps of 2.9 at 15 % loss
// each way in `fast_candidates::tests::kcp_under_loss`), but every lost
// datagram still costs a retransmission round trip, and a frame is ~10
// datagrams: latency p50 172 ms, p99 497 ms. Parsec's ~20 ms on the same path
// comes from FEC. Here every `k` datagrams are followed by one parity
// datagram (XOR of the length-prefixed payloads), so one loss per group is
// repaired on arrival, without a round trip. A group that is not full after
// FEC_FLUSH_MS gets its parity early, so the tail of a frame is covered too.
//
// Wire format (both ends of a candidate KCP session are 1.9+, so it is never
// mixed with upstream's plain KCP):
//   [0xF1][group u16 BE][index u8][count u8] payload
// index < count: data (payload = KCP datagram);
// index == count: parity over `count` data datagrams,
//   payload = XOR of (len u16 BE || datagram), zero-padded to the longest.
// ---------------------------------------------------------------------------

const FEC_MAGIC: u8 = 0xF1;
const FEC_HDR: usize = 5;
const FEC_FLUSH_MS: u64 = 5;
/// Groups kept for repair (by id, newest last).
const FEC_KEEP_GROUPS: usize = 64;

/// Parameters of a candidate KCP session.
#[derive(Debug, Clone, Copy)]
pub struct FastKcpOpts {
    /// Data datagrams per parity datagram; 0 = no FEC.
    pub fec_k: u8,
    /// KCP fast-resend threshold (duplicate acks).
    pub resend: i32,
    /// KCP internal tick, ms.
    pub interval: i32,
}

impl Default for FastKcpOpts {
    fn default() -> Self {
        Self {
            fec_k: 4,
            resend: 2,
            interval: 10,
        }
    }
}

impl FastKcpOpts {
    /// Defaults, overridable with `fast-kcp-fec` (0..=16) and
    /// `fast-kcp-resend` (1..=5). Both ends must agree on whether FEC is on;
    /// the option is meant for experiments on paired test machines.
    pub fn from_config() -> Self {
        let mut o = Self::default();
        if let Ok(k) = config::Config::get_option("fast-kcp-fec").parse::<u8>() {
            o.fec_k = k.min(16);
        }
        if let Ok(r) = config::Config::get_option("fast-kcp-resend").parse::<i32>() {
            o.resend = r.clamp(1, 5);
        }
        o
    }

    fn factory(self) -> kcp_sys::endpoint::KcpConfigFactory {
        Box::new(move |conv| {
            let mut c = kcp_sys::ffi_safe::KcpConfig::new_turbo(conv);
            c.resend = Some(self.resend);
            c.interval = Some(self.interval);
            c
        })
    }
}

/// Sender half of the FEC layer.
struct FecEncoder {
    k: u8,
    group: u16,
    count: u8,
    parity: Vec<u8>,
}

impl FecEncoder {
    fn new(k: u8) -> Self {
        Self {
            k,
            group: 0,
            count: 0,
            parity: Vec::new(),
        }
    }

    fn hdr(group: u16, index: u8, count: u8) -> [u8; FEC_HDR] {
        let g = group.to_be_bytes();
        [FEC_MAGIC, g[0], g[1], index, count]
    }

    /// Wraps one datagram; returns it, plus the parity datagram when this
    /// one completed a group. Without FEC (k = 0) the datagram is sent bare.
    fn push(&mut self, data: &[u8]) -> (Vec<u8>, Option<Vec<u8>>) {
        if self.k == 0 {
            return (data.to_vec(), None);
        }
        let mut out = Vec::with_capacity(FEC_HDR + data.len());
        out.extend_from_slice(&Self::hdr(self.group, self.count, self.k));
        out.extend_from_slice(data);
        xor_into(&mut self.parity, data);
        self.count += 1;
        let parity = if self.count >= self.k { self.finish() } else { None };
        (out, parity)
    }

    /// Parity for the data sent so far in this group (possibly fewer than k),
    /// and start a new group. `None` if the group is empty.
    fn finish(&mut self) -> Option<Vec<u8>> {
        if self.count == 0 {
            return None;
        }
        let mut out = Vec::with_capacity(FEC_HDR + self.parity.len());
        out.extend_from_slice(&Self::hdr(self.group, self.count, self.count));
        out.extend_from_slice(&self.parity);
        self.parity.clear();
        self.count = 0;
        self.group = self.group.wrapping_add(1);
        Some(out)
    }
}

/// XOR `len u16 BE || data` into `acc`, growing it as needed.
fn xor_into(acc: &mut Vec<u8>, data: &[u8]) {
    let need = 2 + data.len();
    if acc.len() < need {
        acc.resize(need, 0);
    }
    let l = (data.len() as u16).to_be_bytes();
    acc[0] ^= l[0];
    acc[1] ^= l[1];
    for (a, b) in acc[2..].iter_mut().zip(data) {
        *a ^= *b;
    }
}

#[derive(Default)]
struct FecGroup {
    /// index -> datagram (data only).
    data: std::collections::HashMap<u8, Vec<u8>>,
    /// (count, parity payload).
    parity: Option<(u8, Vec<u8>)>,
    repaired: bool,
}

/// Receiver half: passes data through at once and repairs a single loss per
/// group from its parity.
struct FecDecoder {
    groups: std::collections::VecDeque<(u16, FecGroup)>,
    repaired: u64,
}

impl FecDecoder {
    fn new() -> Self {
        Self {
            groups: Default::default(),
            repaired: 0,
        }
    }

    fn group(&mut self, id: u16) -> &mut FecGroup {
        if let Some(i) = self.groups.iter().position(|g| g.0 == id) {
            return &mut self.groups[i].1;
        }
        if self.groups.len() >= FEC_KEEP_GROUPS {
            self.groups.pop_front();
        }
        self.groups.push_back((id, FecGroup::default()));
        &mut self.groups.back_mut().unwrap().1
    }

    /// One received datagram -> the KCP datagrams to feed in (0, 1 or 2).
    fn push(&mut self, pkt: &[u8], fec: bool) -> Vec<Vec<u8>> {
        if !fec {
            return vec![pkt.to_vec()];
        }
        if pkt.len() <= FEC_HDR || pkt[0] != FEC_MAGIC {
            return vec![];
        }
        let id = u16::from_be_bytes([pkt[1], pkt[2]]);
        let (index, count) = (pkt[3], pkt[4]);
        let body = &pkt[FEC_HDR..];
        let mut out = Vec::new();
        let g = self.group(id);
        if index < count {
            if g.data.contains_key(&index) {
                return out;
            }
            g.data.insert(index, body.to_vec());
            out.push(body.to_vec());
        } else if index == count && g.parity.is_none() {
            g.parity = Some((count, body.to_vec()));
        } else {
            return out;
        }
        // Repair: parity present, exactly one data datagram missing.
        if !g.repaired {
            if let Some((count, parity)) = &g.parity {
                if g.data.len() + 1 == *count as usize {
                    let mut acc = parity.clone();
                    for d in g.data.values() {
                        xor_into(&mut acc, d);
                    }
                    if acc.len() >= 2 {
                        let len = u16::from_be_bytes([acc[0], acc[1]]) as usize;
                        if len > 0 && 2 + len <= acc.len() {
                            let missing = (0..*count).find(|i| !g.data.contains_key(i));
                            if let Some(m) = missing {
                                let d = acc[2..2 + len].to_vec();
                                g.data.insert(m, d.clone());
                                g.repaired = true;
                                out.push(d);
                                self.repaired += 1;
                            }
                        }
                    }
                }
            }
        }
        out
    }
}

// ---------------------------------------------------------------------------
// LOCAL FORK (FastRustDesk 1.9, P1-d): path probe.
//
// kcp-sys answers a PING (flag 0x20) with a PONG (0x40) at the endpoint
// level, echoing the payload, for any established connection: the peer's
// application is not involved, so this works against every FastRustDesk
// candidate peer (96+) and against FastRDServer 1.9.1's relay. The probe sends
// `count` PINGs of `size` bytes, `gap` apart, below KCP (no retransmission),
// and reports how many came back and how fast: the raw round-trip loss and
// latency of the path, which KCP itself hides behind retransmissions.
//
// P1-e: FastRDServer 1.9.2's relay answers the probe itself and writes the
// round trip of the *other* leg of the relayed session into the reply
// (`PL || u32 BE ms` right after the sequence number), so the controller can
// add the two legs up. Other peers echo the padding unchanged.
// ---------------------------------------------------------------------------

const PROBE_HDR: usize = 14;
const PROBE_PING: u8 = 0x20;
const PROBE_PONG: u8 = 0x40;
const PROBE_MAGIC: &[u8; 4] = b"FRP1";
/// How long to wait for replies after the last probe left.
const PROBE_TAIL: std::time::Duration = std::time::Duration::from_millis(250);
/// P1-e: where a relay puts the other leg's round trip in its reply.
const PROBE_PEER_AT: usize = PROBE_HDR + 8;
const PROBE_PEER_UNKNOWN: u32 = u32::MAX;

#[derive(Debug, Clone, Copy, Default)]
pub struct ProbeStats {
    pub sent: u32,
    pub received: u32,
    pub rtt_min_ms: u32,
    pub rtt_p50_ms: u32,
    pub rtt_p90_ms: u32,
    pub rtt_max_ms: u32,
    /// P1-e: the far leg's round trip, as reported by a relay.
    pub peer_leg_ms: Option<u32>,
}

impl ProbeStats {
    /// Round-trip loss, 0.0..=1.0.
    pub fn loss(&self) -> f32 {
        if self.sent == 0 {
            return 1.0;
        }
        1.0 - self.received as f32 / self.sent as f32
    }

    /// Queueing under the probe's load: how far the slow replies fall
    /// behind the fastest one.
    pub fn queueing_ms(&self) -> u32 {
        self.rtt_p90_ms.saturating_sub(self.rtt_min_ms)
    }

    /// The typical round trip end to end: this leg plus, for a relay that
    /// reports it, the far leg. None when the far leg is unknown.
    pub fn end_to_end_ms(&self, relayed: bool) -> Option<u32> {
        if relayed {
            self.peer_leg_ms.map(|p| self.rtt_p50_ms + p)
        } else {
            Some(self.rtt_p50_ms)
        }
    }
}

pub struct ProbeReq {
    count: u32,
    size: usize,
    gap: std::time::Duration,
    reply: oneshot::Sender<Option<ProbeStats>>,
}

struct ProbeRun {
    req: ProbeReq,
    hdr: [u8; 12],
    sent_at: Vec<tokio::time::Instant>,
    rtts: Vec<u32>,
    got: Vec<bool>,
    next_at: tokio::time::Instant,
    peer_leg_ms: Option<u32>,
}

fn is_probe_reply(d: &[u8]) -> bool {
    d.len() >= PROBE_HDR + 8 && d[12] & PROBE_PONG != 0 && &d[PROBE_HDR..PROBE_HDR + 4] == PROBE_MAGIC
}

impl ProbeRun {
    fn new(req: ProbeReq, hdr: [u8; 12]) -> Self {
        let n = req.count as usize;
        Self {
            req,
            hdr,
            sent_at: Vec::with_capacity(n),
            rtts: Vec::with_capacity(n),
            got: vec![false; n],
            next_at: tokio::time::Instant::now(),
            peer_leg_ms: None,
        }
    }

    fn wake_at(&self) -> tokio::time::Instant {
        if (self.sent_at.len() as u32) < self.req.count {
            self.next_at
        } else {
            *self.sent_at.last().unwrap_or(&self.next_at) + PROBE_TAIL
        }
    }

    /// The next PING datagram, if any are left to send.
    fn next_probe(&mut self) -> Option<Vec<u8>> {
        let seq = self.sent_at.len() as u32;
        if seq >= self.req.count {
            return None;
        }
        let mut p = Vec::with_capacity(self.req.size.max(PROBE_HDR + 8));
        p.extend_from_slice(&self.hdr);
        p.push(PROBE_PING);
        p.push(0);
        p.extend_from_slice(PROBE_MAGIC);
        p.extend_from_slice(&seq.to_be_bytes());
        p.resize(self.req.size.max(PROBE_HDR + 8), 0x5a);
        self.sent_at.push(tokio::time::Instant::now());
        self.next_at += self.req.gap;
        Some(p)
    }

    fn is_done(&self) -> bool {
        self.sent_at.len() as u32 >= self.req.count
            && tokio::time::Instant::now() >= self.wake_at()
    }

    fn all_back(&self) -> bool {
        self.rtts.len() as u32 >= self.req.count
    }

    /// Consumes `d` if it is a reply to this probe.
    fn on_reply(&mut self, d: &[u8]) -> bool {
        if !is_probe_reply(d) || d[..12] != self.hdr {
            return is_probe_reply(d);
        }
        let seq = u32::from_be_bytes([d[18], d[19], d[20], d[21]]) as usize;
        if seq < self.sent_at.len() && !self.got[seq] {
            self.got[seq] = true;
            self.rtts.push(self.sent_at[seq].elapsed().as_millis() as u32);
        }
        if d.len() >= PROBE_PEER_AT + 6 && &d[PROBE_PEER_AT..PROBE_PEER_AT + 2] == b"PL" {
            let b = &d[PROBE_PEER_AT + 2..PROBE_PEER_AT + 6];
            let ms = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
            if ms != PROBE_PEER_UNKNOWN {
                self.peer_leg_ms = Some(ms);
            }
        }
        true
    }

    fn finish(mut self) {
        self.rtts.sort_unstable();
        let n = self.rtts.len();
        let stats = ProbeStats {
            sent: self.sent_at.len() as u32,
            received: n as u32,
            rtt_min_ms: self.rtts.first().copied().unwrap_or(0),
            rtt_p50_ms: self.rtts.get(n / 2).copied().unwrap_or(0),
            rtt_p90_ms: self.rtts.get(n * 9 / 10).copied().unwrap_or(0),
            rtt_max_ms: self.rtts.last().copied().unwrap_or(0),
            peer_leg_ms: self.peer_leg_ms,
        };
        let _ = self.req.reply.send(Some(stats));
    }
}

impl KcpStream {
    /// Measure this session's path (P1-d). `None` if the session has no
    /// probe support (upstream KCP) or has sent nothing yet.
    pub async fn probe(
        &self,
        count: u32,
        size: usize,
        gap: std::time::Duration,
    ) -> Option<ProbeStats> {
        let tx = self.probe_tx.as_ref()?;
        let (reply, rx) = oneshot::channel();
        tx.send(ProbeReq {
            count,
            size,
            gap,
            reply,
        })
        .await
        .ok()?;
        let budget = gap * count + PROBE_TAIL + std::time::Duration::from_millis(500);
        tokio::time::timeout(budget, rx).await.ok()?.ok()?
    }
}

impl KcpStream {
    fn endpoint_with(opts: FastKcpOpts) -> KcpEndpoint {
        let mut endpoint = KcpEndpoint::new();
        endpoint.set_kcp_config_factory(opts.factory());
        endpoint
    }

    /// Candidate session, controlled side. `first` is the raw first datagram
    /// (it fixed the peer, so `udp_socket` is already connected).
    pub async fn accept_fast(
        udp_socket: Arc<UdpSocket>,
        timeout: std::time::Duration,
        first: &[u8],
        opts: FastKcpOpts,
    ) -> ResultType<(Self, Stream)> {
        let mut endpoint = Self::endpoint_with(opts);
        endpoint.run().await;
        let (input, output) = (
            endpoint.input_sender(),
            endpoint
                .output_receiver()
                .ok_or_else(|| anyhow::anyhow!("Failed to get output receiver"))?,
        );
        let (stop_sender, stop_receiver) = oneshot::channel();
        let mut dec = FecDecoder::new();
        for d in dec.push(first, opts.fec_k > 0) {
            if d.len() >= std::mem::size_of::<KcpPacketHeader>() {
                input.send(BytesMut::from(&d[..]).into()).await?;
            }
        }
        let (probe_tx, probe_rx) = mpsc::channel(1);
        Self::kcp_io_fec(udp_socket.clone(), input, output, stop_receiver, opts.fec_k, dec, probe_rx).await;
        let conn_id = tokio::time::timeout(timeout, endpoint.accept()).await??;
        let stream = stream::KcpStream::new(&endpoint, conn_id)
            .ok_or_else(|| anyhow::anyhow!("Failed to create KcpStream"))?;
        Ok((
            Self {
                _endpoint: endpoint,
                stop_sender: Some(stop_sender),
                probe_tx: Some(probe_tx),
            },
            Self::create_framed(stream, udp_socket.local_addr().ok()),
        ))
    }

    /// Candidate session, controller side (`udp_socket` connected to the
    /// candidate address).
    pub async fn connect_fast(
        udp_socket: Arc<UdpSocket>,
        timeout: std::time::Duration,
        opts: FastKcpOpts,
    ) -> ResultType<(Self, Stream)> {
        Self::connect_fast_data(udp_socket, timeout, 1, opts, Bytes::new()).await
    }

    /// `connect_fast` with connection data in the SYN (the relay's hello,
    /// 1.9 P1-c) and up to `attempts` SYNs of `timeout` each: kcp-sys does not
    /// retransmit a SYN, so one lost datagram would otherwise fail the leg.
    pub async fn connect_fast_data(
        udp_socket: Arc<UdpSocket>,
        timeout: std::time::Duration,
        attempts: u32,
        opts: FastKcpOpts,
        conn_data: Bytes,
    ) -> ResultType<(Self, Stream)> {
        let mut endpoint = Self::endpoint_with(opts);
        endpoint.run().await;
        let (input, output) = (
            endpoint.input_sender(),
            endpoint
                .output_receiver()
                .ok_or_else(|| anyhow::anyhow!("Failed to get output receiver"))?,
        );
        let (stop_sender, stop_receiver) = oneshot::channel();
        let (probe_tx, probe_rx) = mpsc::channel(1);
        Self::kcp_io_fec(udp_socket.clone(), input, output, stop_receiver, opts.fec_k, FecDecoder::new(), probe_rx).await;
        let mut conn_id = None;
        let mut last_err = None;
        for _ in 0..attempts.max(1) {
            match endpoint.connect(timeout, 0, 0, conn_data.clone()).await {
                Ok(c) => {
                    conn_id = Some(c);
                    break;
                }
                Err(e) => last_err = Some(e),
            }
        }
        let conn_id = match conn_id {
            Some(c) => c,
            None => {
                let _ = stop_sender.send(());
                return Err(anyhow::anyhow!("KCP connect failed: {:?}", last_err));
            }
        };
        let stream = stream::KcpStream::new(&endpoint, conn_id)
            .ok_or_else(|| anyhow::anyhow!("Failed to create KcpStream"))?;
        Ok((
            Self {
                _endpoint: endpoint,
                stop_sender: Some(stop_sender),
                probe_tx: Some(probe_tx),
            },
            Self::create_framed(stream, udp_socket.local_addr().ok()),
        ))
    }

    async fn kcp_io_fec(
        udp_socket: Arc<UdpSocket>,
        input: mpsc::Sender<KcpPacket>,
        mut output: mpsc::Receiver<KcpPacket>,
        mut stop_receiver: oneshot::Receiver<()>,
        fec_k: u8,
        mut dec: FecDecoder,
        mut probe_rx: mpsc::Receiver<ProbeReq>,
    ) {
        let udp = udp_socket.clone();
        let fec = fec_k > 0;
        tokio::spawn(async move {
            let mut enc = FecEncoder::new(fec_k);
            let mut buf = vec![0; 2048];
            let flush = std::time::Duration::from_millis(FEC_FLUSH_MS);
            let mut flush_at: Option<tokio::time::Instant> = None;
            // 1.9 P1-d: this connection's KCP header (conv + session ids),
            // learnt from our own outgoing packets, and a running probe.
            let mut hdr: Option<[u8; 12]> = None;
            let mut probe: Option<ProbeRun> = None;
            loop {
                let sleep = async {
                    match flush_at {
                        Some(t) => tokio::time::sleep_until(t).await,
                        None => std::future::pending().await,
                    }
                };
                let probe_tick = async {
                    match probe.as_ref().map(|p| p.wake_at()) {
                        Some(t) => tokio::time::sleep_until(t).await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    _ = &mut stop_receiver => break,
                    Some(req) = probe_rx.recv(), if probe.is_none() => {
                        match hdr {
                            Some(h) => probe = Some(ProbeRun::new(req, h)),
                            None => { let _ = req.reply.send(None); }
                        }
                    }
                    _ = probe_tick => {
                        let mut finished = false;
                        if let Some(p) = probe.as_mut() {
                            if let Some(pkt) = p.next_probe() {
                                let (wire, parity) = enc.push(&pkt);
                                let _ = udp.send(&wire).await;
                                if let Some(par) = parity {
                                    let _ = udp.send(&par).await;
                                    flush_at = None;
                                } else if fec && flush_at.is_none() {
                                    flush_at = Some(tokio::time::Instant::now() + flush);
                                }
                            } else {
                                finished = p.is_done();
                            }
                        }
                        if finished {
                            if let Some(p) = probe.take() {
                                p.finish();
                            }
                        }
                    }
                    Some(data) = output.recv() => {
                        let data = data.inner();
                        if data.len() >= PROBE_HDR {
                            let mut h = [0u8; 12];
                            h.copy_from_slice(&data[..12]);
                            hdr = Some(h);
                        }
                        let (pkt, parity) = enc.push(&data);
                        if udp.send(&pkt).await.is_err() {
                            break;
                        }
                        if let Some(p) = parity {
                            let _ = udp.send(&p).await;
                            flush_at = None;
                        } else if fec && flush_at.is_none() {
                            flush_at = Some(tokio::time::Instant::now() + flush);
                        }
                    }
                    _ = sleep => {
                        flush_at = None;
                        if let Some(p) = enc.finish() {
                            let _ = udp.send(&p).await;
                        }
                    }
                    result = udp.recv(&mut buf) => {
                        match result {
                            Ok(size) => {
                                for d in dec.push(&buf[..size], fec) {
                                    if d.len() < std::mem::size_of::<KcpPacketHeader>() {
                                        continue;
                                    }
                                    if let Some(p) = probe.as_mut() {
                                        if p.on_reply(&d) {
                                            continue;
                                        }
                                    } else if is_probe_reply(&d) {
                                        // A late reply to a finished probe.
                                        continue;
                                    }
                                    input.send(BytesMut::from(&d[..]).into()).await.ok();
                                }
                                if probe.as_ref().map(|p| p.all_back()).unwrap_or(false) {
                                    if let Some(p) = probe.take() {
                                        p.finish();
                                    }
                                }
                            }
                            Err(e) => {
                                log::debug!("KCP recv error: {:?}", e);
                                break;
                            }
                        }
                    }
                }
            }
            if dec.repaired > 0 {
                log::info!("KCP FEC: {} datagrams repaired without retransmission", dec.repaired);
            }
        });
    }
}

#[cfg(test)]
mod fec_tests {
    use super::*;

    /// The same vector is asserted in FastRDServer `relay_udp.rs`
    /// (`tests::fec_wire_vector`): the relay speaks this format too (1.9 P1-c).
    #[test]
    fn fec_wire_vector() {
        let mut enc = FecEncoder::new(2);
        let (a, p0) = enc.push(b"abc");
        let (b, p1) = enc.push(b"de");
        assert_eq!(a, [0xF1, 0, 0, 0, 2, b'a', b'b', b'c']);
        assert_eq!(b, [0xF1, 0, 0, 1, 2, b'd', b'e']);
        assert!(p0.is_none());
        assert_eq!(
            p1.unwrap(),
            [0xF1, 0, 0, 2, 2, 0, 1, b'a' ^ b'd', b'b' ^ b'e', b'c']
        );
    }

    #[test]
    fn any_single_loss_in_a_group_is_repaired() {
        let data: Vec<Vec<u8>> = (0..4u8).map(|i| vec![i; 100 + i as usize * 37]).collect();
        for lost in 0..4 {
            let mut enc = FecEncoder::new(4);
            let mut dec = FecDecoder::new();
            let mut wire = vec![];
            for d in &data {
                let (p, par) = enc.push(d);
                wire.push(p);
                if let Some(par) = par {
                    wire.push(par);
                }
            }
            assert_eq!(wire.len(), 5);
            let mut got = vec![];
            for (i, p) in wire.iter().enumerate() {
                if i != lost {
                    got.extend(dec.push(p, true));
                }
            }
            got.sort();
            let mut want = data.clone();
            want.sort();
            assert_eq!(got, want, "lost {}", lost);
            assert_eq!(dec.repaired, 1);
        }
    }

    #[test]
    fn partial_group_parity_and_duplicates() {
        let mut enc = FecEncoder::new(4);
        let mut dec = FecDecoder::new();
        let (a, _) = enc.push(b"first datagram");
        let (b, _) = enc.push(b"second, longer datagram");
        let par = enc.finish().unwrap();
        // Lose `b`; parity of the partial group (count 2) repairs it.
        assert_eq!(dec.push(&a, true), vec![b"first datagram".to_vec()]);
        assert_eq!(dec.push(&a, true), Vec::<Vec<u8>>::new()); // duplicate
        assert_eq!(dec.push(&par, true), vec![b"second, longer datagram".to_vec()]);
        // Late arrival of the repaired datagram is a duplicate.
        assert!(dec.push(&b, true).is_empty());
        // Next group starts fresh.
        let (c, _) = enc.push(b"third");
        assert_eq!(dec.push(&c, true), vec![b"third".to_vec()]);
        // Garbage and two losses: nothing invented.
        assert!(dec.push(b"\x00junk", true).is_empty());
    }

    #[test]
    fn no_fec_passes_through() {
        let mut enc = FecEncoder::new(0);
        let (p, par) = enc.push(b"x");
        assert_eq!(p, b"x");
        assert!(par.is_none());
        assert_eq!(FecDecoder::new().push(b"x", false), vec![b"x".to_vec()]);
    }
}

#[cfg(test)]
mod probe_tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    /// Server and client KCP sessions, the client going through a UDP hop
    /// that drops `loss` of the datagrams each way.
    async fn pair(loss: f64, fec_k: u8) -> (KcpStream, KcpStream, Stream, Stream) {
        let lo = |p| SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), p);
        let server = UdpSocket::bind(lo(0)).await.unwrap();
        let hop = Arc::new(UdpSocket::bind(lo(0)).await.unwrap());
        let client = UdpSocket::bind(lo(0)).await.unwrap();
        let (sa, ha, ca) = (
            server.local_addr().unwrap(),
            hop.local_addr().unwrap(),
            client.local_addr().unwrap(),
        );
        client.connect(ha).await.unwrap();
        {
            let hop = hop.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 2048];
                let mut seed: u64 = 0x9E3779B97F4A7C15;
                while let Ok((n, from)) = hop.recv_from(&mut buf).await {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    if ((seed % 10_000) as f64) / 10_000.0 < loss {
                        continue;
                    }
                    let to = if from == ca { sa } else { ca };
                    let _ = hop.send_to(&buf[..n], to).await;
                }
            });
        }
        let opts = FastKcpOpts {
            fec_k,
            ..Default::default()
        };
        let srv = tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            let (n, from) = server.recv_from(&mut buf).await.unwrap();
            server.connect(from).await.unwrap();
            KcpStream::accept_fast(Arc::new(server), std::time::Duration::from_secs(5), &buf[..n], opts)
                .await
                .unwrap()
        });
        let (kc, sc) = KcpStream::connect_fast_data(
            Arc::new(client),
            std::time::Duration::from_millis(300),
            10,
            opts,
            Bytes::new(),
        )
        .await
        .unwrap();
        let (ks, ss) = srv.await.unwrap();
        (kc, ks, sc, ss)
    }

    #[tokio::test]
    async fn probe_on_a_clean_path() {
        let (kc, _ks, _sc, _ss) = pair(0.0, 4).await;
        let p = kc
            .probe(40, 1000, std::time::Duration::from_millis(5))
            .await
            .expect("probe");
        assert_eq!(p.sent, 40);
        assert_eq!(p.received, 40, "{:?}", p);
        assert!(p.loss() == 0.0);
        // A plain peer echoes the padding: no far-leg report.
        assert!(p.peer_leg_ms.is_none());
        assert!(p.rtt_min_ms <= p.rtt_p50_ms && p.rtt_p50_ms <= p.rtt_p90_ms && p.rtt_p90_ms <= p.rtt_max_ms);
    }

    #[tokio::test]
    async fn probe_sees_loss_kcp_would_hide() {
        // 15 % each way: round trip ~28 %.
        let (kc, _ks, mut sc, mut ss) = pair(0.15, 0).await;
        let p = kc
            .probe(40, 1000, std::time::Duration::from_millis(5))
            .await
            .expect("probe");
        assert!(p.loss() > 0.10 && p.loss() < 0.55, "{:?}", p);
        // The session still works: the probe consumed only its own replies.
        sc.send_raw(b"hello".to_vec()).await.unwrap();
        let got = ss.next_timeout(3000).await.unwrap().unwrap();
        assert_eq!(&got[..], b"hello");
    }

    #[tokio::test]
    async fn upstream_sessions_have_no_probe() {
        let k = KcpStream {
            _endpoint: KcpEndpoint::new(),
            stop_sender: None,
            probe_tx: None,
        };
        assert!(k.probe(4, 100, std::time::Duration::from_millis(1)).await.is_none());
    }
}
