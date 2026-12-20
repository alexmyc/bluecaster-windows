//! Restarting the A2DP stream once after the link lost much of the audio.
//!
//! Some headphones grow their playout buffer on their own after heavy loss
//! and keep the delay for minutes while sound plays (Realme Buds Air 8 Pro,
//! LHDC V5 low latency: 138 ms before walking away from the PC; after a
//! walk that lost more than half the audio, 527 ms on return, rising ~3 ms/s
//! to ~1095 with the link clean again, held, then trimmed back over ~11
//! min). A new stream starts their buffer from scratch, as reconnecting
//! does. So when a 10 s window lost [`DEFAULT_LOSS_PCT`] % of the audio or
//! more, the stream is suspended and started again once the link has been
//! clean for [`CLEAN`], at most once every [`MIN_GAP`]. A walk that lost up
//! to ~28 % brought no extra delay, so it stays below the threshold.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// The share of the audio lost over [`WINDOW`] that calls for a restart (%)
pub(crate) const DEFAULT_LOSS_PCT: u32 = 40;
/// The window the loss is measured over
const WINDOW: Duration = Duration::from_secs(10);
/// How long the link stays free of loss before the restart
const CLEAN: Duration = Duration::from_secs(5);
/// The least time between two restarts
const MIN_GAP: Duration = Duration::from_secs(30);
/// Packets a window needs for its share to count (1 s of LHDC V5, 2 s of AAC)
const MIN_PACKETS: u64 = 100;

#[derive(Debug)]
pub(crate) struct LossResync {
    /// [`DEFAULT_LOSS_PCT`] or BLUECASTER_RESYNC_LOSS_PCT; 0 = off
    pct: u32,
    /// (when, packets lost, packets made) over the last [`WINDOW`]
    samples: VecDeque<(Instant, u64, u64)>,
    /// The worst share of an episode not yet answered
    armed: Option<u32>,
    last_lost: u64,
    last_loss_at: Option<Instant>,
    last_resync: Option<Instant>,
}

impl LossResync {
    pub(crate) fn new(pct: u32) -> LossResync {
        LossResync {
            pct: pct.min(100),
            samples: VecDeque::new(),
            armed: None,
            last_lost: 0,
            last_loss_at: None,
            last_resync: None,
        }
    }

    /// [`DEFAULT_LOSS_PCT`], or the environment variable
    /// BLUECASTER_RESYNC_LOSS_PCT (1-100; 0 turns the restart off)
    pub(crate) fn from_env() -> LossResync {
        let pct = std::env::var("BLUECASTER_RESYNC_LOSS_PCT")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .unwrap_or(DEFAULT_LOSS_PCT);
        LossResync::new(pct)
    }

    pub(crate) fn pct(&self) -> u32 {
        self.pct
    }

    /// Takes the cumulative counters: `lost` = packets dropped in the send
    /// queue and by the controller, `made` = packets dropped in the send
    /// queue and handed to L2CAP. Some(worst share of the episode, %) when
    /// the stream should restart now.
    pub(crate) fn tick(&mut self, now: Instant, lost: u64, made: u64) -> Option<u32> {
        if self.pct == 0 {
            return None;
        }
        // A new stack's counters start again
        if let Some(&(_, l, m)) = self.samples.back()
            && (lost < l || made < m)
        {
            self.samples.clear();
            self.last_lost = lost;
        }
        if lost > self.last_lost {
            self.last_loss_at = Some(now);
        }
        self.last_lost = lost;
        self.samples.push_back((now, lost, made));
        while let Some(&(t, _, _)) = self.samples.front()
            && now.duration_since(t) > WINDOW
        {
            self.samples.pop_front();
        }
        if let Some(&(t0, l0, m0)) = self.samples.front() {
            let made_in = made - m0;
            if made_in >= MIN_PACKETS && now.duration_since(t0) >= WINDOW / 2 {
                let share = ((lost - l0) * 100 / made_in) as u32;
                if share >= self.pct {
                    if self.armed.is_none() {
                        tracing::info!(
                            "stream: {share}% of the audio lost over the last {} s; the stream restarts once the \
                             link is clean",
                            now.duration_since(t0).as_secs()
                        );
                    }
                    self.armed = Some(self.armed.map_or(share, |a| a.max(share)));
                }
            }
        }
        let worst = self.armed?;
        let clean = self.last_loss_at.is_none_or(|t| now.duration_since(t) >= CLEAN);
        let spaced = self.last_resync.is_none_or(|t| now.duration_since(t) >= MIN_GAP);
        if !(clean && spaced) {
            return None;
        }
        self.armed = None;
        self.last_resync = Some(now);
        self.samples.clear();
        Some(worst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feeds `secs` seconds in 200 ms ticks at `rate` packets a second, of
    /// which `loss_pct` % are lost; returns the restarts (tick time, share)
    #[allow(clippy::too_many_arguments)]
    fn run(
        r: &mut LossResync,
        t0: Instant,
        from_ms: u64,
        secs: u64,
        rate: u64,
        loss_pct: u64,
        lost: &mut u64,
        made: &mut u64,
    ) -> Vec<(u64, u32)> {
        let mut out = Vec::new();
        let per_tick = rate / 5;
        for i in 1..=secs * 5 {
            *made += per_tick;
            *lost += per_tick * loss_pct / 100;
            let ms = from_ms + i * 200;
            if let Some(s) = r.tick(t0 + Duration::from_millis(ms), *lost, *made) {
                out.push((ms, s));
            }
        }
        out
    }

    #[test]
    fn a_clean_link_never_restarts() {
        let mut r = LossResync::new(40);
        let (mut lost, mut made) = (0, 0);
        assert!(run(&mut r, Instant::now(), 0, 120, 100, 0, &mut lost, &mut made).is_empty());
    }

    #[test]
    fn a_moderate_loss_does_not_restart() {
        // The first walk away: ~28 % at worst, no extra delay afterwards
        let mut r = LossResync::new(40);
        let t0 = Instant::now();
        let (mut lost, mut made) = (0, 0);
        assert!(run(&mut r, t0, 0, 20, 100, 0, &mut lost, &mut made).is_empty());
        assert!(run(&mut r, t0, 20_000, 30, 100, 28, &mut lost, &mut made).is_empty());
        assert!(run(&mut r, t0, 50_000, 60, 100, 0, &mut lost, &mut made).is_empty());
    }

    #[test]
    fn a_heavy_loss_restarts_once_the_link_is_clean() {
        let mut r = LossResync::new(40);
        let t0 = Instant::now();
        let (mut lost, mut made) = (0, 0);
        assert!(run(&mut r, t0, 0, 20, 100, 0, &mut lost, &mut made).is_empty());
        // Not while the loss goes on
        assert!(run(&mut r, t0, 20_000, 40, 100, 60, &mut lost, &mut made).is_empty());
        let after = run(&mut r, t0, 60_000, 30, 100, 0, &mut lost, &mut made);
        assert_eq!(after.len(), 1, "{after:?}");
        let (ms, share) = after[0];
        // Five seconds after the last loss (at 60 s)
        assert_eq!(ms, 65_000);
        assert!(share >= 40, "{share}");
    }

    #[test]
    fn restarts_are_spaced() {
        let mut r = LossResync::new(40);
        let t0 = Instant::now();
        let (mut lost, mut made) = (0, 0);
        run(&mut r, t0, 0, 20, 100, 60, &mut lost, &mut made);
        let first = run(&mut r, t0, 20_000, 6, 100, 0, &mut lost, &mut made);
        assert_eq!(first.len(), 1);
        // Another episode right after: waits for MIN_GAP since the first
        run(&mut r, t0, 26_000, 12, 100, 60, &mut lost, &mut made);
        let second = run(&mut r, t0, 38_000, 30, 100, 0, &mut lost, &mut made);
        assert_eq!(second.len(), 1, "{second:?}");
        assert!(second[0].0 >= first[0].0 + MIN_GAP.as_millis() as u64, "{first:?} {second:?}");
    }

    #[test]
    fn off_at_zero() {
        let mut r = LossResync::new(0);
        let t0 = Instant::now();
        let (mut lost, mut made) = (0, 0);
        run(&mut r, t0, 0, 20, 100, 80, &mut lost, &mut made);
        assert!(run(&mut r, t0, 20_000, 30, 100, 0, &mut lost, &mut made).is_empty());
    }

    #[test]
    fn counters_that_start_again_are_no_loss() {
        let mut r = LossResync::new(40);
        let t0 = Instant::now();
        let (mut lost, mut made) = (5_000, 50_000);
        run(&mut r, t0, 0, 20, 100, 0, &mut lost, &mut made);
        // A new stack: both back near zero
        let (mut lost, mut made) = (0, 0);
        assert!(run(&mut r, t0, 20_000, 60, 100, 0, &mut lost, &mut made).is_empty());
    }

    #[test]
    fn a_short_window_does_not_count() {
        // Under MIN_PACKETS (AAC sends ~47 a second): a single lossy second
        // at the start of a stream is not an episode
        let mut r = LossResync::new(40);
        let t0 = Instant::now();
        let (mut lost, mut made) = (0, 0);
        assert!(run(&mut r, t0, 0, 1, 50, 100, &mut lost, &mut made).is_empty());
        assert!(run(&mut r, t0, 1_000, 30, 50, 0, &mut lost, &mut made).is_empty());
    }
}
