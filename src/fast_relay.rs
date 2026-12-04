//! FastRustDesk 1.9 (P1-c): relay legs over KCP/UDP.
//!
//! FastRDServer 1.9.1 also listens for KCP on the relay's port number (UDP).
//! Both sides of a relayed session -- the controller in `Client::create_relay`
//! and the controlled side in `server::create_relay_connection_` -- open their
//! leg with `connect_best`: a TCP connect and a KCP handshake start together,
//! and KCP is used when its handshake succeeds within `KCP_BUDGET_MS`.
//!
//! Nothing is sent on either transport before that choice: `RequestRelay` on
//! both would register the uuid twice and pair the side with itself. The TCP
//! connection that loses is closed without having sent a byte, which the relay
//! drops at once.
//!
//! A relay that does not answer over UDP (older server, UDP blocked) is
//! remembered for `FORGET_AFTER`, so it costs the wait once, not on every
//! connection. The wait itself is at most `KCP_BUDGET_MS` minus however long
//! TCP takes to connect.
//!
//! Options (either side): `fast-relay-kcp=N` turns it off;
//! `fast-relay-kcp-fec=<k>` (0..=16, default 0 = off) adds one XOR parity
//! datagram per k on this leg. The relay mirrors whatever the client asks for.

use crate::kcp_stream::{FastKcpOpts, KcpStream};
use hbb_common::{
    bytes::Bytes,
    config::Config,
    log,
    tokio::{self, net::UdpSocket},
    ResultType, Stream,
};
use std::{
    collections::HashMap,
    future::Future,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// The relay's hello, carried in the KCP SYN: `FRR1 || fec_k`.
const HELLO: &[u8; 4] = b"FRR1";
const SYN_TIMEOUT_MS: u64 = 250;
const SYN_ATTEMPTS: u32 = 2;
/// Upper bound of the KCP attempt (SYN_ATTEMPTS x SYN_TIMEOUT_MS).
pub const KCP_BUDGET_MS: u64 = SYN_TIMEOUT_MS * SYN_ATTEMPTS as u64;
const FORGET_AFTER: Duration = Duration::from_secs(600);

lazy_static::lazy_static! {
    /// Relay target -> when its UDP side last failed to answer.
    static ref NO_UDP: Mutex<HashMap<String, Instant>> = Default::default();
}

pub fn enabled() -> bool {
    Config::get_option("fast-relay-kcp") != "N"
}

fn fec_k() -> u8 {
    Config::get_option("fast-relay-kcp-fec")
        .trim()
        .parse::<u8>()
        .map(|k| k.min(16))
        .unwrap_or(0)
}

fn remembered_failure(target: &str) -> bool {
    let mut m = NO_UDP.lock().unwrap();
    m.retain(|_, t| t.elapsed() < FORGET_AFTER);
    m.contains_key(target)
}

fn remember_failure(target: &str) {
    NO_UDP
        .lock()
        .unwrap()
        .insert(target.to_owned(), Instant::now());
}

/// KCP leg to the relay at `target` ("host:port"). IPv4 only; the relay's
/// UDP side does not listen on IPv6.
pub async fn connect_kcp(target: &str) -> ResultType<(Stream, KcpStream, u8)> {
    connect_kcp_with(target, fec_k()).await
}

async fn connect_kcp_with(target: &str, k: u8) -> ResultType<(Stream, KcpStream, u8)> {
    let addr: SocketAddr = tokio::net::lookup_host(target)
        .await?
        .find(|a| a.is_ipv4())
        .ok_or_else(|| hbb_common::anyhow::anyhow!("no IPv4 address for {}", target))?;
    let udp = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)).await?;
    udp.connect(addr).await?;
    let opts = FastKcpOpts {
        fec_k: k,
        ..Default::default()
    };
    let mut hello = HELLO.to_vec();
    hello.push(k);
    let (kcp, stream) = KcpStream::connect_fast_data(
        Arc::new(udp),
        Duration::from_millis(SYN_TIMEOUT_MS),
        SYN_ATTEMPTS,
        opts,
        Bytes::from(hello),
    )
    .await?;
    Ok((stream, kcp, k))
}

/// The leg to the relay: KCP if the relay answers over UDP in time, else the
/// TCP connection `tcp` makes. Returns the stream, the KCP endpoint to keep
/// alive for the session, and the path type ("Relay-UDP" or "Relay").
/// The caller sends `RequestRelay` on the returned stream.
pub async fn connect_best<F>(
    target: &str,
    tcp: F,
) -> ResultType<(Stream, Option<KcpStream>, &'static str)>
where
    F: Future<Output = ResultType<Stream>> + Send,
{
    use hbb_common::futures::{future::Either, FutureExt};
    if !enabled()
        || hbb_common::config::use_ws()
        || Config::is_proxy()
        || remembered_failure(target)
    {
        return tcp.await.map(|s| (s, None, "Relay"));
    }
    let tm = Instant::now();
    let kcp = connect_kcp(target).boxed();
    let tcp = tcp.boxed();
    let kcp_won = |r: (Stream, KcpStream, u8)| {
        log::info!(
            "relay leg to {} over KCP (UDP), fec {}, in {:?}",
            target,
            r.2,
            tm.elapsed()
        );
        Ok((r.0, Some(r.1), "Relay-UDP"))
    };
    match hbb_common::futures::future::select(kcp, tcp).await {
        Either::Left((Ok(r), _tcp)) => kcp_won(r),
        Either::Left((Err(e), tcp)) => {
            log::info!(
                "relay {} did not answer over UDP ({}), using TCP",
                target,
                e
            );
            remember_failure(target);
            tcp.await.map(|s| (s, None, "Relay"))
        }
        Either::Right((tcp_res, kcp)) => match kcp.await {
            Ok(r) => kcp_won(r),
            Err(e) => {
                log::info!(
                    "relay {} did not answer over UDP ({}), using TCP",
                    target,
                    e
                );
                remember_failure(target);
                tcp_res.map(|s| (s, None, "Relay"))
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbb_common::rendezvous_proto::{RendezvousMessage, RequestRelay};

    fn request(uuid: &str) -> RendezvousMessage {
        let mut m = RendezvousMessage::new();
        m.set_request_relay(RequestRelay {
            uuid: uuid.to_owned(),
            ..Default::default()
        });
        m
    }

    /// Lossy, delayed UDP hop in front of `upstream`; returns its address.
    async fn lossy_hop(upstream: SocketAddr, loss: f64, delay_ms: u64) -> SocketAddr {
        let front = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        // Not 127.0.0.1: the upstream may be a real relay off this machine.
        let back = Arc::new(UdpSocket::bind("0.0.0.0:0").await.unwrap());
        back.connect(upstream).await.unwrap();
        let addr = front.local_addr().unwrap();
        let client: Arc<Mutex<Option<SocketAddr>>> = Default::default();
        let drop_it = move |seed: &mut u64| {
            *seed ^= *seed << 13;
            *seed ^= *seed >> 7;
            *seed ^= *seed << 17;
            (*seed % 10_000) as f64 / 10_000.0 < loss
        };
        {
            let (front, back, client) = (front.clone(), back.clone(), client.clone());
            tokio::spawn(async move {
                let mut buf = vec![0u8; 2048];
                let mut seed: u64 = 0x9E3779B97F4A7C15;
                while let Ok((n, from)) = front.recv_from(&mut buf).await {
                    *client.lock().unwrap() = Some(from);
                    if drop_it(&mut seed) {
                        continue;
                    }
                    let (d, b) = (buf[..n].to_vec(), back.clone());
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                        let _ = b.send(&d).await;
                    });
                }
            });
        }
        tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            let mut seed: u64 = 0x2545F4914F6CDD1D;
            while let Ok(n) = back.recv(&mut buf).await {
                if drop_it(&mut seed) {
                    continue;
                }
                let Some(to) = *client.lock().unwrap() else {
                    continue;
                };
                let (d, f) = (buf[..n].to_vec(), front.clone());
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    let _ = f.send_to(&d, to).await;
                });
            }
        });
        addr
    }

    /// Against a real FastRDRelay (1.9.1) on `FRD_RELAY` (host:port, started
    /// without a key). The sending leg goes through a lossy hop
    /// (`FRD_LOSS` % each way, 20 ms each way); the receiving leg is a clean
    /// KCP leg. 30 frames/s x 12 KB; prints send -> ack latency.
    /// `FRD_FEC=<k>` turns FEC on for both legs. (Never via Config::set_option:
    /// that writes the real config of the app installed on this machine.)
    #[tokio::test]
    #[ignore]
    async fn relay_kcp_under_loss() {
        let relay: SocketAddr = std::env::var("FRD_RELAY")
            .expect("FRD_RELAY")
            .parse()
            .unwrap();
        let loss: f64 = std::env::var("FRD_LOSS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(15.0)
            / 100.0;
        let k: u8 = std::env::var("FRD_FEC")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let hop = lossy_hop(relay, loss, 20).await;
        let uuid = format!("bench-{}", std::process::id());
        let (mut a, ka, fa) = connect_kcp_with(&hop.to_string(), k).await.unwrap();
        a.send(&request(&uuid)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        let (mut b, kb, _) = connect_kcp_with(&relay.to_string(), k).await.unwrap();
        b.send(&request(&uuid)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let rx = tokio::spawn(async move {
            while let Some(Ok(f)) = b.next_timeout(3000).await {
                if b.send_raw(f[..8].to_vec()).await.is_err() {
                    break;
                }
            }
            drop(kb);
        });
        let frames = 180u64;
        let mut sent = Vec::new();
        let mut lat = Vec::new();
        let start = Instant::now();
        let mut next = 0u64;
        let mut tick = tokio::time::interval(Duration::from_millis(33));
        while lat.len() < frames as usize && start.elapsed() < Duration::from_secs(25) {
            tokio::select! {
                _ = tick.tick(), if next < frames => {
                    let mut f = next.to_be_bytes().to_vec();
                    f.resize(12_000, 0x5a);
                    sent.push(Instant::now());
                    a.send_raw(f).await.unwrap();
                    next += 1;
                }
                r = a.next_timeout(100) => {
                    if let Some(Ok(x)) = r {
                        let seq = u64::from_be_bytes(x[..8].try_into().unwrap()) as usize;
                        lat.push(sent[seq].elapsed().as_millis() as u64);
                    }
                }
            }
        }
        let wall = start.elapsed();
        lat.sort_unstable();
        let pct = |p: f64| lat[((lat.len() as f64 - 1.0) * p) as usize];
        eprintln!(
            "relay KCP fec_k={}, {:.0}% loss each way on one leg, +40 ms RTT: {}/{} acked in {:?}; p50 {} ms, p90 {} ms, p99 {} ms, max {} ms; goodput {:.2} Mbps",
            fa, loss * 100.0, lat.len(), frames, wall, pct(0.5), pct(0.9), pct(0.99), lat[lat.len() - 1],
            lat.len() as f64 * 12_000.0 * 8.0 / 1e6 / wall.as_secs_f64()
        );
        assert_eq!(lat.len(), frames as usize);
        drop(ka);
        rx.abort();
    }

    #[tokio::test]
    async fn silent_relay_falls_back_to_tcp_and_is_remembered() {
        // A UDP socket that never answers stands in for an old relay; TCP to
        // the same port number succeeds.
        let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = udp.local_addr().unwrap().port();
        let tcp_l = tokio::net::TcpListener::bind(("127.0.0.1", port))
            .await
            .unwrap();
        tokio::spawn(async move {
            let _keep = tcp_l.accept().await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let target = format!("127.0.0.1:{}", port);
        let t = Instant::now();
        let (_s, kcp, typ) = connect_best(&target, async {
            hbb_common::socket_client::connect_tcp(format!("127.0.0.1:{}", port), 3_000).await
        })
        .await
        .unwrap();
        assert_eq!(typ, "Relay");
        assert!(kcp.is_none());
        assert!(t.elapsed() < Duration::from_millis(KCP_BUDGET_MS + 400));
        assert!(remembered_failure(&target));
        drop(udp);
    }
}

#[cfg(test)]
mod probe_relay_tests {
    use super::*;

    /// A KCP leg to the relay at `FRD_RELAY` (host:port) answers the P1-d
    /// path probe (FastRDServer 1.9.1's kcp-sys endpoint replies to PINGs).
    #[tokio::test]
    #[ignore]
    async fn relay_answers_probe() {
        let relay = std::env::var("FRD_RELAY").expect("FRD_RELAY");
        let (_s, kcp, _) = connect_kcp_with(&relay, 0).await.unwrap();
        let p = kcp
            .probe(40, 1000, Duration::from_millis(5))
            .await
            .expect("probe answered");
        eprintln!(
            "relay {} probe: {:?}, loss {:.1}%",
            relay,
            p,
            p.loss() * 100.0
        );
        assert!(p.received > 0);
    }
}
