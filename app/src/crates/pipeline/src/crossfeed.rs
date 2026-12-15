//! Crossfeed for headphones (issue #699): each ear also hears the other
//! channel, low-passed and quieter, as it would from a pair of speakers.
//! Hard-panned recordings then stop sounding stuck inside one ear.
//!
//! The filter is a first-order low-pass at the preset's cut frequency. The
//! opposite channel goes in through it at `k`, and the same low-passed
//! part of the channel's own signal comes out again:
//!
//! ```text
//! L' = L + k * (LP(R) - LP(L))
//! R' = R + k * (LP(L) - LP(R))
//! ```
//!
//! Audio that is the same on both sides (mono, a centred voice) passes
//! unchanged. Below the cut frequency the opposite channel arrives
//! `feed` dB under the channel's own, delayed by the low-pass's group delay
//! (about 0.2 ms at 700 Hz). Above it, the channels stay apart. The presets
//! take their cut frequency and feed level from bs2b's well-known ones.
//!
//! Like the EQ, the control side sets a [`CrossfeedHandle`] and the encode
//! thread's [`CrossfeedProcessor`] picks the change up at its next block
//! without a lock or an allocation. Turning it on, off or to another
//! strength fades over [`FADE_MS`], so the change does not click. Off, the
//! encode thread does not call it and the audio stays bit for bit as it
//! was.

use std::f64::consts::PI;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

/// How long a change of strength takes (ms)
pub const FADE_MS: f64 = 30.0;

/// One crossfeed setting: the cut frequency and how far under the
/// channel's own the opposite one arrives below it
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CrossfeedSettings {
    /// Hz, 300..=2000
    pub cut_hz: u16,
    /// dB in tenths, 10..=150 (1 to 15 dB)
    pub feed_tenths_db: u16,
}

impl CrossfeedSettings {
    /// Stronger than bs2b's presets: 1000 Hz, 2 dB
    pub const VERY_STRONG: CrossfeedSettings = CrossfeedSettings { cut_hz: 1000, feed_tenths_db: 20 };
    /// Stronger than bs2b's presets: 700 Hz, 3 dB
    pub const STRONG: CrossfeedSettings = CrossfeedSettings { cut_hz: 700, feed_tenths_db: 30 };
    /// bs2b's default: 700 Hz, 4.5 dB
    pub const DEFAULT: CrossfeedSettings = CrossfeedSettings { cut_hz: 700, feed_tenths_db: 45 };
    /// Chu Moy's: 700 Hz, 6 dB
    pub const CHU_MOY: CrossfeedSettings = CrossfeedSettings { cut_hz: 700, feed_tenths_db: 60 };
    /// Jan Meier's: 650 Hz, 9.5 dB
    pub const JAN_MEIER: CrossfeedSettings = CrossfeedSettings { cut_hz: 650, feed_tenths_db: 95 };

    fn clamped(self) -> CrossfeedSettings {
        CrossfeedSettings { cut_hz: self.cut_hz.clamp(300, 2000), feed_tenths_db: self.feed_tenths_db.clamp(10, 150) }
    }

    fn pack(self) -> u32 {
        (u32::from(self.cut_hz) << 16) | u32::from(self.feed_tenths_db)
    }

    fn unpack(v: u32) -> Option<CrossfeedSettings> {
        (v != 0).then_some(CrossfeedSettings { cut_hz: (v >> 16) as u16, feed_tenths_db: (v & 0xffff) as u16 })
    }

    /// How much of the opposite channel's low-passed part goes in (0..0.5):
    /// with `r` the feed as a ratio, `k = r / (1 + r)`, so below the cut
    /// the channel's own comes out at `1 - k` and the opposite at `k`
    fn k(self) -> f64 {
        let r = 10f64.powf(-f64::from(self.feed_tenths_db) / 200.0);
        r / (1.0 + r)
    }
}

/// The crossfeed in force, shared by the control side and the encode
/// threads: None is off
#[derive(Clone, Debug, Default)]
pub struct CrossfeedHandle(Arc<AtomicU32>);

impl CrossfeedHandle {
    pub fn set(&self, settings: Option<CrossfeedSettings>) {
        self.0.store(settings.map_or(0, |s| s.clamped().pack()), Ordering::Release);
    }

    pub fn get(&self) -> Option<CrossfeedSettings> {
        CrossfeedSettings::unpack(self.0.load(Ordering::Acquire))
    }
}

/// The crossfeed on an encode thread, for interleaved stereo at one rate
pub struct CrossfeedProcessor {
    handle: CrossfeedHandle,
    seen: u32,
    sample_rate: f64,
    /// The low-pass's coefficient (y += a * (x - y))
    a: f64,
    /// Each channel's low-passed signal
    lp: [f64; 2],
    /// What `k` is now and what it fades to
    k_now: f64,
    k_to: f64,
    /// How far `k` moves a sample while it fades
    k_step: f64,
}

impl CrossfeedProcessor {
    pub fn new(handle: CrossfeedHandle, sample_rate: u32) -> CrossfeedProcessor {
        let mut p = CrossfeedProcessor {
            handle,
            // Picks the setting up on the first block
            seen: u32::MAX,
            sample_rate: f64::from(sample_rate.max(1)),
            a: 0.0,
            lp: [0.0; 2],
            k_now: 0.0,
            k_to: 0.0,
            k_step: 0.0,
        };
        p.refresh();
        p
    }

    /// Whether the crossfeed changes the audio now (on, or still fading
    /// out). Takes a changed setting first.
    pub fn active(&mut self) -> bool {
        self.refresh();
        self.k_now > 0.0 || self.k_to > 0.0
    }

    fn refresh(&mut self) {
        let v = self.handle.0.load(Ordering::Acquire);
        if v == self.seen {
            return;
        }
        self.seen = v;
        let was_on = self.k_now > 0.0;
        match CrossfeedSettings::unpack(v) {
            Some(s) => {
                // A fade out still running keeps its cut frequency
                self.a = 1.0 - (-2.0 * PI * f64::from(s.cut_hz) / self.sample_rate).exp();
                self.k_to = s.k();
                if !was_on {
                    self.lp = [0.0; 2];
                }
            }
            None => self.k_to = 0.0,
        }
        let fade = (FADE_MS / 1000.0 * self.sample_rate).max(1.0);
        self.k_step = (self.k_to - self.k_now).abs().max(0.05) / fade;
    }

    /// Interleaved stereo, in place. Call only while
    /// [`CrossfeedProcessor::active`].
    pub fn process(&mut self, buf: &mut [f32]) {
        let a = self.a;
        let [mut lp_l, mut lp_r] = self.lp;
        let (mut k, to, step) = (self.k_now, self.k_to, self.k_step);
        for frame in buf.as_chunks_mut::<2>().0 {
            if k != to {
                k = if k < to { (k + step).min(to) } else { (k - step).max(to) };
            }
            let (l, r) = (f64::from(frame[0]), f64::from(frame[1]));
            lp_l += a * (l - lp_l);
            lp_r += a * (r - lp_r);
            let d = k * (lp_r - lp_l);
            frame[0] = (l + d) as f32;
            frame[1] = (r - d) as f32;
        }
        // Denormals once the input goes silent
        let flush = |v: f64| if v.abs() < 1e-20 { 0.0 } else { v };
        self.lp = [flush(lp_l), flush(lp_r)];
        self.k_now = k;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(rate: f64, freq: f64, frames: usize, left: f64, right: f64) -> Vec<f32> {
        (0..frames)
            .flat_map(|n| {
                let v = (2.0 * PI * freq * n as f64 / rate).sin();
                [(v * left) as f32, (v * right) as f32]
            })
            .collect()
    }

    fn peak(buf: &[f32], channel: usize, skip: usize) -> f64 {
        buf.as_chunks::<2>().0.iter().skip(skip).map(|f| f64::from(f[channel].abs())).fold(0.0, f64::max)
    }

    fn db(x: f64) -> f64 {
        20.0 * x.log10()
    }

    fn on(s: CrossfeedSettings, rate: u32) -> CrossfeedProcessor {
        let h = CrossfeedHandle::default();
        h.set(Some(s));
        CrossfeedProcessor::new(h, rate)
    }

    #[test]
    fn off_is_inactive() {
        let h = CrossfeedHandle::default();
        let mut p = CrossfeedProcessor::new(h.clone(), 48_000);
        assert!(!p.active());
        h.set(Some(CrossfeedSettings::DEFAULT));
        assert!(p.active());
        assert_eq!(h.get(), Some(CrossfeedSettings::DEFAULT));
        let mut buf = vec![0.0f32; 2 * 48_000 / 10];
        p.process(&mut buf);
        h.set(None);
        // Fades out first
        assert!(p.active());
        p.process(&mut buf);
        assert!(!p.active());
    }

    #[test]
    fn mono_passes_unchanged() {
        let mut p = on(CrossfeedSettings::DEFAULT, 48_000);
        let src = tone(48_000.0, 200.0, 4800, 0.5, 0.5);
        let mut buf = src.clone();
        p.process(&mut buf);
        for (a, b) in buf.iter().zip(&src) {
            assert!((a - b).abs() < 1e-6);
        }
    }

    /// A tone on the left only: under the cut frequency the right side gets
    /// it `feed` dB under the left's; far above, almost nothing
    #[test]
    fn feed_level_below_the_cut() {
        for rate in [44_100u32, 48_000, 96_000] {
            let r = f64::from(rate);
            for s in [
                CrossfeedSettings::VERY_STRONG,
                CrossfeedSettings::STRONG,
                CrossfeedSettings::DEFAULT,
                CrossfeedSettings::CHU_MOY,
                CrossfeedSettings::JAN_MEIER,
            ] {
                let mut p = on(s, rate);
                // Past the fade-in
                let frames = rate as usize;
                let mut low = tone(r, 50.0, frames, 0.5, 0.0);
                p.process(&mut low);
                let feed = db(peak(&low, 0, frames / 2) / peak(&low, 1, frames / 2));
                let want = f64::from(s.feed_tenths_db) / 10.0;
                assert!((feed - want).abs() < 0.3, "{rate} Hz, {s:?}: feed {feed:.2} dB");

                let mut p = on(s, rate);
                let mut high = tone(r, 10_000.0, frames, 0.5, 0.0);
                p.process(&mut high);
                // First order: far above the cut the feed falls as cut / f
                let r_feed = 10f64.powf(-want / 20.0);
                let expected = db(r_feed / (1.0 + r_feed) * f64::from(s.cut_hz) / 10_000.0);
                let leak = db(peak(&high, 1, frames / 2) / 0.5);
                assert!(leak < expected + 1.0 && leak < -25.0, "{rate} Hz, {s:?}: {leak:.1} dB at 10 kHz");
                let own = db(peak(&high, 0, frames / 2) / 0.5);
                assert!(own.abs() < 0.5, "{rate} Hz, {s:?}: own side {own:.2} dB at 10 kHz");
            }
        }
    }

    #[test]
    fn strength_changes_fade() {
        let h = CrossfeedHandle::default();
        h.set(Some(CrossfeedSettings::DEFAULT));
        let mut p = CrossfeedProcessor::new(h.clone(), 48_000);
        let mut buf = tone(48_000.0, 100.0, 48_000, 0.5, 0.0);
        p.process(&mut buf);
        // Off: the right side's feed fades instead of stopping at once
        h.set(None);
        assert!(p.active());
        let mut buf = tone(48_000.0, 100.0, 480, 0.5, 0.0);
        p.process(&mut buf);
        let first = buf[1].abs().max(buf[3].abs());
        assert!(first > 0.0, "still fading");
        let mut rest = tone(48_000.0, 100.0, 4800, 0.5, 0.0);
        p.process(&mut rest);
        assert!(rest.as_chunks::<2>().0.iter().skip(2400).all(|f| f[1] == 0.0));
        assert!(!p.active());
    }

    #[test]
    fn settings_are_held_to_their_ranges() {
        let h = CrossfeedHandle::default();
        h.set(Some(CrossfeedSettings { cut_hz: 10, feed_tenths_db: 999 }));
        assert_eq!(h.get(), Some(CrossfeedSettings { cut_hz: 300, feed_tenths_db: 150 }));
        h.set(None);
        assert_eq!(h.get(), None);
    }
}
