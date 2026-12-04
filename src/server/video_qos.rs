use super::*;
use scrap::codec::{Quality, BR_BALANCED, BR_BEST, BR_SPEED};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/*
FPS adjust:
a. new user connected =>set to INIT_FPS
b. TestDelay receive => update user's fps according to network delay
    When network delay < DELAY_THRESHOLD_150MS, set minimum fps according to image quality, and increase fps;
    When network delay >= DELAY_THRESHOLD_150MS, set minimum fps according to image quality, and decrease fps;
c. second timeout / TestDelay receive => update real fps to the minimum fps from all users

ratio adjust:
a. user set image quality => update to the maximum ratio of the latest quality
b. 3 seconds timeout => update ratio according to network delay
    When network delay < DELAY_THRESHOLD_150MS, increase ratio, max 150kbps;
    When network delay >= DELAY_THRESHOLD_150MS, decrease ratio;

adjust between FPS and ratio:
    When network delay < DELAY_THRESHOLD_150MS, fps is always higher than the minimum fps, and ratio is increasing;
    When network delay >= DELAY_THRESHOLD_150MS, fps is always lower than the minimum fps, and ratio is decreasing;

delay:
    use delay minus RTT as the actual network delay
*/

// Constants
pub const FPS: u32 = 30;
pub const MIN_FPS: u32 = 1;
pub const MAX_FPS: u32 = 120;
pub const INIT_FPS: u32 = 15;

// Bitrate ratio constants for different quality levels
const BR_MAX: f32 = 40.0; // 2000 * 2 / 100
const BR_MIN: f32 = 0.2;
const BR_MIN_HIGH_RESOLUTION: f32 = 0.1; // For high resolution, BR_MIN is still too high, so we set a lower limit
const MAX_BR_MULTIPLE: f32 = 1.0;

const HISTORY_DELAY_LEN: usize = 2;
const ADJUST_RATIO_INTERVAL: usize = 3; // Adjust quality ratio every 3 seconds
const DYNAMIC_SCREEN_THRESHOLD: usize = 2; // Allow increase quality ratio if encode more than 2 times in one second
const DELAY_THRESHOLD_150MS: u32 = 150; // 150ms is the threshold for good network condition

#[derive(Default, Debug, Clone)]
struct UserDelay {
    response_delayed: bool,
    delay_history: VecDeque<u32>,
    fps: Option<u32>,
    rtt_calculator: RttCalculator,
    quick_increase_fps_count: usize,
    increase_fps_count: usize,
}

impl UserDelay {
    fn add_delay(&mut self, delay: u32) {
        self.rtt_calculator.update(delay);
        if self.delay_history.len() > HISTORY_DELAY_LEN {
            self.delay_history.pop_front();
        }
        self.delay_history.push_back(delay);
    }

    // Average delay minus RTT
    fn avg_delay(&self) -> u32 {
        let len = self.delay_history.len();
        if len > 0 {
            let avg_delay = self.delay_history.iter().sum::<u32>() / len as u32;

            // If RTT is available, subtract it from average delay to get actual network latency
            if let Some(rtt) = self.rtt_calculator.get_rtt() {
                if avg_delay > rtt {
                    avg_delay - rtt
                } else {
                    avg_delay
                }
            } else {
                avg_delay
            }
        } else {
            DELAY_THRESHOLD_150MS
        }
    }
}

// User session data structure
#[derive(Default, Debug, Clone)]
struct UserData {
    auto_adjust_fps: Option<u32>, // reserve for compatibility
    custom_fps: Option<u32>,
    quality: Option<(i64, Quality)>, // (time, quality)
    delay: UserDelay,
    record: bool,
}

#[derive(Default, Debug, Clone)]
struct DisplayData {
    send_counter: usize, // Number of times encode during period
    support_changing_quality: bool,
}

// Main QoS controller structure
pub struct VideoQoS {
    fps: u32,
    ratio: f32,
    users: HashMap<i32, UserData>,
    displays: HashMap<String, DisplayData>,
    bitrate_store: u32,
    adjust_ratio_instant: Instant,
    abr_config: bool,
    new_user_instant: Instant,
    // LOCAL FORK (fast.6): see `LinkState`.
    link: LinkState,
    // LOCAL FORK (1.9 P1-g): see `Headroom`.
    headroom: Headroom,
    // LOCAL FORK (1.9 b107): connections that asked to keep the capture
    // resolution. Kept apart from `users`: the option can arrive first.
    keep_res: std::collections::HashSet<i32>,
    // LOCAL FORK (1.9 b108): physical size of each viewer's window area for
    // the display, when it shows the display smaller than native.
    view_size: HashMap<i32, (u32, u32)>,
}

// LOCAL FORK (1.9 P1-g): quality-tier headroom. Each tier caps the ABR ratio
// at its own value (Low 0.5 = 3.3 Mbit/s at 4K, Balanced 0.67 = 4.1); on the
// 101/102 tests that cap, not the link, made fast drags drop frames: the
// pacer held 10-60% of captures while the link measured 12-24 Mbit/s. When
// the link has clearly more room, let the ratio climb to HEADROOM_MULTIPLE x
// the tier (never past Best), quickly; drop back to the tier the moment the
// link is cut, gets a cap, or the room shrinks.
// `fast-quality-headroom = N` turns it off.
const HEADROOM_MULTIPLE: f32 = 2.0;
/// Enter: the highest capacity measured over HEADROOM_PEAK_WINDOW at least
/// this many times the tier's bitrate. Capacity is measured from what is
/// sent, so it reads low on a quiet screen; the 103 test entered at 13.9
/// Mbit/s and left one second later at 1.5 when the screen paused.
const HEADROOM_ENTER_X: f32 = 3.0;
const HEADROOM_PEAK_WINDOW: Duration = Duration::from_secs(30);
/// Leave on capacity only after HEADROOM_MIN_ON, and only once capacity has
/// stayed under this many times the current bitrate for HEADROOM_LOW_FOR
/// while the sender was actually using most of that bitrate.
const HEADROOM_STAY_X: f32 = 1.5;
const HEADROOM_MIN_ON: Duration = Duration::from_secs(15);
const HEADROOM_LOW_FOR: Duration = Duration::from_secs(10);
const HEADROOM_BUSY: f32 = 0.8;
/// No cut for this long before entering; a cut inside it (or a link cap)
/// ends headroom at once. Cuts, not single slow acks: `last_congested` is
/// refreshed by any one ack over floor + 80 ms, and in the 104 test a few
/// large drag frames did that every few seconds with no queue at all (no
/// cut in 3 minutes, latency median 60 ms), so headroom never came on.
const HEADROOM_CALM: Duration = Duration::from_secs(10);
/// Climb per ABR step (3 s) while in headroom: 2x in about 12 s.
const HEADROOM_STEP: f32 = 1.2;

/// One link tick's view, for `Headroom::step`.
struct HeadroomTick {
    now: Instant,
    last_cut: Option<Instant>,
    cap_kbps: Option<u32>,
    capacity_kbps: Option<u32>,
    goodput_kbps: Option<u32>,
    /// The encoder's current bitrate.
    bitrate: u32,
    /// What it would be at the quality tier's own ratio.
    tier_bitrate: u32,
}

#[derive(Default)]
struct Headroom {
    on_since: Option<Instant>,
    low_since: Option<Instant>,
    peaks: VecDeque<(Instant, u32)>,
}

impl Headroom {
    fn on(&self) -> bool {
        self.on_since.is_some()
    }

    /// Advance one tick; returns the new state.
    fn step(&mut self, t: &HeadroomTick) -> bool {
        if let Some(c) = t.capacity_kbps {
            self.peaks.push_back((t.now, c));
        }
        while matches!(self.peaks.front(), Some((at, _)) if t.now.duration_since(*at) > HEADROOM_PEAK_WINDOW) {
            self.peaks.pop_front();
        }
        let calm = match t.last_cut {
            Some(c) => t.now.duration_since(c) >= HEADROOM_CALM,
            None => true,
        };
        if !calm || t.cap_kbps.is_some() || t.bitrate == 0 || t.tier_bitrate == 0 {
            self.on_since = None;
            self.low_since = None;
            return false;
        }
        let peak = self.peaks.iter().map(|x| x.1).max();
        let Some(since) = self.on_since else {
            if matches!(peak, Some(p) if p as f32 >= t.tier_bitrate as f32 * HEADROOM_ENTER_X) {
                self.on_since = Some(t.now);
                self.low_since = None;
                return true;
            }
            return false;
        };
        let busy = matches!(t.goodput_kbps, Some(g) if g as f32 >= t.bitrate as f32 * HEADROOM_BUSY);
        let low = busy && !matches!(t.capacity_kbps, Some(c) if c as f32 >= t.bitrate as f32 * HEADROOM_STAY_X);
        if !low {
            self.low_since = None;
            return true;
        }
        let low_since = *self.low_since.get_or_insert(t.now);
        if t.now.duration_since(since) >= HEADROOM_MIN_ON && t.now.duration_since(low_since) >= HEADROOM_LOW_FOR {
            self.on_since = None;
            self.low_since = None;
            return false;
        }
        true
    }
}

// LOCAL FORK (fast.6): link-capacity-aware bitrate cap (P1-b) and capture
// downscale (P1-c). Fed by VideoFrameController in video_service.rs, and only
// for connections that acknowledge frames (`video_ack_required`); without acks
// the host cannot see past its own socket and none of this engages.
//
// Since 1.9 (P1-a) the cap is driven per ack by queueing delay and measured
// goodput; see the comment above QUEUE_MIN_MS. It never ratchets down on a
// quiet screen, because a quiet screen builds no queue.
//
// The back-to-back capacity estimate below is now only logged: bursts of acks
// after a TCP retransmission inflate it, so it must not size the cap.
// Capacity is estimated from back-to-back frames: when frame i was sent before
// frame i-1 was acknowledged, ack_i - ack_{i-1} is at least frame i's transmit
// time at the bottleneck, so bytes_i / (ack_i - ack_{i-1}) never overestimates
// the link. A windowed max of those samples (second-highest, to shed a single
// outlier) converges on capacity from below -- the same idea as BBR's delivery
// rate filter.
/// How far back rate and latency samples are kept.
const LINK_WINDOW: Duration = Duration::from_secs(10);
/// How often the cap may be raised (cuts happen per ack).
const LINK_EVAL_INTERVAL: Duration = Duration::from_secs(1);
/// Minimum time between capture-scale changes: each one restarts the video
/// service and costs a keyframe.
const SCALE_DWELL: Duration = Duration::from_secs(20);
/// Margin the cap must clear before stepping back up to a larger scale.
const SCALE_HYSTERESIS: f32 = 1.3;
// Capture scale steps and the capacity (kbps, for a 1920x1080 display; scaled
// by pixel count for others) below which each smaller step is chosen.
const SCALE_STEPS: [(f32, u32); 2] = [(0.667, 2500), (0.5, 900)];
/// 1.9 b108: on a short link the frame rate goes down first, rung by rung, and
/// only at the last rung does the capture get smaller (user's rule after the
/// 107 test: fewer frames give each frame more bits, so text stays sharp).
/// Rung 0 means no limit.
const FPS_LADDER: [u32; 5] = [30, 20, 15, 10, 5];
/// Minimum time between two steps down the ladder.
const FPS_DOWN_DWELL: Duration = Duration::from_secs(4);
/// A step up needs this long without pressure, and this long since the last
/// change; the capture must be back at full size first.
const FPS_UP_CALM: Duration = Duration::from_secs(15);
const FPS_UP_DWELL: Duration = Duration::from_secs(10);
/// Congestion or starvation this recent counts as pressure.
const PRESSURE_RECENT: Duration = Duration::from_secs(3);
/// Time at the last rung before the capture may be made smaller.
const SCALE_AFTER_FPS: Duration = Duration::from_secs(10);
/// Capture scale steps, largest first (thresholds in SCALE_STEPS).
const SCALE_LADDER: [f32; 3] = [1.0, 0.667, 0.5];
/// Never encode fewer lines than this (after the viewer-size scale).
const SCALE_MIN_LINES: f32 = 360.0;
/// 1.9 b108: a viewer whose window shows the display smaller gets it encoded
/// at that size (`fast_view_size`); never below this many lines.
const VIEW_MIN_LINES: f32 = 240.0;
/// 1.9 b107: stepping back up to a larger capture needs evidence that the link
/// carries it: the best goodput or back-to-back capacity seen over this window
/// must clear the step's threshold x SCALE_HYSTERESIS. Before, a lifted cap
/// alone allowed it, and on the mobile link the scale flapped 6 times in 11 min.
const UPSCALE_EVIDENCE_WINDOW: Duration = Duration::from_secs(30);

// LOCAL FORK (1.9 P1-a‴): going back up to a larger capture scale needs a
// calm spell (no congestion) of `upscale_backoff`. An upscale followed by a
// cut within UPSCALE_FAIL_WINDOW doubles it, up to UPSCALE_BACKOFF_MAX; an
// upscale that holds for UPSCALE_HELD resets it. In the 98 test the cap was
// lifted at 2x the *downscaled* bitrate, the scale went straight back to 4K
// and congested again: four switches in 90 s, each a service restart.
const UPSCALE_BACKOFF_MIN: Duration = Duration::from_secs(30);
const UPSCALE_BACKOFF_MAX: Duration = Duration::from_secs(600);
const UPSCALE_FAIL_WINDOW: Duration = Duration::from_secs(30);
const UPSCALE_HELD: Duration = Duration::from_secs(120);

// LOCAL FORK (1.9 P1-a): per-frame congestion response. The fast.6 cap only
// engaged after a 10 s latency median crossed a threshold, and sized itself
// from the peak back-to-back rate, which a lossy TCP path inflates (acks
// arrive in bursts after a retransmission). On a 40 ms path with ~10 % loss
// that meant 0.7 s queues and the bitrate swinging between 310 and 3333 kbps.
// Now: a frame whose send -> ack latency exceeds floor + max(QUEUE_MIN_MS,
// floor / 2) three times in a row is congestion; the cap is cut at once to
// CUT_FACTOR x the goodput actually delivered over the last GOODPUT_WINDOW,
// at most once per max(CUT_HOLD, 2 x floor). Recovery is multiplicative
// (x INCREASE_FACTOR per second, at least INCREASE_MIN_KBPS) after
// CALM_BEFORE_INCREASE without congestion.
/// Queueing (latency above the floor) that counts as congestion, at least.
const QUEUE_MIN_MS: u32 = 80;
/// Consecutive congested acks needed before a cut.
const CONGEST_STREAK: u32 = 3;
/// Minimum time between cuts (or twice the latency floor, if longer): the
/// encoder needs a frame or two to act on the previous one.
const CUT_HOLD: Duration = Duration::from_millis(500);
/// Goodput is measured over this much ack history.
const GOODPUT_WINDOW: Duration = Duration::from_secs(2);
/// New cap as a fraction of measured goodput, so the queue drains.
const CUT_FACTOR: f32 = 0.85;
const INCREASE_FACTOR: f32 = 1.08;
const INCREASE_MIN_KBPS: u32 = 50;
const CALM_BEFORE_INCREASE: Duration = Duration::from_secs(2);
/// While congestion is this recent, acknowledging connections get one frame
/// in flight instead of `fast-video-inflight`, halving the standing queue.
const TIGHT_INFLIGHT_FOR: Duration = Duration::from_secs(2);
/// How long a peer's settled cap is remembered for its next session.
const LINK_MEMORY_TTL: Duration = Duration::from_secs(30 * 60);
/// The cap never goes below this: at 4K the encoder's own floor is ~310
/// kbps, and a lower cap only pinned it there (95 test).
const CAP_MIN_KBPS: u32 = 300;
/// A congested run counts as capacity-limited only if its goodput is below
/// this fraction of what we were sending. Higher goodput means the link
/// delivered everything, late: a loss/retransmission stall, not a queue.
/// In the 95 test, cuts fired with goodput 674-905 kbps against a 100-150
/// kbps cap.
const STALL_GOODPUT_RATIO: f32 = 0.9;
/// 1.9 b107: starved link. The queueing rule above never fires on a lossy
/// mobile path: latency stays near its (high) floor while the sender waits on
/// acks. When the sender is blocked at least STARVED_BLOCKED of the time and
/// delivers under STARVED_RATIO of what it sends, for STARVED_TICKS seconds in
/// a row, the cap goes to STARVED_HEADROOM x goodput (laptop-on-mobile test: bitrate
/// 1188 kbps, goodput 25-110 kbps, blocked 0.57-0.92, no cut).
const STARVED_BLOCKED: f32 = 0.8;
const STARVED_RATIO: f32 = 0.3;
const STARVED_TICKS: u32 = 3;
const STARVED_HEADROOM: f32 = 1.2;

lazy_static::lazy_static! {
    /// Peer address -> (when, cap kbps) of its last congestion cut; used as
    /// the starting cap of that peer's next session (see `link_peer`).
    static ref LINK_MEMORY: std::sync::Mutex<HashMap<String, (Instant, u32)>> = Default::default();
}

/// What the host has learned about the path to its viewers from frame acks
/// (only fast.5+ clients send them), and the decisions derived from it.
/// One instance per process, shared across connections: the cap protects the
/// common bottleneck, i.e. the host's uplink or the relay.
#[derive(Debug, Clone)]
struct LinkState {
    rate_samples: VecDeque<(Instant, u32)>,    // kbps
    latency_samples: VecDeque<(Instant, u32)>, // ms, send -> ack
    min_latency: Option<(Instant, u32)>,
    blocked: Duration,
    period_start: Instant,
    cap_kbps: Option<u32>,
    /// (ack time, encoded bytes, send time) for goodput and offered load.
    acked: VecDeque<(Instant, u32, Instant)>,
    congest_streak: u32,
    last_congested: Option<Instant>,
    last_cut: Option<Instant>,
    last_increase: Instant,
    /// Remote address of the only viewer, for LINK_MEMORY.
    peer: Option<String>,
    /// Current capture scale (1.0 = native) and when it last changed.
    scale: f32,
    scale_changed: Instant,
    /// Calm needed before a larger capture scale, and the last step up.
    upscale_backoff: Duration,
    last_upscale: Option<Instant>,
    /// 1.9 b107: consecutive starved evaluations (see STARVED_BLOCKED).
    starved_ticks: u32,
    /// 1.9 b107: per evaluation, the larger of goodput and capacity, for
    /// UPSCALE_EVIDENCE_WINDOW.
    evidence: VecDeque<(Instant, u32)>,
    /// 1.9 b108: last congestion or starvation (cut or not), the frame-rate
    /// rung (index into FPS_LADDER, 0 = no limit), when it last changed, and
    /// since when it has been at the last rung.
    last_pressure: Option<Instant>,
    fps_rung: usize,
    fps_changed: Instant,
    bottom_since: Option<Instant>,
}

impl Default for LinkState {
    fn default() -> Self {
        Self {
            rate_samples: Default::default(),
            latency_samples: Default::default(),
            min_latency: None,
            blocked: Duration::ZERO,
            period_start: Instant::now(),
            cap_kbps: None,
            acked: Default::default(),
            congest_streak: 0,
            last_congested: None,
            last_cut: None,
            last_increase: Instant::now(),
            peer: None,
            scale: 1.0,
            scale_changed: Instant::now(),
            upscale_backoff: UPSCALE_BACKOFF_MIN,
            last_upscale: None,
            starved_ticks: 0,
            evidence: Default::default(),
            last_pressure: None,
            fps_rung: 0,
            fps_changed: Instant::now(),
            bottom_since: None,
        }
    }
}

impl LinkState {
    /// Drop samples older than `LINK_WINDOW`.
    fn prune(&mut self) {
        self.prune_at(Instant::now());
    }

    fn prune_at(&mut self, now: Instant) {
        while matches!(self.acked.front(), Some((t, _, _)) if now.duration_since(*t) > GOODPUT_WINDOW)
        {
            self.acked.pop_front();
        }
        while matches!(self.rate_samples.front(), Some((t, _)) if now.duration_since(*t) > LINK_WINDOW)
        {
            self.rate_samples.pop_front();
        }
        while matches!(self.latency_samples.front(), Some((t, _)) if now.duration_since(*t) > LINK_WINDOW)
        {
            self.latency_samples.pop_front();
        }
        // The latency floor is kept for 3 windows, so one bad stretch does not
        // erase the memory of what an uncongested frame costs.
        if matches!(self.min_latency, Some((t, _)) if now.duration_since(t) > LINK_WINDOW * 3) {
            // Fall back to the window's own minimum rather than forgetting the
            // floor: under sustained queueing no sample would ever restore it,
            // and without a floor congestion could not be detected at all.
            self.min_latency = self
                .latency_samples
                .iter()
                .min_by_key(|x| x.1)
                .map(|x| (now, x.1));
        }
    }

    /// Latency above which an ack counts as congested.
    fn congestion_threshold(&self) -> Option<u32> {
        self.min_latency
            .map(|(_, f)| f + QUEUE_MIN_MS.max(f / 2))
    }

    /// Delivered goodput over GOODPUT_WINDOW: bytes acked after the first ack
    /// in the window, over the time since it. `None` until the window spans
    /// 300 ms with at least 3 acks.
    fn goodput_kbps(&self) -> Option<u32> {
        self.goodput_over(self.acked.len())
    }

    /// Goodput over the last `n` acks (at least 3, spanning 300 ms): the
    /// bytes of all but the oldest, over the time since the oldest.
    fn goodput_over(&self, n: usize) -> Option<u32> {
        let n = n.min(self.acked.len());
        if n < 3 {
            return None;
        }
        let first = self.acked[self.acked.len() - n].0;
        let last = self.acked.back()?.0;
        let span = last.duration_since(first);
        if span < Duration::from_millis(300) {
            return None;
        }
        let bytes: u64 = self.acked.iter().rev().take(n - 1).map(|x| x.1 as u64).sum();
        Some((bytes as f64 * 8.0 / 1000.0 / span.as_secs_f64()) as u32)
    }

    /// Delivered vs. offered over the congested run itself: the newest `n`
    /// acked frames, the first of them only as the time origin (1.9 P1-a'').
    ///
    /// - delivered: their bytes over the span of their *ack* times;
    /// - offered: the larger of their bytes over the span of their *send*
    ///   times (a queue spreads acks out more than sends; a stall that catches
    ///   up bunches acks closer than sends) and their mean size at the
    ///   configured frame rate (when the in-flight limit paces sends by acks,
    ///   the two spans are equal, but full-size frames show the demand).
    ///
    /// Quiet screen: small frames, both low. `None` if the run is too short.
    fn run_rates(&self, n: usize, fps: u32) -> Option<(u32, u32)> {
        let n = n.min(self.acked.len());
        if n < 3 {
            return None;
        }
        let run: Vec<&(Instant, u32, Instant)> = self.acked.iter().skip(self.acked.len() - n).collect();
        let bytes: u64 = run[1..].iter().map(|x| x.1 as u64).sum();
        let kbps = |span: Duration| {
            (bytes as f64 * 8.0 / 1000.0 / span.max(Duration::from_millis(10)).as_secs_f64()) as u32
        };
        let ack_span = run[n - 1].0.saturating_duration_since(run[0].0);
        let send_span = run[n - 1].2.saturating_duration_since(run[0].2);
        let by_size = (bytes as f64 / (n - 1) as f64 * 8.0 / 1000.0 * fps.max(1) as f64) as u32;
        Some((kbps(ack_span), kbps(send_span).max(by_size)))
    }

    /// One acknowledged frame of `bytes`, `latency_ms` after it was sent.
    /// Returns `Some((old, new))` when this ack triggered a cut.
    fn on_ack(
        &mut self,
        now: Instant,
        bytes: u32,
        latency_ms: u32,
        bitrate: u32,
        fps: u32,
    ) -> Option<(Option<u32>, u32)> {
        let sent = now
            .checked_sub(Duration::from_millis(latency_ms as u64))
            .unwrap_or(now);
        self.acked.push_back((now, bytes, sent));
        self.latency_samples.push_back((now, latency_ms));
        match self.min_latency {
            Some((_, m)) if m <= latency_ms => {}
            _ => self.min_latency = Some((now, latency_ms)),
        }
        self.prune_at(now);
        match self.congestion_threshold() {
            Some(th) if latency_ms > th => {
                self.congest_streak += 1;
                self.last_congested = Some(now);
            }
            _ => self.congest_streak = 0,
        }
        if self.congest_streak < CONGEST_STREAK {
            return None;
        }
        let floor = self.min_latency.map(|x| x.1).unwrap_or(0);
        let hold = CUT_HOLD.max(Duration::from_millis(2 * floor as u64));
        if matches!(self.last_cut, Some(t) if now.duration_since(t) < hold) {
            return None;
        }
        // Measure over the congested run only (plus the ack before it, as the
        // time origin): while a queue stands, acks leave at the link's rate.
        // The whole window would mix in the faster acks from before the link
        // degraded and overestimate it.
        let goodput = self
            .goodput_over(self.congest_streak as usize + 1)
            .or_else(|| self.goodput_kbps())?;
        let current = self
            .cap_kbps
            .unwrap_or(if bitrate > 0 { bitrate } else { u32::MAX });
        // 1.9 P1-a'': compare with what was actually sent in the same run, not
        // with the target bitrate. On a quiet screen little is sent, so the
        // target-based rule read "goodput far below target" as a queue and
        // cut to the floor on a single latency spike (97 test, 20:35:39).
        let sending = match (self.cap_kbps, bitrate) {
            (Some(c), b) if b > 0 => c.min(b),
            (Some(c), _) => c,
            (None, b) => b,
        };
        let Some((delivered, mut offered)) = self.run_rates(self.congest_streak as usize, fps) else {
            return None;
        };
        if sending > 0 {
            // Never more than the encoder is asked for: frames still sized
            // for a higher rate right after a cut must not cause another.
            offered = offered.min(sending);
        }
        if offered < CAP_MIN_KBPS {
            // Too little sent to say anything about the link.
            self.congest_streak = 0;
            return None;
        }
        if delivered as f32 >= offered as f32 * STALL_GOODPUT_RATIO {
            // Stall, not a queue: what we sent got through at the rate we
            // sent it. Cutting would not shorten anything; it would only
            // lower quality.
            self.congest_streak = 0;
            return None;
        }
        // 1.9 b108: real congestion, whether or not the cap can go lower.
        self.last_pressure = Some(now);
        let new = ((current.min(goodput) as f32 * CUT_FACTOR) as u32).max(CAP_MIN_KBPS);
        if matches!(self.cap_kbps, Some(c) if new >= c) {
            return None;
        }
        let old = self.cap_kbps;
        self.cap_kbps = Some(new);
        self.last_cut = Some(now);
        self.note_cut(now);
        self.congest_streak = 0;
        Some((old, new))
    }

    /// A cut at `now`: if it came soon after a step up, that step up failed.
    fn note_cut(&mut self, now: Instant) {
        if matches!(self.last_upscale, Some(t) if now.duration_since(t) < UPSCALE_FAIL_WINDOW) {
            self.upscale_backoff = (self.upscale_backoff * 2).min(UPSCALE_BACKOFF_MAX);
            self.last_upscale = None;
        }
    }

    /// Whether a step up to a larger capture scale is allowed at `now`.
    fn upscale_allowed(&mut self, now: Instant) -> bool {
        if matches!(self.last_upscale, Some(t) if now.duration_since(t) >= UPSCALE_HELD) {
            // The last step up held: start afresh.
            self.upscale_backoff = UPSCALE_BACKOFF_MIN;
            self.last_upscale = None;
        }
        match self.last_congested {
            Some(t) => now.duration_since(t) >= self.upscale_backoff,
            None => true,
        }
    }

    /// Once a second: raise the cap after a calm spell, and lift it once it
    /// is twice the encoder's bitrate. Returns true when the cap changed.
    fn on_tick(&mut self, now: Instant, bitrate: u32) -> bool {
        self.prune_at(now);
        let Some(c) = self.cap_kbps else {
            return false;
        };
        let calm = |t: Option<Instant>| match t {
            Some(t) => now.duration_since(t) >= CALM_BEFORE_INCREASE,
            None => true,
        };
        if !calm(self.last_congested)
            || !calm(self.last_cut)
            || now.duration_since(self.last_increase) < Duration::from_secs(1)
        {
            return false;
        }
        self.last_increase = now;
        let raised = ((c as f32 * INCREASE_FACTOR) as u32).max(c + INCREASE_MIN_KBPS);
        self.cap_kbps = if bitrate > 0 && raised > bitrate.saturating_mul(2) {
            None
        } else {
            Some(raised)
        };
        true
    }

    /// 1.9 b107: once per evaluation, with the share of time the sender was
    /// blocked and the bitrate asked of the encoder. Returns `Some((old, new))`
    /// when a starved link cut the cap.
    fn on_starved_tick(&mut self, now: Instant, blocked: f32, bitrate: u32) -> Option<(Option<u32>, u32)> {
        let goodput = self.goodput_kbps();
        let sending = match (self.cap_kbps, bitrate) {
            (Some(c), b) if b > 0 => c.min(b),
            (Some(c), _) => c,
            (None, b) => b,
        };
        let starved = match goodput {
            Some(g) => {
                blocked >= STARVED_BLOCKED
                    && sending >= CAP_MIN_KBPS
                    && (g as f32) < sending as f32 * STARVED_RATIO
            }
            None => false,
        };
        if !starved {
            self.starved_ticks = 0;
            return None;
        }
        self.starved_ticks += 1;
        if self.starved_ticks < STARVED_TICKS {
            return None;
        }
        self.starved_ticks = 0;
        self.last_pressure = Some(now);
        let new = ((goodput? as f32 * STARVED_HEADROOM) as u32).max(CAP_MIN_KBPS);
        if matches!(self.cap_kbps, Some(c) if new >= c) {
            return None;
        }
        let old = self.cap_kbps;
        self.cap_kbps = Some(new);
        self.last_cut = Some(now);
        self.last_congested = Some(now);
        self.note_cut(now);
        Some((old, new))
    }

    /// 1.9 b107: record this evaluation's evidence of what the link carries.
    fn note_evidence(&mut self, now: Instant) {
        let v = self.goodput_kbps().unwrap_or(0).max(self.capacity_kbps().unwrap_or(0));
        self.evidence.push_back((now, v));
        while matches!(self.evidence.front(), Some((t, _)) if now.duration_since(*t) > UPSCALE_EVIDENCE_WINDOW)
        {
            self.evidence.pop_front();
        }
    }

    /// Best evidence over UPSCALE_EVIDENCE_WINDOW.
    fn best_evidence(&self) -> u32 {
        self.evidence.iter().map(|x| x.1).max().unwrap_or(0)
    }

    /// 1.9 b108: the frame-rate limit of the current rung.
    fn fps_limit(&self) -> Option<u32> {
        if self.fps_rung == 0 {
            None
        } else {
            Some(FPS_LADDER[self.fps_rung])
        }
    }

    fn pressured(&self, now: Instant) -> bool {
        matches!(self.last_pressure, Some(t) if now.saturating_duration_since(t) < PRESSURE_RECENT)
    }

    /// At the last rung for SCALE_AFTER_FPS: the capture may get smaller.
    fn at_bottom(&self, now: Instant) -> bool {
        matches!(self.bottom_since, Some(t) if now.saturating_duration_since(t) >= SCALE_AFTER_FPS)
    }

    /// 1.9 b108: once per evaluation. Down one rung under pressure (every
    /// FPS_DOWN_DWELL); up one rung after FPS_UP_CALM without pressure, but
    /// only once the capture is back at full size (`full_scale`): resolution
    /// is restored before the frame rate. Returns (old, new) limits on change.
    fn ladder_tick(&mut self, now: Instant, full_scale: bool) -> Option<(u32, u32)> {
        let since = now.saturating_duration_since(self.fps_changed);
        let old = self.fps_rung;
        let last = FPS_LADDER.len() - 1;
        if self.pressured(now) {
            if since >= FPS_DOWN_DWELL && self.fps_rung < last {
                self.fps_rung += 1;
            }
        } else if full_scale
            && self.fps_rung > 0
            && since >= FPS_UP_DWELL
            && self
                .last_pressure
                .map_or(true, |t| now.saturating_duration_since(t) >= FPS_UP_CALM)
        {
            self.fps_rung -= 1;
        }
        if self.fps_rung == last {
            self.bottom_since.get_or_insert(now);
        } else {
            self.bottom_since = None;
        }
        if self.fps_rung != old {
            self.fps_changed = now;
            return Some((FPS_LADDER[old], FPS_LADDER[self.fps_rung]));
        }
        None
    }

    /// Windowed second-highest rate sample, or `None` with fewer than 4
    /// samples. Never above the true capacity (see the comment on
    /// `LINK_WINDOW`), so a cap derived from it errs on the safe side.
    fn capacity_kbps(&self) -> Option<u32> {
        if self.rate_samples.len() < 4 {
            return None;
        }
        let mut v: Vec<u32> = self.rate_samples.iter().map(|x| x.1).collect();
        v.sort_unstable();
        Some(v[v.len() - 2])
    }

    /// Median send -> ack latency over the window, or `None` with fewer than 4.
    fn median_latency(&self) -> Option<u32> {
        if self.latency_samples.len() < 4 {
            return None;
        }
        let mut v: Vec<u32> = self.latency_samples.iter().map(|x| x.1).collect();
        v.sort_unstable();
        Some(v[v.len() / 2])
    }
}

impl Default for VideoQoS {
    fn default() -> Self {
        VideoQoS {
            fps: FPS,
            ratio: BR_BALANCED,
            users: Default::default(),
            displays: Default::default(),
            bitrate_store: 0,
            adjust_ratio_instant: Instant::now(),
            abr_config: true,
            new_user_instant: Instant::now(),
            link: Default::default(),
            headroom: Default::default(),
            keep_res: Default::default(),
            view_size: Default::default(),
        }
    }
}

// Basic functionality
impl VideoQoS {
    // Calculate seconds per frame based on current FPS
    pub fn spf(&self) -> Duration {
        Duration::from_secs_f32(1. / (self.fps() as f32))
    }

    // Get current FPS within valid range
    pub fn fps(&self) -> u32 {
        let fps = self.fps;
        if fps >= MIN_FPS && fps <= MAX_FPS {
            fps
        } else {
            FPS
        }
    }

    // Store bitrate for later use
    pub fn store_bitrate(&mut self, bitrate: u32) {
        self.bitrate_store = bitrate;
    }

    // Get stored bitrate
    pub fn bitrate(&self) -> u32 {
        self.bitrate_store
    }

    // Get current bitrate ratio with bounds checking
    pub fn ratio(&mut self) -> f32 {
        if self.ratio < BR_MIN_HIGH_RESOLUTION || self.ratio > BR_MAX {
            self.ratio = BR_BALANCED;
        }
        self.ratio
    }

    // Check if any user is in recording mode
    pub fn record(&self) -> bool {
        self.users.iter().any(|u| u.1.record)
    }

    pub fn set_support_changing_quality(&mut self, video_service_name: &str, support: bool) {
        if let Some(display) = self.displays.get_mut(video_service_name) {
            display.support_changing_quality = support;
        }
    }

    // Check if variable bitrate encoding is supported and enabled
    pub fn in_vbr_state(&self) -> bool {
        self.abr_config && self.displays.iter().all(|e| e.1.support_changing_quality)
    }
}

// User session management
impl VideoQoS {
    // Initialize new user session
    pub fn on_connection_open(&mut self, id: i32) {
        self.users.insert(id, UserData::default());
        self.abr_config = Config::get_option("enable-abr") != "N";
        self.new_user_instant = Instant::now();
    }

    // Clean up user session
    pub fn on_connection_close(&mut self, id: i32) {
        self.users.remove(&id);
        self.keep_res.remove(&id);
        self.view_size.remove(&id);
        if self.users.is_empty() {
            *self = Default::default();
        }
    }

    pub fn user_custom_fps(&mut self, id: i32, fps: u32) {
        if fps < MIN_FPS || fps > MAX_FPS {
            return;
        }
        if let Some(user) = self.users.get_mut(&id) {
            user.custom_fps = Some(fps);
        }
    }

    pub fn user_auto_adjust_fps(&mut self, id: i32, fps: u32) {
        if fps < MIN_FPS || fps > MAX_FPS {
            return;
        }
        if let Some(user) = self.users.get_mut(&id) {
            user.auto_adjust_fps = Some(fps);
        }
    }

    pub fn user_image_quality(&mut self, id: i32, image_quality: i32) {
        let convert_quality = |q: i32| -> Quality {
            if q == ImageQuality::Balanced.value() {
                Quality::Balanced
            } else if q == ImageQuality::Low.value() {
                Quality::Low
            } else if q == ImageQuality::Best.value() {
                Quality::Best
            } else {
                let b = ((q >> 8 & 0xFFF) * 2) as f32 / 100.0;
                Quality::Custom(b.clamp(BR_MIN, BR_MAX))
            }
        };

        let quality = Some((hbb_common::get_time(), convert_quality(image_quality)));
        if let Some(user) = self.users.get_mut(&id) {
            user.quality = quality;
            // update ratio directly
            self.ratio = self.latest_quality().ratio();
        }
    }

    /// 1.9 b107: a viewer asks to keep the capture resolution (`fast_keep_resolution`).
    pub fn user_keep_resolution(&mut self, id: i32, keep: bool) {
        if keep {
            self.keep_res.insert(id);
        } else {
            self.keep_res.remove(&id);
        }
    }

    /// 1.9 b108: `fast_view_size` from a viewer: `w << 16 | h` in physical
    /// pixels, negative = no limit (original size, several displays...).
    pub fn user_view_size(&mut self, id: i32, v: i32) {
        if v > 0 {
            let (w, h) = ((v >> 16) as u32 & 0xffff, v as u32 & 0xffff);
            if w > 0 && h > 0 {
                self.view_size.insert(id, (w, h));
                return;
            }
        }
        self.view_size.remove(&id);
    }

    /// Scale that fits the display into the largest viewer window, 1.0 if any
    /// viewer has not asked for less. Rounded up to 1/20 to avoid restarts on
    /// small window changes.
    fn view_scale(&self, w: usize, h: usize) -> f32 {
        if w == 0 || h == 0 || self.users.is_empty() {
            return 1.0;
        }
        let mut best: f32 = 0.0;
        for id in self.users.keys() {
            let s = match self.view_size.get(id) {
                Some(&(vw, vh)) => (vw as f32 / w as f32).min(vh as f32 / h as f32).min(1.0),
                None => 1.0,
            };
            best = best.max(s);
        }
        let s = ((best * 20.0).ceil() / 20.0).max(VIEW_MIN_LINES / h as f32);
        if s >= 0.95 {
            1.0
        } else {
            s.min(1.0)
        }
    }

    pub fn user_record(&mut self, id: i32, v: bool) {
        if let Some(user) = self.users.get_mut(&id) {
            user.record = v;
        }
    }

    pub fn user_network_delay(&mut self, id: i32, delay: u32) {
        let highest_fps = self.highest_fps();
        let target_ratio = self.latest_quality().ratio();

        // For bad network, small fps means quick reaction and high quality
        let (min_fps, normal_fps) = if target_ratio >= BR_BEST {
            (8, 16)
        } else if target_ratio >= BR_BALANCED {
            (10, 20)
        } else {
            (12, 24)
        };

        // Calculate minimum acceptable delay-fps product
        let dividend_ms = DELAY_THRESHOLD_150MS * min_fps;

        let mut adjust_ratio = false;
        if let Some(user) = self.users.get_mut(&id) {
            let delay = delay.max(10);
            let old_avg_delay = user.delay.avg_delay();
            user.delay.add_delay(delay);
            let mut avg_delay = user.delay.avg_delay();
            avg_delay = avg_delay.max(10);
            let mut fps = self.fps;

            // Adaptive FPS adjustment based on network delay:
            if avg_delay < 50 {
                user.delay.quick_increase_fps_count += 1;
                let mut step = if fps < normal_fps { 1 } else { 0 };
                if user.delay.quick_increase_fps_count >= 3 {
                    // After 3 consecutive good samples, increase more aggressively
                    user.delay.quick_increase_fps_count = 0;
                    step = 5;
                }
                fps = min_fps.max(fps + step);
            } else if avg_delay < 100 {
                let step = if avg_delay < old_avg_delay {
                    if fps < normal_fps {
                        1
                    } else {
                        0
                    }
                } else {
                    0
                };
                fps = min_fps.max(fps + step);
            } else if avg_delay < DELAY_THRESHOLD_150MS {
                fps = min_fps.max(fps);
            } else {
                let devide_fps = ((fps as f32) / (avg_delay as f32 / DELAY_THRESHOLD_150MS as f32))
                    .ceil() as u32;
                if avg_delay < 200 {
                    fps = min_fps.max(devide_fps);
                } else if avg_delay < 300 {
                    fps = min_fps.min(devide_fps);
                } else if avg_delay < 600 {
                    fps = dividend_ms / avg_delay;
                } else {
                    fps = (dividend_ms / avg_delay).min(devide_fps);
                }
            }

            if avg_delay < DELAY_THRESHOLD_150MS {
                user.delay.increase_fps_count += 1;
            } else {
                user.delay.increase_fps_count = 0;
            }
            if user.delay.increase_fps_count >= 3 {
                // After 3 stable samples, try increasing FPS
                user.delay.increase_fps_count = 0;
                fps += 1;
            }

            // Reset quick increase counter if network condition worsens
            if avg_delay > 50 {
                user.delay.quick_increase_fps_count = 0;
            }

            fps = fps.clamp(MIN_FPS, highest_fps);
            // first network delay message
            adjust_ratio = user.delay.fps.is_none();
            user.delay.fps = Some(fps);
        }
        self.adjust_fps();
        if adjust_ratio && !cfg!(target_os = "linux") {
            //Reduce the possibility of vaapi being created twice
            self.adjust_ratio(false);
        }
    }

    pub fn user_delay_response_elapsed(&mut self, id: i32, elapsed: u128) {
        if let Some(user) = self.users.get_mut(&id) {
            user.delay.response_delayed = elapsed > 2000;
            if user.delay.response_delayed {
                user.delay.add_delay(elapsed as u32);
                self.adjust_fps();
            }
        }
    }
}

// LOCAL FORK (fast.6): link estimation, bitrate cap, capture scale.
impl VideoQoS {
    /// One acknowledged frame. `rate_kbps` is present only for back-to-back
    /// frames (see `LinkState`); `latency_ms` is send -> ack.
    pub fn link_ack(&mut self, rate_kbps: Option<u32>, latency_ms: u32, bytes: usize) {
        let now = Instant::now();
        if let Some(r) = rate_kbps {
            self.link.rate_samples.push_back((now, r));
        }
        if Config::get_option("fast-link-cap") == "N" {
            self.link.latency_samples.push_back((now, latency_ms));
            self.link.cap_kbps = None;
            return;
        }
        let br = self.bitrate();
        let fps = self.fps();
        if let Some((old, new)) = self.link.on_ack(now, bytes as u32, latency_ms, br, fps) {
            log::info!(
                "link: congestion (latency {}ms, floor {:?}ms) goodput {:?}kbps cap {:?} -> {} bitrate={}",
                latency_ms,
                self.link.min_latency.map(|x| x.1),
                self.link.goodput_kbps(),
                old,
                new,
                br
            );
            if let Some(peer) = self.link.peer.clone() {
                LINK_MEMORY.lock().unwrap().insert(peer, (now, new));
            }
            // Act now: the encoder loop picks up a ratio change on its next
            // frame, instead of after the next once-a-second evaluation.
            self.apply_link_cap();
        }
    }

    /// The remote address of a viewer that acknowledges frames. With a
    /// single viewer and no cap yet, start from the cap its last session
    /// settled on (if within LINK_MEMORY_TTL) instead of rediscovering it
    /// through a second or two of queueing.
    pub fn link_peer(&mut self, addr: &str) {
        if self.users.len() > 1 {
            self.link.peer = None;
            return;
        }
        self.link.peer = Some(addr.to_owned());
        if self.link.cap_kbps.is_some() || Config::get_option("fast-link-cap") == "N" {
            return;
        }
        let mut mem = LINK_MEMORY.lock().unwrap();
        mem.retain(|_, (t, _)| t.elapsed() < LINK_MEMORY_TTL);
        if let Some((t, cap)) = mem.get(addr) {
            log::info!(
                "link: starting at remembered cap {}kbps ({}s old)",
                cap,
                t.elapsed().as_secs()
            );
            self.link.cap_kbps = Some(*cap);
            self.link.last_increase = Instant::now();
        }
    }

    /// True shortly after congestion: acknowledging connections should keep
    /// a single frame in flight until the queue has drained.
    pub fn link_tight(&self) -> bool {
        matches!(self.link.last_congested, Some(t) if t.elapsed() < TIGHT_INFLIGHT_FOR)
    }

    /// Time the sender spent blocked on the in-flight limit.
    pub fn link_blocked(&mut self, d: Duration) {
        self.link.blocked += d;
    }

    /// Connection ids with an active video subscription.
    pub fn user_ids(&self) -> Vec<i32> {
        self.users.keys().copied().collect()
    }

    /// The current bitrate cap, `None` when the link is not constraining.
    pub fn link_cap_kbps(&self) -> Option<u32> {
        self.link.cap_kbps
    }

    /// Every `LINK_EVAL_INTERVAL`: raise or lift the cap after a calm spell
    /// (cuts happen per ack, in `link_ack`), and log the link state.
    /// `fast-link-cap = N` disables the cap.
    fn evaluate_link(&mut self) {
        let elapsed = self.link.period_start.elapsed();
        if elapsed < LINK_EVAL_INTERVAL {
            return;
        }
        let blocked_frac = self.link.blocked.as_secs_f32() / elapsed.as_secs_f32();
        self.link.blocked = Duration::ZERO;
        self.link.period_start = Instant::now();
        if Config::get_option("fast-link-cap") == "N" {
            self.link.prune();
            self.link.cap_kbps = None;
            return;
        }
        let old = self.link.cap_kbps;
        let br = self.bitrate();
        let now = Instant::now();
        self.link.note_evidence(now);
        if let Some((was, new)) = self.link.on_starved_tick(now, blocked_frac, br) {
            log::info!(
                "link: starved (blocked {:.2}, goodput {:?}kbps, bitrate {}) cap {:?} -> {}",
                blocked_frac,
                self.link.goodput_kbps(),
                br,
                was,
                new
            );
            if let Some(peer) = self.link.peer.clone() {
                LINK_MEMORY.lock().unwrap().insert(peer, (now, new));
            }
            self.apply_link_cap();
        }
        if let Some((was, new)) = self.link.ladder_tick(now, self.link.scale >= 0.999) {
            log::info!(
                "link: frame rate limit {} -> {} fps (cap {:?}kbps, goodput {:?}kbps)",
                was,
                new,
                self.link.cap_kbps,
                self.link.goodput_kbps()
            );
            // A routed private path (VPN) that needs 10 fps or less is the
            // collapse P1-f avoids; resolution now drops last, so mark it here.
            if new < was && new <= 10 {
                crate::fast_candidates::on_capture_downscale(self.users.keys().copied());
            }
        }
        if self.link.on_tick(now, br) && self.link.cap_kbps.is_none() {
            // Lifted: this path no longer needs a starting cap.
            if let Some(peer) = &self.link.peer {
                LINK_MEMORY.lock().unwrap().remove(peer);
            }
        }
        log::debug!(
            "link: blocked={:.2} goodput={:?}kbps capacity={:?}kbps latency median={:?} floor={:?} cap {:?} -> {:?} bitrate={}",
            blocked_frac,
            self.link.goodput_kbps(),
            self.link.capacity_kbps(),
            self.link.median_latency(),
            self.link.min_latency.map(|x| x.1),
            old,
            self.link.cap_kbps,
            br
        );
    }

    /// Pull the ABR ratio down so the encoder bitrate fits under the cap.
    /// Only ever lowers it; raising is left to upstream's ABR.
    fn apply_link_cap(&mut self) {
        let Some(cap) = self.link.cap_kbps else {
            return;
        };
        let br = self.bitrate();
        if br == 0 || br <= cap {
            return;
        }
        let capped = (self.ratio * cap as f32 / br as f32).max(BR_MIN_HIGH_RESOLUTION);
        if capped < self.ratio {
            self.ratio = capped;
        }
    }

    /// Capture scale for a display of `w` x `h`, for connections that all
    /// acknowledge frames (`all_ack`). Steps down when the saturated-link cap
    /// is low, back up (with hysteresis) when it relaxes; at most one change
    /// per SCALE_DWELL, because each change restarts the video service and
    /// costs a keyframe.
    pub fn capture_scale(&mut self, w: usize, h: usize, all_ack: bool) -> f32 {
        // 1.9 b108: the viewer's window first: pixels it cannot show are not
        // worth sending.
        let view = self.view_scale(w, h);
        if !all_ack {
            return view;
        }
        // 1.9 b107: a viewer's "keep resolution" (or the host's own switch)
        // pins the link part of the scale; only the frame rate goes down.
        let keep = Config::get_option("fast-downscale") == "N" || !self.keep_res.is_empty();
        if keep {
            if self.link.scale < 1.0 {
                self.link.scale = 1.0;
                self.link.scale_changed = Instant::now();
            }
            return view;
        }
        view.min(self.link_scale(w, h, view))
    }

    /// 1.9 b108: the link's part of the capture scale. Down one step only
    /// when the frame rate is already at the last rung and pressure persists;
    /// up one step when calm and the link has shown it carries the current
    /// step's threshold (scaled to the encoded pixels) x SCALE_HYSTERESIS.
    /// At most one change per SCALE_DWELL: each restarts the video service.
    fn link_scale(&mut self, w: usize, h: usize, view: f32) -> f32 {
        let cur = self.link.scale;
        if self.link.scale_changed.elapsed() < SCALE_DWELL {
            return cur;
        }
        let now = Instant::now();
        let px_factor = (w * h) as f32 * view * view / (1920.0 * 1080.0);
        let enc_h = h as f32 * view;
        let mut want = cur;
        if self.link.pressured(now) {
            if self.link.at_bottom(now) {
                let floor = (SCALE_MIN_LINES / enc_h.max(1.0)).min(1.0);
                if let Some(n) = SCALE_LADDER.iter().find(|s| **s < cur - 0.01) {
                    if *n >= floor - 0.01 {
                        want = *n;
                    }
                }
            }
        } else if cur < 0.999 && self.link.upscale_allowed(now) {
            let need = SCALE_STEPS
                .iter()
                .filter(|(step, _)| *step <= cur + 0.01)
                .map(|(step, thr)| (*step, *thr))
                .fold(None, |a: Option<(f32, u32)>, x| match a {
                    Some(b) if b.0 >= x.0 => Some(b),
                    _ => Some(x),
                })
                .map(|x| x.1 as f32 * px_factor * SCALE_HYSTERESIS)
                .unwrap_or(0.0);
            if self.link.best_evidence() as f32 >= need {
                if let Some(n) = SCALE_LADDER.iter().rev().find(|s| **s > cur + 0.01) {
                    want = *n;
                }
            }
        }
        if (want - cur).abs() > 0.01 {
            log::info!(
                "link: capture scale {} -> {} (cap {:?}kbps, fps limit {:?}, evidence {}kbps, upscale calm {:?})",
                cur,
                want,
                self.link.cap_kbps,
                self.link.fps_limit(),
                self.link.best_evidence(),
                self.link.upscale_backoff
            );
            if want > cur {
                self.link.last_upscale = Some(now);
            } else {
                crate::fast_candidates::on_capture_downscale(self.users.keys().copied());
            }
            self.link.scale = want;
            self.link.scale_changed = now;
        }
        self.link.scale
    }
}

// Common adjust functions
impl VideoQoS {
    pub fn new_display(&mut self, video_service_name: String) {
        self.displays
            .insert(video_service_name, DisplayData::default());
    }

    pub fn remove_display(&mut self, video_service_name: &str) {
        self.displays.remove(video_service_name);
    }

    pub fn update_display_data(&mut self, video_service_name: &str, send_counter: usize) {
        if let Some(display) = self.displays.get_mut(video_service_name) {
            display.send_counter += send_counter;
        }
        self.adjust_fps();
        let abr_enabled = self.in_vbr_state();
        if abr_enabled {
            if self.adjust_ratio_instant.elapsed().as_secs() >= ADJUST_RATIO_INTERVAL as u64 {
                let dynamic_screen = self
                    .displays
                    .iter()
                    .any(|d| d.1.send_counter >= ADJUST_RATIO_INTERVAL * DYNAMIC_SCREEN_THRESHOLD);
                self.displays.iter_mut().for_each(|d| {
                    d.1.send_counter = 0;
                });
                self.adjust_ratio(dynamic_screen);
            }
        } else {
            self.ratio = self.latest_quality().ratio();
        }
        self.evaluate_link();
        self.update_headroom();
        self.apply_link_cap();
    }

    #[inline]
    fn highest_fps(&self) -> u32 {
        let user_fps = |u: &UserData| {
            let mut fps = u.custom_fps.unwrap_or(FPS);
            if let Some(auto_adjust_fps) = u.auto_adjust_fps {
                if fps == 0 || auto_adjust_fps < fps {
                    fps = auto_adjust_fps;
                }
            }
            fps
        };

        let fps = self
            .users
            .iter()
            .map(|(_, u)| user_fps(u))
            .filter(|u| *u >= MIN_FPS)
            .min()
            .unwrap_or(FPS);

        fps.clamp(MIN_FPS, MAX_FPS)
    }

    // Get latest quality settings from all users
    pub fn latest_quality(&self) -> Quality {
        self.users
            .iter()
            .map(|(_, u)| u.quality)
            .filter(|q| *q != None)
            .max_by(|a, b| a.unwrap_or_default().0.cmp(&b.unwrap_or_default().0))
            .flatten()
            .unwrap_or((0, Quality::Balanced))
            .1
    }

    /// LOCAL FORK (1.9 P1-g): the ABR ceiling for a tier's ratio.
    fn max_ratio(&self, target_ratio: f32) -> f32 {
        if self.headroom.on() {
            (target_ratio * HEADROOM_MULTIPLE).min(BR_BEST.max(target_ratio))
        } else {
            target_ratio * MAX_BR_MULTIPLE
        }
    }

    /// LOCAL FORK (1.9 P1-g): update the headroom state (every link tick)
    /// and, when it ends, put the ratio back under the tier at once.
    fn update_headroom(&mut self) {
        let was = self.headroom.on();
        if !self.in_vbr_state() || Config::get_option("fast-quality-headroom") == "N" {
            self.headroom = Default::default();
            if was {
                log::info!("quality headroom off (disabled)");
            }
            return;
        }
        let target_ratio = self.latest_quality().ratio();
        let br = self.bitrate();
        let tier_br = if self.ratio > 0.0 {
            (br as f32 * target_ratio / self.ratio) as u32
        } else {
            0
        };
        let tick = HeadroomTick {
            now: Instant::now(),
            last_cut: self.link.last_cut,
            cap_kbps: self.link.cap_kbps,
            capacity_kbps: self.link.capacity_kbps(),
            goodput_kbps: self.link.goodput_kbps(),
            bitrate: br,
            tier_bitrate: tier_br,
        };
        let next = self.headroom.step(&tick);
        if next != was {
            log::info!(
                "quality headroom {} (capacity {:?}kbps, peak {:?}kbps, goodput {:?}kbps, bitrate {} kbps, tier {} kbps)",
                if next { "on" } else { "off" },
                tick.capacity_kbps,
                self.headroom.peaks.iter().map(|x| x.1).max(),
                tick.goodput_kbps,
                br,
                tier_br
            );
        }
        let max = self.max_ratio(target_ratio);
        if self.ratio > max {
            self.ratio = max;
        }
    }

    // Adjust quality ratio based on network delay and screen changes
    fn adjust_ratio(&mut self, dynamic_screen: bool) {
        if !self.in_vbr_state() {
            return;
        }
        // Get maximum delay from all users
        let max_delay = self.users.iter().map(|u| u.1.delay.avg_delay()).max();
        let Some(max_delay) = max_delay else {
            return;
        };

        let target_quality = self.latest_quality();
        let target_ratio = self.latest_quality().ratio();
        let current_ratio = self.ratio;
        let current_bitrate = self.bitrate();

        // Calculate minimum ratio for high resolution (1Mbps baseline)
        let ratio_1mbps = if current_bitrate > 0 {
            Some((current_ratio * 1000.0 / current_bitrate as f32).max(BR_MIN_HIGH_RESOLUTION))
        } else {
            None
        };

        // Calculate ratio for adding 150kbps bandwidth
        let ratio_add_150kbps = if current_bitrate > 0 {
            Some((current_bitrate + 150) as f32 * current_ratio / current_bitrate as f32)
        } else {
            None
        };

        // Set minimum ratio based on quality mode
        let min = match target_quality {
            Quality::Best => {
                // For Best quality, ensure minimum 1Mbps for high resolution
                let mut min = BR_BEST / 2.5;
                if let Some(ratio_1mbps) = ratio_1mbps {
                    if min > ratio_1mbps {
                        min = ratio_1mbps;
                    }
                }
                min.max(BR_MIN)
            }
            Quality::Balanced => {
                let mut min = (BR_BALANCED / 2.0).min(0.4);
                if let Some(ratio_1mbps) = ratio_1mbps {
                    if min > ratio_1mbps {
                        min = ratio_1mbps;
                    }
                }
                min.max(BR_MIN_HIGH_RESOLUTION)
            }
            Quality::Low => BR_MIN_HIGH_RESOLUTION,
            Quality::Custom(_) => BR_MIN_HIGH_RESOLUTION,
        };
        let max = self.max_ratio(target_ratio);

        let mut v = current_ratio;

        // Adjust ratio based on network delay thresholds
        if max_delay < 50 {
            if dynamic_screen {
                v = current_ratio * 1.15;
            }
        } else if max_delay < 100 {
            if dynamic_screen {
                v = current_ratio * 1.1;
            }
        } else if max_delay < DELAY_THRESHOLD_150MS {
            if dynamic_screen {
                v = current_ratio * 1.05;
            }
        } else if max_delay < 200 {
            v = current_ratio * 0.95;
        } else if max_delay < 300 {
            v = current_ratio * 0.9;
        } else if max_delay < 500 {
            v = current_ratio * 0.85;
        } else {
            v = current_ratio * 0.8;
        }

        // LOCAL FORK (1.9 P1-g): in headroom, at or above the tier, climb
        // fast on a moving screen instead of +150 kbps per step.
        let headroom_climb = self.headroom.on() && dynamic_screen && max_delay < 100 && current_ratio >= target_ratio * 0.99;
        if headroom_climb {
            v = current_ratio * HEADROOM_STEP;
        }

        // Limit quality increase rate for better stability
        if let Some(ratio_add_150kbps) = ratio_add_150kbps {
            if !headroom_climb
                && v > ratio_add_150kbps
                && ratio_add_150kbps > current_ratio
                && current_ratio >= BR_SPEED
            {
                v = ratio_add_150kbps;
            }
        }

        self.ratio = v.clamp(min, max);
        self.adjust_ratio_instant = Instant::now();
    }

    // Adjust fps based on network delay and user response time
    fn adjust_fps(&mut self) {
        let highest_fps = self.highest_fps();
        // Get minimum fps from all users
        let mut fps = self
            .users
            .iter()
            .map(|u| u.1.delay.fps.unwrap_or(INIT_FPS))
            .min()
            .unwrap_or(INIT_FPS);

        if self.users.iter().any(|u| u.1.delay.response_delayed) {
            if fps > MIN_FPS + 1 {
                fps = MIN_FPS + 1;
            }
        }

        // For new connections (within 1 second), cap fps to INIT_FPS to ensure stability
        if self.new_user_instant.elapsed().as_secs() < 1 {
            if fps > INIT_FPS {
                fps = INIT_FPS;
            }
        }

        // Ensure fps stays within valid range
        self.fps = fps.clamp(MIN_FPS, highest_fps);
        // 1.9 b108: the link's frame-rate ladder (see FPS_LADDER).
        if let Some(limit) = self.link.fps_limit() {
            self.fps = self.fps.min(limit).max(MIN_FPS);
        }
    }
}

#[derive(Default, Debug, Clone)]
struct RttCalculator {
    min_rtt: Option<u32>,        // Historical minimum RTT ever observed
    window_min_rtt: Option<u32>, // Minimum RTT within last 60 samples
    smoothed_rtt: Option<u32>,   // Smoothed RTT estimation
    samples: VecDeque<u32>,      // Last 60 RTT samples
}

impl RttCalculator {
    const WINDOW_SAMPLES: usize = 60; // Keep last 60 samples
    const MIN_SAMPLES: usize = 10; // Require at least 10 samples
    const ALPHA: f32 = 0.5; // Smoothing factor for weighted average

    /// Update RTT estimates with a new sample
    pub fn update(&mut self, delay: u32) {
        // 1. Update historical minimum RTT
        match self.min_rtt {
            Some(min_rtt) if delay < min_rtt => self.min_rtt = Some(delay),
            None => self.min_rtt = Some(delay),
            _ => {}
        }

        // 2. Update sample window
        if self.samples.len() >= Self::WINDOW_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(delay);

        // 3. Calculate minimum RTT within the window
        self.window_min_rtt = self.samples.iter().min().copied();

        // 4. Calculate smoothed RTT
        // Use weighted average if we have enough samples
        if self.samples.len() >= Self::WINDOW_SAMPLES {
            if let (Some(min), Some(window_min)) = (self.min_rtt, self.window_min_rtt) {
                // Weighted average of historical minimum and window minimum
                let new_srtt =
                    ((1.0 - Self::ALPHA) * min as f32 + Self::ALPHA * window_min as f32) as u32;
                self.smoothed_rtt = Some(new_srtt);
            }
        }
    }

    /// Get current RTT estimate
    /// Returns None if no valid estimation is available
    pub fn get_rtt(&self) -> Option<u32> {
        if let Some(rtt) = self.smoothed_rtt {
            return Some(rtt);
        }
        if self.samples.len() >= Self::MIN_SAMPLES {
            if let Some(rtt) = self.min_rtt {
                return Some(rtt);
            }
        }
        None
    }
}

#[cfg(test)]
mod link_tests {
    use super::*;

    /// Feed `n` acks of `bytes` every `gap_ms`, all with `latency_ms`.
    fn feed(
        l: &mut LinkState,
        t: &mut Instant,
        n: usize,
        gap_ms: u64,
        bytes: u32,
        latency_ms: u32,
        bitrate: u32,
    ) -> Vec<(Option<u32>, u32)> {
        let mut cuts = vec![];
        for _ in 0..n {
            *t += Duration::from_millis(gap_ms);
            if let Some(c) = l.on_ack(*t, bytes, latency_ms, bitrate, 15) {
                cuts.push(c);
            }
        }
        cuts
    }

    #[test]
    fn no_cut_on_a_clean_path() {
        let mut l = LinkState::default();
        let mut t = Instant::now();
        // 3.3 Mbps at 15 fps over a 40 ms path with jitter under the threshold.
        for i in 0..300 {
            t += Duration::from_millis(66);
            let lat = 40 + (i % 7) * 10;
            assert!(l.on_ack(t, 27_500, lat, 3333, 15).is_none());
        }
        assert_eq!(l.cap_kbps, None);
    }

    #[test]
    fn congestion_cuts_to_goodput_within_a_second() {
        let mut l = LinkState::default();
        let mut t = Instant::now();
        feed(&mut l, &mut t, 30, 66, 27_500, 40, 3333); // floor 40 ms
        // The link drops to ~600 kbps: 27.5 KB frames now take ~370 ms each
        // and latency climbs. Goodput = 27.5 KB / 370 ms = ~595 kbps.
        let start = t;
        let cuts = feed(&mut l, &mut t, 6, 370, 27_500, 400, 3333);
        assert!(!cuts.is_empty(), "no cut");
        let (_, cap) = cuts[0];
        assert!(cap >= 400 && cap <= 600, "cap {}", cap);
        assert!(t.duration_since(start) <= Duration::from_millis(2300));
    }

    #[test]
    fn single_spike_does_not_cut() {
        let mut l = LinkState::default();
        let mut t = Instant::now();
        feed(&mut l, &mut t, 30, 66, 27_500, 40, 3333);
        // One keyframe: two slow acks, then back to normal.
        assert!(feed(&mut l, &mut t, 2, 300, 200_000, 500, 3333).is_empty());
        assert!(feed(&mut l, &mut t, 30, 66, 27_500, 40, 3333).is_empty());
        assert_eq!(l.cap_kbps, None);
    }

    #[test]
    fn cuts_track_a_falling_link() {
        let mut l = LinkState::default();
        let mut t = Instant::now();
        feed(&mut l, &mut t, 30, 66, 27_500, 40, 3333);
        // ~2.2 Mbps delivered against 3.3 Mbps sent: one cut, then steady.
        let a = feed(&mut l, &mut t, 20, 100, 27_500, 600, 3333);
        assert_eq!(a.len(), 1, "{:?}", a);
        // The link falls to ~800 kbps: cut again, lower.
        let b = feed(&mut l, &mut t, 20, 100, 10_000, 600, 3333);
        assert_eq!(b.len(), 1, "{:?}", b);
        assert!(b[0].1 < a[0].1);
        assert!(b[0].1 >= CAP_MIN_KBPS);
    }

    #[test]
    fn stall_does_not_cut() {
        let mut l = LinkState::default();
        let mut t = Instant::now();
        // 95 test: encoder at its 310 kbps floor (2.6 KB at 15 fps). A
        // retransmission stall holds six frames for ~400 ms, then their acks
        // arrive together: sent evenly, delivered in a burst.
        feed(&mut l, &mut t, 30, 66, 2_600, 30, 310);
        let mut cuts = vec![];
        for i in 0..6u32 {
            // Sent 66 ms apart; acked 10 ms apart after the stall.
            t += Duration::from_millis(if i == 0 { 400 } else { 10 });
            let latency = 400 - i * 56;
            if let Some(c) = l.on_ack(t, 2_600, latency, 310, 15) {
                cuts.push(c);
            }
        }
        assert!(cuts.is_empty(), "{:?}", cuts);
        assert_eq!(l.cap_kbps, None);
    }

    #[test]
    fn spike_on_a_quiet_screen_does_not_cut() {
        let mut l = LinkState::default();
        let mut t = Instant::now();
        // 97 test, 20:35:39: target 1159 kbps but the screen is nearly static
        // (1.5 KB frames). One ~220 ms latency spike over several acks.
        feed(&mut l, &mut t, 30, 66, 1_500, 10, 1159);
        let cuts = feed(&mut l, &mut t, 6, 66, 1_500, 224, 1159);
        assert!(cuts.is_empty(), "{:?}", cuts);
        assert_eq!(l.cap_kbps, None);
    }

    #[test]
    fn blocked_sender_still_cuts() {
        let mut l = LinkState::default();
        let mut t = Instant::now();
        feed(&mut l, &mut t, 30, 66, 27_500, 40, 3333);
        // The in-flight limit paces sends by acks: sends and acks are spread
        // alike (constant latency), but full-size frames leave at ~1 Mbps
        // where the encoder wants 3.3.
        let cuts = feed(&mut l, &mut t, 10, 220, 27_500, 300, 3333);
        assert!(!cuts.is_empty(), "no cut");
        assert!(cuts[0].1 <= 1_000, "{:?}", cuts);
    }

    #[test]
    fn upscale_waits_for_calm_and_backs_off_when_it_fails() {
        let mut l = LinkState::default();
        let t0 = Instant::now();
        l.last_congested = Some(t0);
        // Needs UPSCALE_BACKOFF_MIN of calm.
        assert!(!l.upscale_allowed(t0 + Duration::from_secs(10)));
        let up = t0 + UPSCALE_BACKOFF_MIN;
        assert!(l.upscale_allowed(up));
        l.last_upscale = Some(up);
        // Congested again 10 s after stepping up: the step failed.
        let cut = up + Duration::from_secs(10);
        l.last_congested = Some(cut);
        l.note_cut(cut);
        assert_eq!(l.upscale_backoff, UPSCALE_BACKOFF_MIN * 2);
        assert!(!l.upscale_allowed(cut + UPSCALE_BACKOFF_MIN));
        assert!(l.upscale_allowed(cut + UPSCALE_BACKOFF_MIN * 2));
        // Repeated failures cap at the maximum.
        for i in 0..10u64 {
            let up = cut + Duration::from_secs(100 * (i + 1));
            l.last_upscale = Some(up);
            l.note_cut(up + Duration::from_secs(5));
        }
        assert_eq!(l.upscale_backoff, UPSCALE_BACKOFF_MAX);
        // A step up that holds resets it.
        let up = cut + Duration::from_secs(5000);
        l.last_upscale = Some(up);
        l.last_congested = None;
        assert!(l.upscale_allowed(up + UPSCALE_HELD));
        assert_eq!(l.upscale_backoff, UPSCALE_BACKOFF_MIN);
    }

    fn past(secs: u64) -> Instant {
        Instant::now() - Duration::from_secs(secs)
    }

    #[test]
    fn starved_link_cuts_to_goodput() {
        let mut l = LinkState::default();
        let t0 = Instant::now();
        // 400 kbps delivered: 25000 B every 0.5 s.
        for i in 0..4u64 {
            let t = t0 + Duration::from_millis(500 * i);
            l.acked.push_back((t, 25_000, t));
        }
        let t = t0 + Duration::from_secs(2);
        // Not blocked enough: nothing.
        assert!(l.on_starved_tick(t, 0.5, 1500).is_none());
        assert!(l.on_starved_tick(t, 0.9, 1500).is_none());
        assert!(l.on_starved_tick(t, 0.9, 1500).is_none());
        // Third starved second in a row: cap at 1.2 x goodput.
        assert_eq!(l.on_starved_tick(t, 0.9, 1500), Some((None, 480)));
        assert!(l.last_congested.is_some());
        // Goodput close to what is sent is not starved.
        let mut l = LinkState::default();
        for i in 0..4u64 {
            let ti = t0 + Duration::from_millis(500 * i);
            l.acked.push_back((ti, 25_000, ti));
        }
        for _ in 0..5 {
            assert!(l.on_starved_tick(t, 0.95, 500).is_none());
        }
    }

    #[test]
    fn frame_rate_ladder_goes_first_and_recovers_last() {
        let mut l = LinkState::default();
        let t0 = Instant::now();
        // Pressure every 5 s: one rung per step, 30 -> 20 -> 15 -> 10 -> 5.
        let mut seen = vec![];
        for i in 1..=4u64 {
            let t = t0 + Duration::from_secs(5 * i);
            l.last_pressure = Some(t);
            seen.push(l.ladder_tick(t, true).unwrap().1);
        }
        assert_eq!(seen, vec![20, 15, 10, 5]);
        assert_eq!(l.fps_limit(), Some(5));
        let t = t0 + Duration::from_secs(25);
        l.last_pressure = Some(t);
        assert!(l.ladder_tick(t, true).is_none()); // already at 5
        assert!(!l.at_bottom(t));
        assert!(l.at_bottom(t0 + Duration::from_secs(20) + SCALE_AFTER_FPS));
        // Calm: no step up while the capture is still smaller.
        let calm = t + FPS_UP_CALM + Duration::from_secs(1);
        assert!(l.ladder_tick(calm, false).is_none());
        assert_eq!(l.ladder_tick(calm, true), Some((5, 10)));
        assert!(!l.at_bottom(calm));
        // Next step up only after FPS_UP_DWELL.
        assert!(l.ladder_tick(calm + Duration::from_secs(1), true).is_none());
        assert_eq!(l.ladder_tick(calm + FPS_UP_DWELL, true), Some((10, 15)));
    }

    #[test]
    fn resolution_drops_only_at_the_last_rung() {
        let mut q = VideoQoS::default();
        q.link.scale_changed = past(60);
        q.link.last_pressure = Some(Instant::now());
        // Frame rate not exhausted: full size.
        assert_eq!(q.capture_scale(1920, 1080, true), 1.0);
        q.link.fps_rung = FPS_LADDER.len() - 1;
        q.link.bottom_since = Some(past(60));
        assert!((q.capture_scale(1920, 1080, true) - 0.667).abs() < 0.01);
        // One step per dwell.
        assert!((q.capture_scale(1920, 1080, true) - 0.667).abs() < 0.01);
        q.link.scale_changed = past(60);
        q.link.last_pressure = Some(Instant::now());
        assert!((q.capture_scale(1920, 1080, true) - 0.5).abs() < 0.01);
        // 540 lines is the last step above 360.
        q.link.scale_changed = past(60);
        q.link.last_pressure = Some(Instant::now());
        assert!((q.capture_scale(1920, 1080, true) - 0.5).abs() < 0.01);
    }

    #[test]
    fn upscale_needs_evidence_of_room() {
        let mut q = VideoQoS::default();
        q.link.scale = 0.5;
        q.link.scale_changed = past(60);
        // Calm, but nothing shows the link carries more.
        assert!((q.capture_scale(3840, 2160, true) - 0.5).abs() < 0.01);
        // 0.5 is left above 900 kbps x 4 (4K) x 1.3 = 4680.
        q.link.evidence.push_back((Instant::now(), 4000));
        assert!((q.capture_scale(3840, 2160, true) - 0.5).abs() < 0.01);
        q.link.evidence.push_back((Instant::now(), 5000));
        assert!((q.capture_scale(3840, 2160, true) - 0.667).abs() < 0.01);
    }

    #[test]
    fn keep_resolution_pins_full_size() {
        let mut q = VideoQoS::default();
        q.user_keep_resolution(7, true);
        q.link.scale = 0.5;
        q.link.scale_changed = past(60);
        q.link.last_pressure = Some(Instant::now());
        q.link.fps_rung = FPS_LADDER.len() - 1;
        q.link.bottom_since = Some(past(60));
        assert_eq!(q.capture_scale(3840, 2160, true), 1.0);
        assert_eq!(q.link.scale, 1.0);
        assert_eq!(q.link.fps_limit(), Some(5));
        q.on_connection_close(7);
        assert!(q.keep_res.is_empty());
    }

    #[test]
    fn viewer_window_sets_the_encode_size() {
        let mut q = VideoQoS::default();
        q.on_connection_open(5);
        // A 960x600 window area shows a 1920x1080 display at 0.5.
        q.user_view_size(5, (960 << 16) | 600);
        assert!((q.capture_scale(1920, 1080, true) - 0.5).abs() < 0.01);
        // A window as large as the display: no change.
        q.user_view_size(5, (1900 << 16) | 1060);
        assert_eq!(q.capture_scale(1920, 1080, true), 1.0);
        // Back to a small window, then "original size" (negative) lifts it.
        q.user_view_size(5, (960 << 16) | 540);
        assert!((q.capture_scale(1920, 1080, true) - 0.5).abs() < 0.01);
        q.user_view_size(5, -1);
        assert_eq!(q.capture_scale(1920, 1080, true), 1.0);
        // A second viewer without a limit keeps the full size.
        q.user_view_size(5, (960 << 16) | 540);
        q.on_connection_open(6);
        assert_eq!(q.capture_scale(1920, 1080, true), 1.0);
    }

    #[test]
    fn cap_has_a_floor() {
        let mut l = LinkState::default();
        let mut t = Instant::now();
        feed(&mut l, &mut t, 30, 66, 27_500, 40, 3333);
        // Almost nothing gets through: full-size frames, one a second.
        let cuts = feed(&mut l, &mut t, 30, 1_000, 10_000, 900, 3333);
        assert!(!cuts.is_empty());
        assert!(l.cap_kbps.unwrap() >= CAP_MIN_KBPS);
    }

    #[test]
    fn recovers_after_calm_and_lifts() {
        let mut l = LinkState::default();
        let mut t = Instant::now();
        feed(&mut l, &mut t, 30, 66, 27_500, 40, 3333);
        feed(&mut l, &mut t, 6, 370, 27_500, 400, 3333);
        let cap = l.cap_kbps.expect("cut");
        // Still congested-recently: no raise.
        assert!(!l.on_tick(t + Duration::from_millis(500), 3333));
        // Calm path, once a second.
        let mut last = cap;
        let mut lifted = false;
        for _ in 0..120 {
            t += Duration::from_secs(1);
            feed(&mut l, &mut t, 1, 0, 5_000, 45, 3333);
            l.on_tick(t, 3333);
            match l.cap_kbps {
                Some(c) => {
                    assert!(c >= last, "{} < {}", c, last);
                    last = c;
                }
                None => {
                    lifted = true;
                    break;
                }
            }
        }
        assert!(lifted, "cap stuck at {}", last);
    }

    #[test]
    fn floor_survives_sustained_queueing() {
        let mut l = LinkState::default();
        let mut t = Instant::now();
        feed(&mut l, &mut t, 10, 66, 27_500, 40, 3333);
        // 40 s with no sample near the old floor: floor falls back to the
        // window minimum instead of disappearing.
        feed(&mut l, &mut t, 400, 100, 10_000, 300, 3333);
        assert!(l.min_latency.is_some());
        assert!(l.congestion_threshold().is_some());
    }

    fn tick(now: Instant, capacity: Option<u32>, goodput: Option<u32>, bitrate: u32) -> HeadroomTick {
        HeadroomTick {
            now,
            last_cut: None,
            cap_kbps: None,
            capacity_kbps: capacity,
            goodput_kbps: goodput,
            bitrate,
            tier_bitrate: 4062,
        }
    }

    #[test]
    fn headroom_enters_on_room_and_rides_out_a_quiet_screen() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut h = Headroom::default();
        // Not enough room yet (the 103 test's quiet start): stay out.
        assert!(!h.step(&tick(at(0), Some(7000), Some(3000), 4062)));
        // One burst measures 13.9 Mbit/s: over 3x the 4062 kbps tier: on.
        assert!(h.step(&tick(at(1), Some(13925), Some(3000), 4062)));
        // The screen pauses, capacity reads 1.5 Mbit/s: idle, so stay on.
        for s in 2..60 {
            assert!(h.step(&tick(at(s), Some(1477), Some(200), 8124)), "{s}");
        }
        // Peak memory: a fresh state enters on a burst seen in the last 30 s.
        let mut h2 = Headroom::default();
        assert!(!h2.step(&tick(at(0), Some(13000), None, 0)));
        assert!(h2.step(&tick(at(20), Some(2000), Some(1000), 4062)));
        assert!(!Headroom::default().step(&tick(at(0), Some(11000), Some(3000), 4062)));
    }

    #[test]
    fn headroom_leaves_when_busy_and_short_of_room() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut h = Headroom::default();
        assert!(h.step(&tick(at(0), Some(23000), Some(5000), 4062)));
        // Sending 7.5 of 8.1 Mbit/s with capacity 11 (< 1.5x): low, but
        // held for HEADROOM_MIN_ON and HEADROOM_LOW_FOR.
        for s in 1..15 {
            assert!(h.step(&tick(at(s), Some(11000), Some(7500), 8124)), "{s}");
        }
        assert!(!h.step(&tick(at(15), Some(11000), Some(7500), 8124)));
        // Room comes back for a tick: the low timer restarts.
        let mut h = Headroom::default();
        assert!(h.step(&tick(at(0), Some(23000), Some(5000), 4062)));
        for s in 1..20 {
            let cap = if s == 12 { 30000 } else { 11000 };
            assert!(h.step(&tick(at(s), Some(cap), Some(7500), 8124)), "{s}");
        }
    }

    #[test]
    fn headroom_ends_at_once_on_a_cut_or_cap() {
        let t0 = Instant::now();
        let mut h = Headroom::default();
        assert!(h.step(&tick(t0, Some(23000), Some(5000), 4062)));
        let mut t = tick(t0 + Duration::from_secs(1), Some(30000), Some(5000), 8124);
        t.last_cut = Some(t0);
        assert!(!h.step(&t));
        let mut h = Headroom::default();
        assert!(h.step(&tick(t0, Some(23000), Some(5000), 4062)));
        let mut t = tick(t0 + Duration::from_secs(1), Some(30000), Some(5000), 8124);
        t.cap_kbps = Some(5000);
        assert!(!h.step(&t));
        // No bitrate yet: out.
        assert!(!Headroom::default().step(&tick(t0, Some(30000), None, 0)));
    }

    #[test]
    fn headroom_ceiling_never_passes_best() {
        let mut q = VideoQoS::default();
        assert_eq!(q.max_ratio(BR_SPEED), BR_SPEED);
        q.headroom.on_since = Some(Instant::now());
        assert_eq!(q.max_ratio(BR_SPEED), BR_SPEED * 2.0);
        assert_eq!(q.max_ratio(BR_BALANCED), BR_BEST.min(BR_BALANCED * 2.0));
        assert_eq!(q.max_ratio(BR_BEST), BR_BEST);
        // A custom ratio above Best keeps its own value.
        assert_eq!(q.max_ratio(3.0), 3.0);
    }

    #[test]
    fn remembered_cap_is_applied_to_the_same_peer() {
        let mut q = VideoQoS::default();
        q.on_connection_open(1);
        LINK_MEMORY
            .lock()
            .unwrap()
            .insert("192.0.2.7".into(), (Instant::now(), 700));
        q.link_peer("192.0.2.8");
        assert_eq!(q.link_cap_kbps(), None);
        q.link_peer("192.0.2.7");
        assert_eq!(q.link_cap_kbps(), Some(700));
        LINK_MEMORY.lock().unwrap().remove("192.0.2.7");
    }
}
