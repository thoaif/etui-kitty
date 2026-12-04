//! Backpressure from kitty. The renderer follows every frame with a graphics query, and
//! kitty answers it only once it has processed everything before it. At most
//! `max_in_flight` frames go unanswered. Further passes wait while input keeps
//! accumulating, so the next frame shows the newest state.
//!
//! Until the terminal has answered once, the pacer gives up on a frame after 1 s, and
//! three such timeouts in a row turn pacing off, for a terminal that never answers. Once
//! the terminal has answered, the pacer waits up to 5 s per frame for a terminal that has
//! stalled (it is stopped, or the link is slow). Pacing stays on, so no frames queue up
//! while the terminal is away.

use std::collections::VecDeque;
use std::io::Write as _;
use std::time::{Duration, Instant};

/// Ack ids cycle through this many values. The number is limited because `Caps::absorb`
/// stores every reply id.
pub const RING: u32 = 16;
/// Timeouts in a row, before any answer, after which pacing turns itself off.
const MAX_TIMEOUTS: u32 = 3;
/// How long a frame may go unanswered before the terminal has ever answered.
const FIRST_TIMEOUT: Duration = Duration::from_secs(1);
/// How long a frame may go unanswered once the terminal has answered. A lost reply must
/// not freeze the UI for longer than this.
const STALL_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub struct AckPacer {
    base: u32,
    seq: u32,
    in_flight: VecDeque<(u32, Instant)>,
    max_in_flight: usize,
    timeouts: u32,
    /// True once the terminal has answered at least one query.
    answered: bool,
    enabled: bool,
}

impl AckPacer {
    pub fn new(pid: u32, max_in_flight: usize, enabled: bool) -> Self {
        Self {
            base: 0x4555_0000 + (pid & 0x7fff) * RING,
            seq: 0,
            in_flight: VecDeque::new(),
            max_in_flight: max_in_flight.max(1),
            timeouts: 0,
            answered: false,
            enabled,
        }
    }

    /// `ETUI_ACK=0` turns pacing off. `ETUI_ACK_MAX` (default 2) is how many frames may be
    /// unanswered.
    pub fn from_env() -> Self {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let enabled = var("ETUI_ACK").is_none_or(|v| v != "0");
        let max = var("ETUI_ACK_MAX")
            .and_then(|v| v.parse().ok())
            .unwrap_or(2);
        Self::new(std::process::id(), max, enabled)
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn max_in_flight(&self) -> usize {
        self.max_in_flight
    }

    pub fn in_flight(&self) -> usize {
        self.in_flight.len()
    }

    /// True for one of our ack ids. The reply to one must not be treated as a graphics
    /// error.
    pub fn owns(&self, id: u32) -> bool {
        (self.base..self.base + RING).contains(&id)
    }

    /// Appends the ack query for the frame just encoded.
    pub fn trailer(&mut self, buf: &mut Vec<u8>, now: Instant) {
        if !self.enabled {
            return;
        }
        let id = self.base + self.seq % RING;
        self.seq = self.seq.wrapping_add(1);
        write!(buf, "\x1b_Gi={id},s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\").unwrap();
        self.in_flight.push_back((id, now));
    }

    /// kitty answered `id`, so it has caught up with that frame and every earlier one.
    /// Returns how long the answer took, or `None` for an unknown or expired id.
    pub fn on_ack(&mut self, id: u32) -> Option<Duration> {
        let i = self.in_flight.iter().position(|&(k, _)| k == id)?;
        let sent = self.in_flight[i].1;
        self.in_flight.drain(..=i);
        self.timeouts = 0;
        self.answered = true;
        Some(sent.elapsed())
    }

    fn timeout(&self) -> Duration {
        if self.answered {
            STALL_TIMEOUT
        } else {
            FIRST_TIMEOUT
        }
    }

    /// Expires unanswered frames older than the timeout. Returns true when another frame
    /// may go.
    pub fn ready(&mut self, now: Instant) -> bool {
        if !self.enabled {
            return true;
        }
        while let Some(&(id, t)) = self.in_flight.front() {
            if now.duration_since(t) < self.timeout() {
                break;
            }
            self.in_flight.pop_front();
            self.timeouts += 1;
            eprintln!(
                "[kitty] ack timeout id={id} after {:?} ({} in a row)",
                self.timeout(),
                self.timeouts
            );
            if !self.answered && self.timeouts >= MAX_TIMEOUTS {
                eprintln!("[kitty] pacing off");
                self.enabled = false;
                self.in_flight.clear();
                return true;
            }
        }
        self.in_flight.len() < self.max_in_flight
    }

    /// When a blocked pacer must be checked again, which is when the oldest frame times
    /// out.
    pub fn deadline(&self) -> Option<Instant> {
        if !self.enabled || self.in_flight.len() < self.max_in_flight {
            return None;
        }
        self.in_flight.front().map(|&(_, t)| t + self.timeout())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ack_ring_and_pop() {
        let mut p = AckPacer::new(3, 2, true);
        let t = Instant::now();
        let base = 0x4555_0000 + 3 * RING;
        let mut buf = Vec::new();
        p.trailer(&mut buf, t);
        assert_eq!(
            buf,
            format!("\x1b_Gi={base},s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\").into_bytes()
        );
        assert!(p.ready(t));
        p.trailer(&mut buf, t);
        assert!(!p.ready(t), "two unanswered frames");
        assert_eq!(p.deadline(), Some(t + Duration::from_secs(1)));
        // A reply for the second pops both.
        p.on_ack(base + 1);
        assert_eq!(p.in_flight(), 0);
        assert!(p.ready(t) && p.deadline().is_none());
        // Ids cycle through 16 values; replies for unknown ids are ignored.
        for _ in 0..30 {
            p.trailer(&mut Vec::new(), t);
            p.on_ack(0x1234);
            let (id, _) = *p.in_flight.back().unwrap();
            assert!(p.owns(id));
            p.on_ack(id);
        }
        assert_eq!(p.in_flight(), 0);
        assert!(!p.owns(base + RING) && !p.owns(base - 1));
    }

    #[test]
    fn ack_timeout_disables_after_3() {
        // A terminal that never answers: three timeouts of 1 s each, then pacing turns off.
        let mut p = AckPacer::new(1, 2, true);
        let t0 = Instant::now();
        let s = Duration::from_millis(1001);
        p.trailer(&mut Vec::new(), t0);
        p.trailer(&mut Vec::new(), t0);
        assert!(!p.ready(t0));
        assert_eq!(p.deadline(), Some(t0 + Duration::from_secs(1)));
        // Both time out: two timeouts, still on, and ready again.
        assert!(p.ready(t0 + s));
        assert_eq!(p.timeouts, 2);
        assert!(p.enabled());
        p.trailer(&mut Vec::new(), t0 + s);
        assert!(p.ready(t0 + s * 2));
        assert!(!p.enabled(), "the third timeout turns pacing off");
        let mut buf = Vec::new();
        p.trailer(&mut buf, t0);
        assert!(buf.is_empty(), "no queries once off");
        assert!(p.ready(t0) && p.deadline().is_none());
    }

    #[test]
    fn a_stalled_terminal_that_answered_before_is_waited_for() {
        let mut p = AckPacer::new(1, 2, true);
        let t0 = Instant::now();
        p.trailer(&mut Vec::new(), t0);
        let (id, _) = *p.in_flight.back().unwrap();
        p.on_ack(id);
        // Two frames go out, then the terminal stops reading.
        p.trailer(&mut Vec::new(), t0);
        p.trailer(&mut Vec::new(), t0);
        for ms in [1001, 2500, 4999] {
            assert!(
                !p.ready(t0 + Duration::from_millis(ms)),
                "still waiting at {ms} ms"
            );
        }
        assert_eq!(p.deadline(), Some(t0 + Duration::from_secs(5)));
        // It answers late: both are acknowledged and the next frame may go.
        let (last, _) = *p.in_flight.back().unwrap();
        p.on_ack(last);
        assert!(p.ready(t0 + Duration::from_millis(4999)));
        // A reply that never arrives costs 5 s, and pacing stays on.
        for k in 1..=4u32 {
            let t = t0 + Duration::from_secs(10 * u64::from(k));
            p.trailer(&mut Vec::new(), t);
            p.trailer(&mut Vec::new(), t);
            assert!(!p.ready(t));
            assert!(p.ready(t + Duration::from_millis(5001)));
        }
        assert!(p.enabled());
    }

    #[test]
    fn disabled_pacer_is_inert() {
        let mut p = AckPacer::new(1, 2, false);
        let mut buf = Vec::new();
        p.trailer(&mut buf, Instant::now());
        assert!(buf.is_empty() && p.ready(Instant::now()) && p.deadline().is_none());
    }
}
