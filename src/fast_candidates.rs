//! FastRustDesk 1.9 (P0-1): private-address candidates
//! (FastRustDesk-DESIGN-v1.9-network.md, section 3).
//!
//! The controlled side only ever told the controller its *public* address.
//! Two sites joined by a VPN, or two machines behind different exits of one
//! network, could reach each other privately, but went through the relay over
//! the public internet instead (measured: 52 ms and 31 593 TCP retransmissions
//! in 3 minutes, where Parsec found an 11 ms private path).
//!
//! Now the controlled side also listens on a fresh TCP port on all interfaces
//! and reports `private IPv4:port` candidates plus a 16-byte secret in
//! `PunchHoleSent`; the server passes them (private ranges only, at most 4) in
//! `PunchHoleResponse`; the controller races them against the existing
//! attempts. A connection to the candidate listener must first send one frame,
//! `"FRC1" || secret`, before it is handed to the normal session entry point,
//! so a stranger on the LAN never gets a session (or its `same_account` flag)
//! through this port. Identity is still checked with the server-signed key.
//!
//! 1.9 P1-b: the same port number is also bound for UDP and serves one KCP
//! session (upstream's `KcpStream`, turbo mode: 1200-byte MTU, 10 ms tick,
//! fast resend after 2 duplicate acks, no congestion window). On a lossy path
//! TCP halves its window and stalls for an RTO on every loss; measured on a
//! test VPN path (15 % random loss) it delivered a median 142 kbps where
//! Parsec's UDP stream held 0.9 Mbps. The controller tries KCP and TCP to each
//! candidate and prefers KCP; the same preamble guards both. Nothing changes
//! on the wire to the server: a candidate address now just means "TCP and
//! UDP on this port". Old controlled sides have no UDP socket there, so the
//! KCP handshake fails and TCP is used. `fast-candidate-kcp = N` turns it off
//! on either side.

use hbb_common::{log, AddrMangle};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

pub const MAX_CANDIDATES: usize = 4;
pub const SECRET_LEN: usize = 16;
const MAGIC: &[u8; 4] = b"FRC1";
/// How long a connection to the candidate listener has to present the preamble.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
const PREAMBLE_TIMEOUT_MS: u64 = 2000;
/// Controller side: per-candidate connect timeout. A private path either
/// answers within a few RTTs or does not exist.
pub const CONNECT_TIMEOUT_MS: u64 = 1500;

/// Segment size for private-path connections. Private paths are usually VPNs
/// or overlays with a reduced MTU (measured on a test VPN: 1400-1427 bytes;
/// Tailscale: 1280), and they rarely return ICMP "fragmentation needed", so
/// full 1460-byte segments were silently dropped and retransmitted (6.1 % of
/// all bytes in the first 92 test). 1240 fits a 1280 MTU and costs ~3 % of
/// headers. Override with the `fast-candidate-mss` option (536..=1460, 0 = off).
pub const DEFAULT_MSS: u32 = 1240;

/// How long a TCP candidate that connected first waits for KCP to the same
/// address before it is used instead.
pub const KCP_GRACE_MS: u64 = 500;

/// KCP candidates are on unless `fast-candidate-kcp = N`.
pub fn kcp_enabled() -> bool {
    hbb_common::config::Config::get_option("fast-candidate-kcp") != "N"
}

pub fn candidate_mss() -> Option<u32> {
    match hbb_common::config::Config::get_option("fast-candidate-mss").trim() {
        "" => Some(DEFAULT_MSS),
        "0" => None,
        v => v.parse::<u32>().ok().filter(|v| (536..=1460).contains(v)),
    }
}

/// Caps the segments *we send* on a connected socket. macOS only accepts a
/// useful TCP_MAXSEG after the connection is up (XNU bounds it by the current
/// segment size), so it is set right after connect / accept. The controlled
/// side sends the video, so its setting covers the heavy direction even when
/// the controller cannot clamp (Windows has no settable TCP_MAXSEG).
pub fn clamp_mss(stream: &hbb_common::tokio::net::TcpStream) {
    let Some(mss) = candidate_mss() else {
        return;
    };
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let v: hbb_common::libc::c_int = mss as _;
        let rc = unsafe {
            hbb_common::libc::setsockopt(
                stream.as_raw_fd(),
                hbb_common::libc::IPPROTO_TCP,
                hbb_common::libc::TCP_MAXSEG,
                &v as *const _ as *const hbb_common::libc::c_void,
                std::mem::size_of::<hbb_common::libc::c_int>() as _,
            )
        };
        if rc != 0 {
            log::warn!(
                "candidates: TCP_MAXSEG {} refused: {}",
                mss,
                std::io::Error::last_os_error()
            );
        }
    }
    #[cfg(not(unix))]
    let _ = (stream, mss);
}

/// RFC 1918 and CGNAT (100.64/10: Tailscale and similar overlays). Same table
/// as the server's filter.
pub fn is_private_candidate(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_private() || (o[0] == 100 && (o[1] & 0xc0) == 64)
        }
        IpAddr::V6(_) => false,
    }
}

pub fn preamble(secret: &[u8]) -> Vec<u8> {
    let mut v = MAGIC.to_vec();
    v.extend_from_slice(secret);
    v
}

/// Constant-time check of a received preamble frame.
pub fn preamble_ok(frame: &[u8], secret: &[u8]) -> bool {
    if secret.len() != SECRET_LEN || frame.len() != MAGIC.len() + SECRET_LEN {
        return false;
    }
    let want = preamble(secret);
    want.iter()
        .zip(frame)
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}

/// What the controller may use from a PunchHoleResponse: decoded, re-checked
/// (private, non-zero port), capped. Empty without a proper secret.
pub fn from_response(cands: &[hbb_common::bytes::Bytes], secret: &[u8]) -> Vec<SocketAddr> {
    if secret.len() != SECRET_LEN {
        return Vec::new();
    }
    cands
        .iter()
        .map(|c| AddrMangle::decode(c))
        .filter(|a| a.port() != 0 && is_private_candidate(a.ip()))
        .take(MAX_CANDIDATES)
        .collect()
}

/// Private IPv4 addresses of the interfaces that are up, in interface order.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn local_private_v4() -> Vec<Ipv4Addr> {
    let mut out = Vec::new();
    for i in default_net::get_interfaces() {
        for n in &i.ipv4 {
            let ip = n.addr;
            if !ip.is_loopback()
                && !ip.is_link_local()
                && is_private_candidate(IpAddr::V4(ip))
                && !out.contains(&ip)
            {
                out.push(ip);
            }
        }
    }
    out.truncate(MAX_CANDIDATES);
    out
}

/// 1.9 P1-f: whether `ip` sits on one of this machine's own IPv4 subnets,
/// i.e. a real LAN neighbour rather than an address reached through a VPN or
/// another router. Point-to-point (/32) and /0 interfaces never count.
pub fn on_link(ip: IpAddr) -> bool {
    let IpAddr::V4(ip) = ip else {
        return false;
    };
    default_net::get_interfaces()
        .iter()
        .flat_map(|i| i.ipv4.iter())
        .any(|n| same_subnet(n.addr, n.prefix_len, ip))
}

fn same_subnet(local: Ipv4Addr, prefix_len: u8, ip: Ipv4Addr) -> bool {
    if prefix_len == 0 || prefix_len >= 32 || local == ip || local.is_loopback() {
        return false;
    }
    let mask = u32::MAX << (32 - prefix_len as u32);
    u32::from(local) & mask == u32::from(ip) & mask
}

/// 1.9 P1-f, controlled side: once a session that came in over a routed
/// private path (VPN) had to scale its capture down, stop offering private
/// candidates to that peer's public address for AVOID_FOR, so the next
/// sessions go through the relay. The 100 and 101 tests: a test VPN probed
/// clean and fell over within 20-40 s of 4K video, every time.
/// 1.9 b108: also set when the frame rate had to drop to 10 fps or less
/// (resolution now drops last), and kept across restarts in the local option
/// `fast-avoid-routed` (`ip=unix secs,...`): the 107 upgrade restart forgot
/// it and a laptop went over its collapsing VPN path again.
pub const AVOID_FOR: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

lazy_static::lazy_static! {
    static ref AVOID: std::sync::Mutex<std::collections::HashMap<IpAddr, std::time::Instant>> = Default::default();
    static ref ROUTED_SESSIONS: std::sync::Mutex<std::collections::HashMap<i32, IpAddr>> = Default::default();
}

const AVOID_OPT: &str = "fast-avoid-routed";

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Parse `ip=unix secs,...` into marks still within AVOID_FOR.
fn parse_avoid(v: &str, now_unix: u64) -> Vec<(IpAddr, u64)> {
    v.split(',')
        .filter_map(|e| {
            let (ip, ts) = e.split_once('=')?;
            let ip: IpAddr = ip.trim().parse().ok()?;
            let ts: u64 = ts.trim().parse().ok()?;
            let age = now_unix.checked_sub(ts)?;
            (age < AVOID_FOR.as_secs()).then_some((ip, age))
        })
        .collect()
}

/// Load the persisted marks once per process.
fn load_avoid(a: &mut std::collections::HashMap<IpAddr, std::time::Instant>) {
    static LOADED: std::sync::Once = std::sync::Once::new();
    LOADED.call_once(|| {
        if cfg!(test) {
            return;
        }
        let v = hbb_common::config::LocalConfig::get_option(AVOID_OPT);
        for (ip, age) in parse_avoid(&v, unix_now()) {
            if let Some(t) = std::time::Instant::now().checked_sub(std::time::Duration::from_secs(age)) {
                a.entry(ip).or_insert(t);
            }
        }
        if !a.is_empty() {
            log::info!("candidates: {} relay-only peer(s) remembered from before the restart", a.len());
        }
    });
}

fn save_avoid(a: &std::collections::HashMap<IpAddr, std::time::Instant>) {
    if cfg!(test) {
        return;
    }
    let now = unix_now();
    let v: Vec<String> = a
        .iter()
        .map(|(ip, t)| format!("{}={}", ip, now.saturating_sub(t.elapsed().as_secs())))
        .collect();
    hbb_common::config::LocalConfig::set_option_fresh(AVOID_OPT.to_owned(), v.join(","));
}

/// Private candidates are not offered to `peer` right now.
pub fn avoiding(peer: IpAddr) -> bool {
    let mut a = AVOID.lock().unwrap();
    load_avoid(&mut a);
    a.retain(|_, t| t.elapsed() < AVOID_FOR);
    a.contains_key(&peer)
}

/// Connection `conn_id` runs over a routed private path from `peer`.
pub fn track_routed(conn_id: i32, peer: IpAddr) {
    ROUTED_SESSIONS.lock().unwrap().insert(conn_id, peer);
}

pub fn untrack_routed(conn_id: i32) {
    ROUTED_SESSIONS.lock().unwrap().remove(&conn_id);
}

/// The link to `conn_ids` was overloaded: the capture was scaled down, or
/// (1.9 b108) the frame rate had to drop to 10 fps or less.
pub fn on_capture_downscale(conn_ids: impl IntoIterator<Item = i32>) {
    let peers: Vec<IpAddr> = {
        let r = ROUTED_SESSIONS.lock().unwrap();
        conn_ids
            .into_iter()
            .filter_map(|id| r.get(&id).copied())
            .collect()
    };
    if peers.is_empty() {
        return;
    }
    let mut a = AVOID.lock().unwrap();
    load_avoid(&mut a);
    a.retain(|_, t| t.elapsed() < AVOID_FOR);
    let mut added = false;
    for p in peers {
        if a.insert(p, std::time::Instant::now()).is_none() {
            added = true;
            log::info!(
                "candidates: routed private path from {} overloaded; relay only for {:?}",
                p,
                AVOID_FOR
            );
        }
    }
    if added {
        save_avoid(&a);
    }
}

/// Controlled side: one listener per punch request.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub struct Offer {
    pub candidates: Vec<hbb_common::bytes::Bytes>,
    pub secret: hbb_common::bytes::Bytes,
}

/// Starts the candidate listener and returns what to put in `PunchHoleSent`,
/// or `None` when this machine has no private address (or binding fails).
/// The listener accepts until `timeout_ms`; the first connection that presents
/// the preamble becomes a normal session (`create_tcp_connection`, with this
/// request's `meta`), and the listener closes.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub async fn offer(
    server: crate::server::ServerPtr,
    meta: crate::server::ConnectionMeta,
    peer: IpAddr,
    timeout_ms: u64,
) -> Option<Offer> {
    if avoiding(peer) {
        log::info!(
            "candidates: not offered to {}: its private path overloaded recently",
            peer
        );
        return None;
    }
    offer_with(timeout_ms, move |s, addr| {
        let (server, mut meta) = (server.clone(), meta.clone());
        if !on_link(addr.ip()) {
            meta.fast_routed_peer = Some(peer);
        }
        async move {
            if let Err(e) = crate::server::create_tcp_connection(server, s, addr, true, meta).await
            {
                log::warn!("candidates: session from {} failed: {}", addr, e);
            }
        }
    })
    .await
}

/// `offer` with the session entry point as a parameter (tests use a probe).
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub async fn offer_with<F, Fut>(timeout_ms: u64, on_session: F) -> Option<Offer>
where
    F: Fn(hbb_common::Stream, SocketAddr) -> Fut + Clone + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let ips = local_private_v4();
    if ips.is_empty() {
        return None;
    }
    let listener = match hbb_common::tokio::net::TcpListener::bind(SocketAddr::new(
        IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        0,
    ))
    .await
    {
        Ok(l) => l,
        Err(e) => {
            log::debug!("candidates: cannot listen: {}", e);
            return None;
        }
    };
    let port = match listener.local_addr() {
        Ok(a) => a.port(),
        Err(_) => return None,
    };
    let secret = hbb_common::sodiumoxide::randombytes::randombytes(SECRET_LEN);
    let candidates: Vec<hbb_common::bytes::Bytes> = ips
        .iter()
        .map(|ip| AddrMangle::encode(SocketAddr::new(IpAddr::V4(*ip), port)).into())
        .collect();
    // Same port number for KCP (P1-b). UDP and TCP ports are separate
    // namespaces, so this is almost always free; if not, TCP alone it is.
    let udp = if kcp_enabled() {
        match hbb_common::tokio::net::UdpSocket::bind(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            port,
        ))
        .await
        {
            Ok(u) => Some(u),
            Err(e) => {
                log::debug!("candidates: no UDP on port {}: {}", port, e);
                None
            }
        }
    } else {
        None
    };
    log::info!(
        "candidates: listening on port {} ({}) for {:?}",
        port,
        if udp.is_some() { "TCP+KCP" } else { "TCP" },
        ips
    );
    let deadline =
        hbb_common::tokio::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
    if let Some(udp) = udp {
        hbb_common::tokio::spawn(kcp_accept_once(
            udp,
            deadline,
            secret.clone(),
            on_session.clone(),
        ));
    }
    let task_secret = secret.clone();
    hbb_common::tokio::spawn(async move {
        loop {
            let accepted = hbb_common::tokio::time::timeout_at(deadline, listener.accept()).await;
            let (stream, addr) = match accepted {
                Ok(Ok(x)) => x,
                Ok(Err(e)) => {
                    log::debug!("candidates: accept failed: {}", e);
                    continue;
                }
                Err(_) => {
                    log::debug!("candidates: nobody came on port {}", port);
                    return;
                }
            };
            stream.set_nodelay(true).ok();
            clamp_mss(&stream);
            let local = stream.local_addr().unwrap_or(addr);
            let mut s = hbb_common::Stream::from(stream, local);
            match s.next_timeout(PREAMBLE_TIMEOUT_MS).await {
                Some(Ok(frame)) if preamble_ok(&frame, &task_secret) => {
                    log::info!(
                        "candidates: {} connected via private address {}",
                        addr,
                        local
                    );
                    // One session per offer: close the port now, not when the
                    // (possibly hours-long) session ends.
                    drop(listener);
                    on_session(s, addr).await;
                    return;
                }
                _ => {
                    log::warn!(
                        "candidates: dropped a connection from {} without a valid preamble",
                        addr
                    );
                }
            }
        }
    });
    Some(Offer {
        candidates,
        secret: secret.into(),
    })
}

/// Controlled side, P1-b: the first datagram on the candidate's UDP port
/// fixes the peer (the socket is connected to it), then a KCP session is
/// accepted and must present the preamble like a TCP candidate. One attempt
/// per offer: a stranger who gets in first only makes the controller fall
/// back to TCP.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
async fn kcp_accept_once<F, Fut>(
    udp: hbb_common::tokio::net::UdpSocket,
    deadline: hbb_common::tokio::time::Instant,
    secret: Vec<u8>,
    on_session: F,
) where
    F: Fn(hbb_common::Stream, SocketAddr) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let mut buf = vec![0u8; 1500];
    let (n, from) =
        match hbb_common::tokio::time::timeout_at(deadline, udp.recv_from(&mut buf)).await {
            Ok(Ok(x)) => x,
            _ => return,
        };
    if n < 8 {
        log::warn!("candidates: dropped a short datagram from {}", from);
        return;
    }
    if let Err(e) = udp.connect(from).await {
        log::debug!("candidates: KCP connect to {} failed: {}", from, e);
        return;
    }
    let left = deadline
        .saturating_duration_since(hbb_common::tokio::time::Instant::now())
        .max(std::time::Duration::from_millis(PREAMBLE_TIMEOUT_MS));
    let (kcp, mut s) = match crate::kcp_stream::KcpStream::accept_fast(
        std::sync::Arc::new(udp),
        left,
        &buf[..n],
        crate::kcp_stream::FastKcpOpts::from_config(),
    )
    .await
    {
        Ok(x) => x,
        Err(e) => {
            log::debug!("candidates: KCP accept from {} failed: {}", from, e);
            return;
        }
    };
    match s.next_timeout(PREAMBLE_TIMEOUT_MS).await {
        Some(Ok(frame)) if preamble_ok(&frame, &secret) => {
            log::info!("candidates: {} connected over KCP (UDP)", from);
            on_session(s, from).await;
            // The KCP endpoint (and its UDP pump) lives as long as the session.
            drop(kcp);
        }
        _ => log::warn!(
            "candidates: dropped a KCP session from {} without a valid preamble",
            from
        ),
    }
}

/// How long a finished relay waits for a still-running private candidate.
pub const PREFER_GRACE_MS: u64 = 500;

/// Controller side: prefer a private path over the relay. Plain
/// "first to succeed" let the relay win whenever it happened to be quicker to
/// set up (93 test: relay ready in 6-11 ms, the candidate a few ms later, so it
/// was cancelled), giving the relay's worse path for the whole session.
/// - a candidate succeeds first: use it;
/// - the others (relay, IPv6) succeed first: wait up to `grace` for a
///   candidate, use it if it comes, else keep the relay;
/// - all candidates fail: the others decide, as before.
pub async fn prefer_candidates<'a, T, E>(
    candidates: Vec<hbb_common::futures::future::BoxFuture<'a, Result<T, E>>>,
    others: Vec<hbb_common::futures::future::BoxFuture<'a, Result<T, E>>>,
    grace: std::time::Duration,
) -> Result<T, E>
where
    T: Send + 'a,
    E: Send + 'a,
{
    use hbb_common::futures::future::select_ok;
    if candidates.is_empty() {
        return select_ok(others).await.map(|x| x.0);
    }
    if others.is_empty() {
        return select_ok(candidates).await.map(|x| x.0);
    }
    let mut c = select_ok(candidates);
    let mut o = select_ok(others);
    hbb_common::tokio::select! {
        r = &mut c => match r {
            Ok((v, _)) => Ok(v),
            Err(_) => o.await.map(|x| x.0),
        },
        r = &mut o => match r {
            Ok((v, _)) => match hbb_common::tokio::time::timeout(grace, &mut c).await {
                Ok(Ok((cv, _))) => {
                    log::info!("candidates: preferred path arrived within {:?}", grace);
                    Ok(cv)
                }
                _ => Ok(v),
            },
            Err(_) => c.await.map(|x| x.0),
        },
    }
}

/// 1.9 P1-e: probe shape for `choose_path`. 160 x 1000 B, 2.5 ms apart:
/// about 3.2 Mbit/s for 0.4 s, close to a real session's video rate. The P1-d
/// probe (40 packets over 0.2 s) measured the idle path: the 100 test's VPN
/// probed clean (0/40) and then congested as soon as video started.
const PROBE_COUNT: u32 = 160;
const PROBE_SIZE: usize = 1000;
const PROBE_GAP_US: u64 = 2500;
/// The relay must beat the private path's loss by this much to win on loss.
const RELAY_MARGIN: f32 = 0.05;
/// ... and may not be lossier than this to win on latency or queueing.
const LOSS_SLACK: f32 = 0.01;
/// Latency rule: the relay end to end at most half the private round trip,
/// and at least this much shorter.
const RTT_GAIN_MS: u32 = 20;
/// Queueing rule: the private path's queueing under load exceeds the
/// relay's by this much, and is at least QUEUE_BAD_MS.
const QUEUE_MARGIN_MS: u32 = 50;
const QUEUE_BAD_MS: u32 = 80;
/// 1.9 P1-f: a routed private path (VPN: no candidate on our own subnet)
/// loses to a relay whose end-to-end round trip is at most this much longer.
/// The 101 test: the VPN probed 8 ms and clean against a 9 ms relay, was kept,
/// and fell over within 20 s of 4K video; the relay had held 4K all along.
const ROUTED_NEAR_MS: u32 = 15;

pub type Conn = (
    hbb_common::Stream,
    Option<crate::kcp_stream::KcpStream>,
    &'static str,
);

/// `fast-path-prefer`: `auto` (measure, the default), `relay`, `private`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PathPrefer {
    Auto,
    Relay,
    Private,
}

pub fn path_prefer() -> PathPrefer {
    match hbb_common::config::Config::get_option("fast-path-prefer").trim() {
        "relay" => PathPrefer::Relay,
        "private" => PathPrefer::Private,
        _ => PathPrefer::Auto,
    }
}

async fn probe_conn(c: &Conn) -> Option<crate::kcp_stream::ProbeStats> {
    c.1.as_ref()?
        .probe(
            PROBE_COUNT,
            PROBE_SIZE,
            std::time::Duration::from_micros(PROBE_GAP_US),
        )
        .await
}

fn fmt_probe(p: &Option<crate::kcp_stream::ProbeStats>, relayed: bool) -> String {
    match p {
        Some(p) => {
            let mut s = format!(
                "loss {:.1}% ({}/{}), rtt min {} / p50 {} / p90 {} ms, queueing {} ms",
                p.loss() * 100.0,
                p.sent - p.received,
                p.sent,
                p.rtt_min_ms,
                p.rtt_p50_ms,
                p.rtt_p90_ms,
                p.queueing_ms()
            );
            if relayed {
                match p.peer_leg_ms {
                    Some(f) => {
                        s += &format!(", far leg {} ms, end to end {} ms", f, p.rtt_p50_ms + f)
                    }
                    None => s += ", far leg unknown",
                }
            }
            s
        }
        None => "not measurable".to_owned(),
    }
}

/// Why the relay wins, or None to keep the private path. Unknown counts as
/// "keep the private path" (the 1.9 P0-1 behaviour).
fn relay_wins(
    cand: &Option<crate::kcp_stream::ProbeStats>,
    relay: &Option<crate::kcp_stream::ProbeStats>,
    routed: bool,
) -> Option<&'static str> {
    let (Some(c), Some(r)) = (cand, relay) else {
        return None;
    };
    if r.received == 0 {
        return None;
    }
    if r.loss() + RELAY_MARGIN <= c.loss() {
        return Some("lower loss");
    }
    if r.loss() > c.loss() + LOSS_SLACK {
        return None;
    }
    if let Some(e2e) = r.end_to_end_ms(true) {
        let p = c.rtt_p50_ms;
        if e2e * 2 <= p && p >= e2e + RTT_GAIN_MS {
            return Some("shorter round trip");
        }
        if routed && e2e <= p + ROUTED_NEAR_MS {
            return Some("routed private path, relay about as fast");
        }
    }
    let (cq, rq) = (c.queueing_ms(), r.queueing_ms());
    if cq >= QUEUE_BAD_MS && cq >= rq + QUEUE_MARGIN_MS {
        return Some("less queueing under load");
    }
    None
}

/// Controller side, 1.9 P1-d / P1-e: like `prefer_candidates`, but when both
/// a private KCP path ("LAN-UDP") and a relay KCP path ("Relay-UDP") come up,
/// measure them under load, side by side, and take the better one:
///
/// - the relay wins on loss if it loses RELAY_MARGIN less;
/// - otherwise, if it is not lossier, on a round trip end to end (its leg
///   plus the far leg FastRDServer 1.9.2 reports) at most half the private
///   one, or on clearly less queueing under the probe's load;
/// - if the private path is routed (`routed`: none of the candidates is on
///   one of our subnets, so it is a VPN), the relay also wins when it is
///   not lossier and at most ROUTED_NEAR_MS slower end to end (1.9 P1-f);
/// - TCP paths cannot be probed and keep the old preference.
///
/// The 99 and 100 tests showed why: a test VPN went through a 51 ms detour
/// and congested under video, while the relay path was 7 ms to the relay
/// and held 4K.
///
/// `fast-path-prefer=relay|private` skips the measurement.
pub async fn choose_path<'a>(
    candidates: Vec<hbb_common::futures::future::BoxFuture<'a, hbb_common::ResultType<Conn>>>,
    others: Vec<hbb_common::futures::future::BoxFuture<'a, hbb_common::ResultType<Conn>>>,
    grace: std::time::Duration,
    routed: bool,
) -> hbb_common::ResultType<Conn> {
    use hbb_common::futures::{future::select_ok, FutureExt};
    use hbb_common::tokio::time::timeout;
    if candidates.is_empty() {
        return select_ok(others).await.map(|x| x.0);
    }
    if others.is_empty() {
        return select_ok(candidates).await.map(|x| x.0);
    }
    let prefer = path_prefer();
    if prefer == PathPrefer::Private {
        log::info!("path: fast-path-prefer=private");
        return prefer_candidates(candidates, others, grace).await;
    }
    let mut c = select_ok(candidates).boxed();
    let mut o = select_ok(others).boxed();
    if prefer == PathPrefer::Relay {
        log::info!("path: fast-path-prefer=relay");
        return match o.await {
            Ok((ov, _)) => Ok(ov),
            Err(_) => c.await.map(|x| x.0),
        };
    }
    let probeable = |c: &Conn| c.2 == "LAN-UDP" || c.2 == "Relay-UDP";
    let (cv, ov) = hbb_common::tokio::select! {
        r = &mut c => match r {
            Ok((cv, _)) => {
                if !probeable(&cv) {
                    return Ok(cv);
                }
                match timeout(grace, &mut o).await {
                    Ok(Ok((ov, _))) => (cv, ov),
                    _ => {
                        log::info!("path: private path {}, no relay within {:?}", cv.2, grace);
                        return Ok(cv);
                    }
                }
            }
            Err(_) => return o.await.map(|x| x.0),
        },
        r = &mut o => match r {
            Ok((ov, _)) => match timeout(grace, &mut c).await {
                Ok(Ok((cv, _))) => (cv, ov),
                _ => return Ok(ov),
            },
            Err(_) => return c.await.map(|x| x.0),
        },
    };
    if !probeable(&cv) || !probeable(&ov) {
        log::info!("candidates: preferred path arrived within {:?}", grace);
        return Ok(cv);
    }
    let (pc, pr) = hbb_common::futures::future::join(probe_conn(&cv), probe_conn(&ov)).await;
    Ok(decide(cv, pc, ov, pr, routed))
}

fn decide(
    cv: Conn,
    pc: Option<crate::kcp_stream::ProbeStats>,
    ov: Conn,
    pr: Option<crate::kcp_stream::ProbeStats>,
    routed: bool,
) -> Conn {
    let why = relay_wins(&pc, &pr, routed);
    log::info!(
        "path: private {}{} ({}) vs {} ({}): taking {}{}",
        cv.2,
        if routed { " routed" } else { "" },
        fmt_probe(&pc, false),
        ov.2,
        fmt_probe(&pr, true),
        if why.is_some() { ov.2 } else { cv.2 },
        why.map(|w| format!(" ({})", w)).unwrap_or_default()
    );
    if why.is_some() {
        ov
    } else {
        cv
    }
}

/// Controller side: connect to one candidate and present the preamble.
pub async fn connect(
    addr: SocketAddr,
    secret: Vec<u8>,
) -> hbb_common::ResultType<hbb_common::Stream> {
    let socket = hbb_common::tokio::net::TcpSocket::new_v4()?;
    let stream = hbb_common::tokio::time::timeout(
        std::time::Duration::from_millis(CONNECT_TIMEOUT_MS),
        socket.connect(addr),
    )
    .await
    .map_err(|_| hbb_common::anyhow::anyhow!("candidate {} timed out", addr))??;
    stream.set_nodelay(true).ok();
    clamp_mss(&stream);
    let local = stream.local_addr()?;
    let mut s = hbb_common::Stream::from(stream, local);
    s.send_raw(preamble(&secret)).await?;
    log::info!("candidates: connected to private address {}", addr);
    Ok(s)
}

/// Controller side, P1-b: KCP over UDP to one candidate, then the preamble.
pub async fn connect_kcp(
    addr: SocketAddr,
    secret: Vec<u8>,
) -> hbb_common::ResultType<(hbb_common::Stream, crate::kcp_stream::KcpStream)> {
    let udp = hbb_common::tokio::net::UdpSocket::bind(SocketAddr::new(
        IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        0,
    ))
    .await?;
    udp.connect(addr).await?;
    // 1.9 P1-d: kcp-sys sends a SYN once; on the lossy VPN of the 99 test
    // one lost SYN or SYN-ACK failed the whole KCP path. Three tries of
    // 400 ms each fit in the same budget as the single 1.5 s one.
    let (kcp, mut s) = crate::kcp_stream::KcpStream::connect_fast_data(
        std::sync::Arc::new(udp),
        std::time::Duration::from_millis(CONNECT_TIMEOUT_MS / 4),
        3,
        crate::kcp_stream::FastKcpOpts::from_config(),
        hbb_common::bytes::Bytes::new(),
    )
    .await?;
    s.send_raw(preamble(&secret)).await?;
    log::info!("candidates: connected to private address {} over KCP", addr);
    Ok((s, kcp))
}

/// Controller side: the best path to one candidate. KCP and TCP race; KCP
/// wins outright, or within `KCP_GRACE_MS` of TCP connecting first.
/// Returns the stream, the KCP endpoint to keep alive, and the path type
/// ("LAN-UDP" or "LAN").
pub async fn connect_best(
    addr: SocketAddr,
    secret: Vec<u8>,
) -> hbb_common::ResultType<(
    hbb_common::Stream,
    Option<crate::kcp_stream::KcpStream>,
    &'static str,
)> {
    use hbb_common::futures::FutureExt;
    let tcp_secret = secret.clone();
    let tcp = async move { connect(addr, tcp_secret).await.map(|s| (s, None, "LAN")) }.boxed();
    if !kcp_enabled() {
        return tcp.await;
    }
    let kcp = async move {
        connect_kcp(addr, secret)
            .await
            .map(|(s, k)| (s, Some(k), "LAN-UDP"))
    }
    .boxed();
    prefer_candidates(
        vec![kcp],
        vec![tcp],
        std::time::Duration::from_millis(KCP_GRACE_MS),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[allow(unused_imports)]
    use hbb_common::tokio;

    #[test]
    fn private_ranges() {
        for s in [
            "10.0.0.1",
            "172.16.5.4",
            "172.31.255.1",
            "192.168.1.10",
            "100.64.0.1",
            "100.127.255.254",
        ] {
            assert!(is_private_candidate(s.parse().unwrap()), "{s}");
        }
        for s in [
            "8.8.8.8",
            "172.32.0.1",
            "100.128.0.1",
            "127.0.0.1",
            "169.254.1.1",
            "0.0.0.0",
            "::1",
            "fd00::1",
        ] {
            assert!(!is_private_candidate(s.parse().unwrap()), "{s}");
        }
    }

    #[test]
    fn path_decision() {
        use crate::kcp_stream::ProbeStats;
        let st = |sent: u32, received: u32, min: u32, p50: u32, p90: u32, far: Option<u32>| {
            Some(ProbeStats {
                sent,
                received,
                rtt_min_ms: min,
                rtt_p50_ms: p50,
                rtt_p90_ms: p90,
                rtt_max_ms: p90 + 5,
                peer_leg_ms: far,
            })
        };
        let clean = |p50| st(160, 160, p50 - 2, p50, p50 + 5, None);
        let relay = |p50, far| st(160, 160, p50 - 1, p50, p50 + 3, far);
        // The 100 test: VPN 51 ms vs relay 7 ms + far leg 2 ms: relay.
        assert_eq!(
            relay_wins(&clean(51), &relay(7, Some(2)), false),
            Some("shorter round trip")
        );
        // Far leg unknown (old relay): no latency rule; clean private stays.
        assert_eq!(relay_wins(&clean(51), &relay(7, None), false), None);
        // Relay end to end not under half: stay (a real LAN beats any relay).
        assert_eq!(relay_wins(&clean(30), &relay(10, Some(10)), false), None);
        assert_eq!(relay_wins(&clean(2), &relay(7, Some(2)), false), None);
        // Under half but gaining less than RTT_GAIN_MS: stay.
        assert_eq!(relay_wins(&clean(30), &relay(8, Some(4)), false), None);
        // Lossy private path, clean relay: relay (the 99 test).
        assert_eq!(
            relay_wins(&st(160, 140, 49, 51, 60, None), &relay(40, Some(30)), false),
            Some("lower loss")
        );
        // Relay lossier than the private path: stay, whatever its latency.
        assert_eq!(
            relay_wins(&clean(51), &st(160, 150, 6, 7, 9, Some(2)), false),
            None
        );
        // Private path that queues under load: relay.
        assert_eq!(
            relay_wins(
                &st(160, 160, 45, 90, 180, None),
                &relay(40, Some(30)),
                false
            ),
            Some("less queueing under load")
        );
        // Mild queueing: stay.
        assert_eq!(
            relay_wins(
                &st(160, 160, 45, 60, 100, None),
                &relay(40, Some(30)),
                false
            ),
            None
        );
        // Unknown on either side, or a relay that answered nothing: stay.
        assert_eq!(relay_wins(&None, &relay(7, Some(2)), false), None);
        assert_eq!(relay_wins(&clean(51), &None, false), None);
        assert_eq!(
            relay_wins(
                &st(160, 100, 49, 51, 60, None),
                &st(160, 0, 0, 0, 0, None),
                false
            ),
            None
        );
        // 1.9 P1-f, the 101 test: a routed VPN at 8 ms vs relay 7 + 2 ms: relay.
        assert_eq!(
            relay_wins(&clean(8), &relay(7, Some(2)), true),
            Some("routed private path, relay about as fast")
        );
        // ... but not on a real LAN, and not when the relay is clearly slower.
        assert_eq!(relay_wins(&clean(8), &relay(7, Some(2)), false), None);
        assert_eq!(relay_wins(&clean(8), &relay(20, Some(10)), true), None);
        // ... nor with the far leg unknown, nor with a lossier relay.
        assert_eq!(relay_wins(&clean(8), &relay(7, None), true), None);
        assert_eq!(
            relay_wins(&clean(8), &st(160, 150, 6, 7, 9, Some(2)), true),
            None
        );
    }

    #[test]
    fn subnet_check() {
        let ip = |s: &str| s.parse::<Ipv4Addr>().unwrap();
        assert!(same_subnet(ip("192.168.1.10"), 24, ip("192.168.1.7")));
        assert!(!same_subnet(ip("192.168.1.10"), 24, ip("192.168.2.20")));
        assert!(same_subnet(ip("10.0.0.5"), 16, ip("10.0.200.1")));
        // Point-to-point tunnels, /0 and our own address are never neighbours.
        assert!(!same_subnet(ip("10.0.0.5"), 32, ip("10.0.0.5")));
        assert!(!same_subnet(ip("10.0.0.5"), 0, ip("10.1.1.1")));
        assert!(!same_subnet(ip("192.168.1.10"), 24, ip("192.168.1.10")));
        assert!(!on_link("8.8.8.8".parse().unwrap()));
        assert!(!on_link("fd00::1".parse().unwrap()));
    }

    #[test]
    fn overload_memory() {
        let peer: IpAddr = "203.0.113.77".parse().unwrap();
        let other: IpAddr = "203.0.113.78".parse().unwrap();
        assert!(!avoiding(peer));
        // A downscale with no routed session watching changes nothing.
        on_capture_downscale([90001]);
        assert!(!avoiding(peer));
        track_routed(90001, peer);
        on_capture_downscale([90001, 90002]);
        assert!(avoiding(peer));
        assert!(!avoiding(other));
        untrack_routed(90001);
        AVOID.lock().unwrap().remove(&peer);
        assert!(!avoiding(peer));
    }

    #[test]
    fn fast_avoid_marks_survive_parsing() {
        let now = 2_000_000_000u64;
        let v = format!(
            "203.0.113.7={},198.51.100.9={},bad,10.0.0.1=x,2001:db8::1={}",
            now - 3600,
            now - AVOID_FOR.as_secs() - 1,
            now - 10
        );
        let got = parse_avoid(&v, now);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0], ("203.0.113.7".parse().unwrap(), 3600));
        assert_eq!(got[1], ("2001:db8::1".parse().unwrap(), 10));
        // A mark from the future (clock moved back) is dropped, not kept forever.
        assert!(parse_avoid(&format!("203.0.113.7={}", now + 5), now).is_empty());
    }

    #[test]
    fn preamble_check() {
        let secret = vec![9u8; SECRET_LEN];
        let p = preamble(&secret);
        assert_eq!(p.len(), 20);
        assert!(preamble_ok(&p, &secret));
        let mut bad = p.clone();
        bad[19] ^= 1;
        assert!(!preamble_ok(&bad, &secret));
        assert!(!preamble_ok(&p[..19], &secret));
        assert!(!preamble_ok(b"GET / HTTP/1.1\r\n\r\n12", &secret));
        assert!(!preamble_ok(&p, &[9u8; 8]));
    }

    #[test]
    fn response_filtering() {
        let enc =
            |s: &str| -> hbb_common::bytes::Bytes { AddrMangle::encode(s.parse().unwrap()).into() };
        let got = from_response(
            &[
                enc("192.168.1.10:5000"),
                enc("8.8.8.8:5000"),
                enc("10.1.1.1:0"),
                enc("100.100.0.1:5000"),
            ],
            &[1u8; SECRET_LEN],
        );
        assert_eq!(
            got,
            vec![
                "192.168.1.10:5000".parse().unwrap(),
                "100.100.0.1:5000".parse::<SocketAddr>().unwrap()
            ]
        );
        assert!(from_response(&[enc("192.168.1.1:5000")], &[1u8; 4]).is_empty());
    }

    /// End to end on this machine's own private address: a wrong secret is
    /// dropped, the right one becomes the session, and the listener is gone
    /// afterwards.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    #[hbb_common::tokio::test]
    async fn listener_requires_the_secret() {
        hbb_common::sodiumoxide::init().ok();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let Some(o) = offer_with(5000, move |mut s, addr| {
            let tx = tx.clone();
            async move {
                let first = s
                    .next_timeout(1000)
                    .await
                    .and_then(|r| r.ok())
                    .map(|b| b.to_vec());
                let _ = tx.send((addr, first));
            }
        })
        .await
        else {
            eprintln!("no private address on this machine; skipped");
            return;
        };
        let target = AddrMangle::decode(&o.candidates[0]);
        assert!(is_private_candidate(target.ip()));
        // Wrong secret: no session.
        let mut bad = connect(target, vec![0u8; SECRET_LEN]).await.unwrap();
        let _ = bad.send_raw(b"hello".to_vec()).await;
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(500), rx.recv())
                .await
                .is_err()
        );
        // Right secret: the session gets the stream, positioned after the preamble.
        let mut good = connect(target, o.secret.to_vec()).await.unwrap();
        good.send_raw(b"first frame".to_vec()).await.unwrap();
        let (_, first) = tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.as_deref(), Some(&b"first frame"[..]));
        // One session per offer: the port is closed now.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(connect(target, o.secret.to_vec()).await.is_err());
    }

    /// P1-b end to end on this machine's private address: KCP is preferred
    /// over TCP to the same candidate, carries the session past the preamble,
    /// and a wrong secret over KCP gets nothing.
    #[hbb_common::tokio::test]
    async fn kcp_candidate_end_to_end() {
        hbb_common::sodiumoxide::init().ok();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let Some(o) = offer_with(5000, move |mut s, addr| {
            let tx = tx.clone();
            async move {
                let first = s
                    .next_timeout(1500)
                    .await
                    .and_then(|r| r.ok())
                    .map(|b| b.to_vec());
                let _ = tx.send((addr, first));
            }
        })
        .await
        else {
            eprintln!("no private address on this machine; skipped");
            return;
        };
        let target = AddrMangle::decode(&o.candidates[0]);
        let (mut s, kcp, typ) = connect_best(target, o.secret.to_vec()).await.unwrap();
        assert_eq!(typ, "LAN-UDP");
        assert!(kcp.is_some());
        s.send_raw(b"over kcp".to_vec()).await.unwrap();
        // The TCP attempt may also have reached the listener (and then been
        // dropped by the controller); the KCP session is the one with data.
        let mut got = false;
        for _ in 0..2 {
            match tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv()).await {
                Ok(Some((_, Some(f)))) if f == b"over kcp" => {
                    got = true;
                    break;
                }
                Ok(Some(_)) => continue,
                _ => break,
            }
        }
        assert!(got, "KCP session did not deliver the first frame");
        drop(kcp);
        // A second offer, wrong secret over KCP: no session.
        let (tx2, mut rx2) = tokio::sync::mpsc::unbounded_channel();
        let o2 = offer_with(3000, move |_s, addr| {
            let tx2 = tx2.clone();
            async move {
                let _ = tx2.send(addr);
            }
        })
        .await
        .unwrap();
        let t2 = AddrMangle::decode(&o2.candidates[0]);
        let (_bad, _k) = connect_kcp(t2, vec![0u8; SECRET_LEN]).await.unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(800), rx2.recv())
                .await
                .is_err()
        );
    }

    /// P1-b under loss (run by hand: `cargo test --lib kcp_under_loss --
    /// --ignored --nocapture`). A UDP relay drops `FRD_LOSS` % (default 15)
    /// in each direction and delays 20 ms one way, roughly the test VPN path
    /// of the 95 test. 30 fps x 12 KB frames (~2.9 Mbps) for 6 s; each frame
    /// is acknowledged by the receiver; prints the send -> ack latency.
    #[hbb_common::tokio::test]
    #[ignore]
    async fn kcp_under_loss() {
        use hbb_common::tokio::net::UdpSocket;
        use std::sync::Arc;
        let loss: f64 = std::env::var("FRD_LOSS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(15.0)
            / 100.0;
        let mut opts = crate::kcp_stream::FastKcpOpts::default();
        if let Some(k) = std::env::var("FRD_FEC").ok().and_then(|v| v.parse().ok()) {
            opts.fec_k = k;
        }
        if let Some(r) = std::env::var("FRD_RESEND")
            .ok()
            .and_then(|v| v.parse().ok())
        {
            opts.resend = r;
        }
        let lo = |p| SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), p);
        let server = UdpSocket::bind(lo(0)).await.unwrap();
        let relay = Arc::new(UdpSocket::bind(lo(0)).await.unwrap());
        let client = UdpSocket::bind(lo(0)).await.unwrap();
        let (server_addr, relay_addr, client_addr) = (
            server.local_addr().unwrap(),
            relay.local_addr().unwrap(),
            client.local_addr().unwrap(),
        );
        client.connect(relay_addr).await.unwrap();
        // Relay: client <-> server, random loss, 20 ms delay each way.
        {
            let relay = relay.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 2000];
                let mut seed: u64 = 0x9E3779B97F4A7C15;
                loop {
                    let Ok((n, from)) = relay.recv_from(&mut buf).await else {
                        break;
                    };
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    if (seed % 10_000) as f64 / 10_000.0 < loss {
                        continue;
                    }
                    let to = if from == client_addr {
                        server_addr
                    } else {
                        client_addr
                    };
                    let data = buf[..n].to_vec();
                    let r = relay.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                        let _ = r.send_to(&data, to).await;
                    });
                }
            });
        }
        let srv = tokio::spawn(async move {
            let mut buf = vec![0u8; 1500];
            let (n, from) = server.recv_from(&mut buf).await.unwrap();
            server.connect(from).await.unwrap();
            let (k, mut s) = crate::kcp_stream::KcpStream::accept_fast(
                Arc::new(server),
                std::time::Duration::from_secs(5),
                &buf[..n],
                opts,
            )
            .await
            .unwrap();
            // Ack every frame with its 8-byte sequence number.
            while let Some(Ok(f)) = s.next_timeout(3000).await {
                if s.send_raw(f[..8].to_vec()).await.is_err() {
                    break;
                }
            }
            drop(k);
        });
        let (k, mut c) = crate::kcp_stream::KcpStream::connect_fast(
            Arc::new(client),
            std::time::Duration::from_secs(5),
            opts,
        )
        .await
        .unwrap();
        let frames = 180u64;
        let sent: Arc<std::sync::Mutex<Vec<std::time::Instant>>> = Default::default();
        let mut lat = Vec::new();
        let start = std::time::Instant::now();
        let mut next = 0u64;
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(33));
        while lat.len() < frames as usize && start.elapsed() < std::time::Duration::from_secs(20) {
            tokio::select! {
                _ = tick.tick(), if next < frames => {
                    let mut f = next.to_be_bytes().to_vec();
                    f.resize(12_000, 0x5a);
                    sent.lock().unwrap().push(std::time::Instant::now());
                    c.send_raw(f).await.unwrap();
                    next += 1;
                }
                r = c.next_timeout(100) => {
                    if let Some(Ok(a)) = r {
                        let seq = u64::from_be_bytes(a[..8].try_into().unwrap()) as usize;
                        lat.push(sent.lock().unwrap()[seq].elapsed().as_millis() as u64);
                    }
                }
            }
        }
        let wall = start.elapsed();
        lat.sort_unstable();
        let pct = |p: f64| lat[((lat.len() as f64 - 1.0) * p) as usize];
        eprintln!(
            "KCP fec_k={} resend={}, {:.0}% loss each way, 40 ms RTT: {}/{} frames acked in {:?}; latency p50 {} ms, p90 {} ms, p99 {} ms, max {} ms; goodput {:.2} Mbps",
            opts.fec_k,
            opts.resend,
            loss * 100.0,
            lat.len(),
            frames,
            wall,
            pct(0.5),
            pct(0.9),
            pct(0.99),
            lat[lat.len() - 1],
            lat.len() as f64 * 12_000.0 * 8.0 / 1e6 / wall.as_secs_f64()
        );
        assert_eq!(lat.len(), frames as usize);
        drop(k);
        srv.abort();
    }

    fn delayed(
        ms: u64,
        v: Result<&'static str, &'static str>,
    ) -> hbb_common::futures::future::BoxFuture<'static, Result<&'static str, &'static str>> {
        Box::pin(async move {
            tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
            v
        })
    }

    #[hbb_common::tokio::test]
    async fn private_path_is_preferred() {
        let g = std::time::Duration::from_millis(300);
        // Relay ready first, candidate shortly after: the candidate wins.
        assert_eq!(
            prefer_candidates(
                vec![delayed(60, Ok("lan"))],
                vec![delayed(10, Ok("relay"))],
                g
            )
            .await,
            Ok("lan")
        );
        // Candidate first.
        assert_eq!(
            prefer_candidates(
                vec![delayed(5, Ok("lan"))],
                vec![delayed(50, Ok("relay"))],
                g
            )
            .await,
            Ok("lan")
        );
        // Candidate fails: the relay.
        assert_eq!(
            prefer_candidates(
                vec![delayed(5, Err("x"))],
                vec![delayed(50, Ok("relay"))],
                g
            )
            .await,
            Ok("relay")
        );
        // Candidate too slow: the relay, after the grace only.
        let t = std::time::Instant::now();
        assert_eq!(
            prefer_candidates(
                vec![delayed(2000, Ok("lan"))],
                vec![delayed(10, Ok("relay"))],
                g
            )
            .await,
            Ok("relay")
        );
        let el = t.elapsed();
        assert!(
            el >= std::time::Duration::from_millis(300)
                && el < std::time::Duration::from_millis(600),
            "{el:?}"
        );
        // Relay fails: the candidate decides.
        assert_eq!(
            prefer_candidates(vec![delayed(80, Ok("lan"))], vec![delayed(5, Err("r"))], g).await,
            Ok("lan")
        );
        // No candidates: unchanged behaviour.
        assert_eq!(
            prefer_candidates(vec![], vec![delayed(5, Ok("relay"))], g).await,
            Ok("relay")
        );
    }

    #[cfg(unix)]
    #[hbb_common::tokio::test]
    async fn mss_is_clamped_after_connect() {
        use std::os::unix::io::AsRawFd;
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a = l.local_addr().unwrap();
        let c = tokio::net::TcpStream::connect(a).await.unwrap();
        clamp_mss(&c);
        let mut v: hbb_common::libc::c_int = 0;
        let mut len = std::mem::size_of::<hbb_common::libc::c_int>() as hbb_common::libc::socklen_t;
        let r = unsafe {
            hbb_common::libc::getsockopt(
                c.as_raw_fd(),
                hbb_common::libc::IPPROTO_TCP,
                hbb_common::libc::TCP_MAXSEG,
                &mut v as *mut _ as *mut hbb_common::libc::c_void,
                &mut len,
            )
        };
        assert_eq!(r, 0);
        assert!(v as u32 <= DEFAULT_MSS, "mss {} not clamped", v);
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    #[test]
    fn local_addresses_are_private() {
        for ip in local_private_v4() {
            assert!(is_private_candidate(IpAddr::V4(ip)));
        }
    }
}
