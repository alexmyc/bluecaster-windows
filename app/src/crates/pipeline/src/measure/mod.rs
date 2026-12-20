//! Developer > Measurements in the encode threads: what goes to the
//! headphones (the stream's own source or a test signal, as the capture
//! delivers it) through the channel options of the "source" signal (swap,
//! antiphase of the right channel, mono, in that order), and the last
//! samples of it kept for the spectrum the window shows.
//!
//! Beside it the output: what a recorder (a microphone at the headphones,
//! through any recording device of Windows) hears, kept the same way. Both
//! rings know when their newest sample came, so [`analyse`] finds how much
//! later the output hears the input ([`analysis::delay`]) and compares the
//! two spectra at the same moment.
//!
//! Process-wide: one stream plays at a time. Both cost nothing while off
//! (one atomic load per round). The A2DP and LE encode threads call
//! [`process`] on every round of captured audio before converting it; a
//! voice link's encoder feeds a [`Keeper`] of the input, the recorder's
//! capture one of the output.

pub mod analysis;

use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

pub use analysis::{Spectrum, fft_len, spectrum};

use crate::convert::SampleType;

const SWAP: u8 = 1;
const INVERT: u8 = 2;
const MONO: u8 = 4;
/// The options are on (all three may be off: the source as it is)
const ON: u8 = 8;

static TRANSFORM: AtomicU8 = AtomicU8::new(0);
/// Until when (µs, [`now_us`]) the samples are kept: the window asks for
/// the spectrum again and again while it shows it
static KEEP_UNTIL_US: AtomicU64 = AtomicU64::new(0);
static INPUT: Mutex<Ring> = Mutex::new(Ring::new());
static OUTPUT: Mutex<Ring> = Mutex::new(Ring::new());
/// The last delay found and when (µs): it is looked for once a second
static DELAY: Mutex<(u64, Option<analysis::Delay>)> = Mutex::new((0, None));

/// The samples kept: a ring of the last [`KEPT`] stereo frames (2.7 s at
/// 96 kHz: the longest delay looked for and the window it is looked in)
pub const KEPT: usize = 1 << 18;
/// How long the samples are kept after the last ask
const KEEP_HOLD_US: u64 = 2_000_000;
/// A ring whose newest sample is older than this holds nothing playing
const FRESH_US: u64 = 500_000;
/// How often the delay is looked for again
const DELAY_EVERY_US: u64 = 1_000_000;
/// The FFT's length, shortest and longest (a power of two between)
pub const MIN_FFT_LEN: usize = 1_024;
pub const MAX_FFT_LEN: usize = 16_384;
/// The spectrum's bands (log spaced, from [`LOW_HZ`] up to half the
/// highest rate: 48 kHz for a 96 kHz stream), fewest and most
pub const MIN_BANDS: usize = 16;
pub const MAX_BANDS: usize = 512;
pub const LOW_HZ: f64 = 20.0;
/// The floor of every level (dBFS)
pub const FLOOR_DB: f64 = -120.0;

/// The last [`KEPT`] frames of one side, oldest overwritten
struct Ring {
    rate: u32,
    frames: Vec<[f32; 2]>,
    pos: usize,
    /// Frames put in since the rate was set
    total: u64,
    /// When the newest frame came (µs)
    at_us: u64,
}

impl Ring {
    const fn new() -> Ring {
        Ring { rate: 0, frames: Vec::new(), pos: 0, total: 0, at_us: 0 }
    }

    /// Ready for frames at `rate` (emptied when it changes)
    fn ready(&mut self, rate: u32) {
        if self.rate != rate || self.frames.len() != KEPT {
            *self = Ring { rate, frames: vec![[0.0; 2]; KEPT], pos: 0, total: 0, at_us: 0 };
        }
    }

    fn push(&mut self, f: [f32; 2]) {
        self.frames[self.pos] = f;
        self.pos = (self.pos + 1) % KEPT;
        self.total += 1;
    }

    fn held(&self) -> usize {
        (self.total as usize).min(self.frames.len())
    }

    /// Something came lately
    fn fresh(&self, now: u64) -> bool {
        self.held() > 0 && now.saturating_sub(self.at_us) < FRESH_US
    }

    /// The `n` frames (at most those held) before the newest `skip`, oldest first
    fn last(&self, n: usize, skip: usize) -> Vec<[f32; 2]> {
        let held = self.held();
        let skip = skip.min(held);
        let n = n.min(held - skip);
        let len = self.frames.len();
        let start = (self.pos + len - skip - n) % len;
        (0..n).map(|i| self.frames[(start + i) % len]).collect()
    }

    /// What [`analyse`] takes of it: (rate, frames, when the newest came)
    fn copy(&self, n: usize) -> analysis::Side {
        analysis::Side { rate: self.rate, frames: self.last(n, 0), end_us: self.at_us }
    }
}

/// Microseconds on a steady clock (since the first call)
pub fn now_us() -> u64 {
    static BASE: OnceLock<Instant> = OnceLock::new();
    BASE.get_or_init(Instant::now).elapsed().as_micros() as u64
}

/// The options of the "source" signal: Some (all three may be off) while
/// it plays, None: the audio passes untouched
pub fn set_transform(t: Option<(bool, bool, bool)>) {
    TRANSFORM.store(bits_of(t), Ordering::Relaxed);
}

fn bits_of(t: Option<(bool, bool, bool)>) -> u8 {
    t.map_or(0, |(swap, invert, mono)| {
        ON | if swap { SWAP } else { 0 } | if invert { INVERT } else { 0 } | if mono { MONO } else { 0 }
    })
}

/// Whether the options of the "source" signal are on
pub fn transform_on() -> bool {
    TRANSFORM.load(Ordering::Relaxed) & ON != 0
}

/// Keep the samples for a while (the window asks for the spectrum)
pub fn keep_samples() {
    KEEP_UNTIL_US.store(now_us() + KEEP_HOLD_US, Ordering::Relaxed);
}

fn keeping() -> bool {
    let until = KEEP_UNTIL_US.load(Ordering::Relaxed);
    until != 0 && now_us() < until
}

/// Whether [`process`] would do anything (a caller without a buffer of
/// its own copies the round only then)
pub fn active() -> bool {
    let bits = TRANSFORM.load(Ordering::Relaxed);
    (bits & ON != 0 && bits != ON) || keeping()
}

/// One round of captured audio (interleaved, `in_ch` channels of `t`, at
/// `rate`): through the options when they are on (front left and right),
/// kept as the input when the window asks
pub fn process(raw: &mut [u8], t: SampleType, in_ch: usize, rate: u32) {
    let bits = TRANSFORM.load(Ordering::Relaxed);
    let keep = keeping();
    if (bits & ON == 0 || bits == ON) && !keep {
        return;
    }
    if !keep {
        apply(raw, t, in_ch, bits, None);
        return;
    }
    // Through a Keeper of this encode thread: it never waits for the
    // window's copy of the ring (the frames wait for the next round)
    thread_local! {
        static INPUT_KEEPER: std::cell::RefCell<(Keeper, Vec<[f32; 2]>)> =
            std::cell::RefCell::new((Keeper::new(Side::Input), Vec::new()));
    }
    INPUT_KEEPER.with_borrow_mut(|(keeper, frames)| {
        frames.clear();
        apply(raw, t, in_ch, bits, Some(frames));
        keeper.keep(rate, frames);
    });
}

/// Which ring a [`Keeper`] fills
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    /// What goes to the codec
    Input,
    /// What the recorder hears
    Output,
}

/// Keeps frames for the window from a thread that must not wait (the
/// Bluetooth thread, a capture thread): while the window reads the ring,
/// the frames wait here and go in with the next ones, so the ring's time
/// stays whole
pub struct Keeper {
    side: Side,
    waiting: Vec<[f32; 2]>,
    scratch: Vec<[f32; 2]>,
}

impl Keeper {
    pub fn new(side: Side) -> Keeper {
        Keeper { side, waiting: Vec::new(), scratch: Vec::new() }
    }

    /// Frames at `rate` that came just now
    pub fn keep(&mut self, rate: u32, frames: &[[f32; 2]]) {
        if !keeping() {
            self.waiting.clear();
            return;
        }
        let ring = match self.side {
            Side::Input => &INPUT,
            Side::Output => &OUTPUT,
        };
        let Ok(mut m) = ring.try_lock() else {
            // At most a ring's worth waits
            if self.waiting.len() + frames.len() <= KEPT {
                self.waiting.extend_from_slice(frames);
            }
            return;
        };
        m.ready(rate);
        for &f in self.waiting.iter().chain(frames) {
            m.push(f);
        }
        m.at_us = now_us();
        self.waiting.clear();
    }

    /// A voice link's mono samples (both channels)
    pub fn keep_mono(&mut self, rate: u32, samples: &[i16]) {
        let mut scratch = std::mem::take(&mut self.scratch);
        scratch.clear();
        scratch.extend(samples.iter().map(|&s| {
            let v = f32::from(s) / 32_768.0;
            [v, v]
        }));
        self.keep(rate, &scratch);
        self.scratch = scratch;
    }
}

/// [`process`] with the options `bits`, keeping the frames in `kept`
fn apply(raw: &mut [u8], t: SampleType, in_ch: usize, bits: u8, mut kept: Option<&mut Vec<[f32; 2]>>) {
    let frame = in_ch * t.bytes();
    if frame == 0 {
        return;
    }
    for f in raw.chunks_exact_mut(frame) {
        let l = read(f, 0, t);
        let r = if in_ch > 1 { read(f, 1, t) } else { l };
        let (mut l2, mut r2) = (l, r);
        if bits & SWAP != 0 {
            std::mem::swap(&mut l2, &mut r2);
        }
        if bits & INVERT != 0 {
            r2 = -r2;
        }
        if bits & MONO != 0 {
            let m = (l2 + r2) / 2.0;
            (l2, r2) = (m, m);
        }
        if in_ch > 1 && (l2, r2) != (l, r) {
            write(f, 0, t, l2);
            write(f, 1, t, r2);
        }
        if let Some(m) = kept.as_mut() {
            m.push([l2, r2]);
        }
    }
}

fn read(f: &[u8], c: usize, t: SampleType) -> f32 {
    let b = t.bytes();
    let s = &f[c * b..c * b + b];
    match t {
        SampleType::F32 => f32::from_le_bytes([s[0], s[1], s[2], s[3]]),
        SampleType::I16 => f32::from(i16::from_le_bytes([s[0], s[1]])) / 32_768.0,
        SampleType::I32 => (f64::from(i32::from_le_bytes([s[0], s[1], s[2], s[3]])) / 2_147_483_648.0) as f32,
    }
}

fn write(f: &mut [u8], c: usize, t: SampleType, v: f32) {
    let b = t.bytes();
    let s = &mut f[c * b..c * b + b];
    match t {
        SampleType::F32 => s.copy_from_slice(&v.to_le_bytes()),
        SampleType::I16 => s.copy_from_slice(&((v.clamp(-1.0, 1.0) * 32_767.0) as i16).to_le_bytes()),
        SampleType::I32 => s.copy_from_slice(&((f64::from(v.clamp(-1.0, 1.0)) * 2_147_483_647.0) as i32).to_le_bytes()),
    }
}

/// What the window shows: the spectra of the input and of the output (None:
/// nothing came lately) and how much later the output hears the input
#[derive(Debug, Clone, PartialEq)]
pub struct Analysis {
    pub input: Option<Spectrum>,
    pub output: Option<Spectrum>,
    pub delay: Option<analysis::Delay>,
}

/// The spectra in `bands` bands from FFTs of `fft_len` frames (see
/// [`fft_len`]) on one grid of bands (up to half the higher rate). With both
/// sides playing and the delay found, the input's FFT ends that much before
/// the output's: both show the same moment of the sound.
pub fn analyse(bands: usize, fft_len: usize) -> Analysis {
    let n = analysis::fft_len(fft_len);
    let now = now_us();
    // The newest frames, and what the delay needs (the whole ring) once a second
    let due = {
        let d = DELAY.lock().unwrap_or_else(|e| e.into_inner());
        now.saturating_sub(d.0) >= DELAY_EVERY_US
    };
    let (input, input_all) = {
        let m = INPUT.lock().unwrap_or_else(|e| e.into_inner());
        let fresh = m.fresh(now);
        (fresh.then(|| (m.rate, m.at_us, m.total)), (fresh && due).then(|| m.copy(KEPT)))
    };
    let (output, output_all) = {
        let m = OUTPUT.lock().unwrap_or_else(|e| e.into_inner());
        let fresh = m.fresh(now);
        (fresh.then(|| m.copy(n)), (fresh && due).then(|| m.copy(KEPT)))
    };
    let delay = {
        let mut d = DELAY.lock().unwrap_or_else(|e| e.into_inner());
        if input.is_none() || output.is_none() {
            *d = (0, None);
        } else if let (Some(i), Some(o)) = (&input_all, &output_all) {
            *d = (now, analysis::delay(i, o));
        }
        d.1
    };
    let high = f64::from(input.map_or(0, |i| i.0).max(output.as_ref().map_or(0, |o| o.rate))) / 2.0;
    // The input as it was `delay` before the output's newest frame
    let input = input.map(|(rate, at_us, _)| {
        let skip = match (&output, delay) {
            (Some(o), Some(d)) => {
                let back_us = at_us as f64 - (o.end_us as f64 - d.ms * 1_000.0);
                (back_us.max(0.0) * f64::from(rate) / 1e6) as usize
            }
            _ => 0,
        };
        let m = INPUT.lock().unwrap_or_else(|e| e.into_inner());
        // Not that much held yet (the ring started again, at another
        // rate, say): the newest frames
        let skip = if skip + n <= m.held() { skip } else { 0 };
        let frames = m.last(n, skip);
        drop(m);
        spectrum(rate, &frames, bands, high)
    });
    let output = output.map(|o| spectrum(o.rate, &o.frames, bands, high));
    Analysis { input, output, delay }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_options_turn_the_channels_in_place() {
        // (Not through the process-wide options: other tests encode meanwhile)
        let mut kept = Vec::new();
        let mut raw: Vec<u8> = [0.5f32, 0.25].iter().flat_map(|v| v.to_le_bytes()).collect();
        apply(&mut raw, SampleType::F32, 2, bits_of(Some((true, true, false))), Some(&mut kept));
        let out: Vec<f32> = raw.chunks(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
        assert_eq!(out, [0.25, -0.5]);
        assert_eq!(kept, [[0.25, -0.5]]);
        // Antiphase and mono: silence
        let mut raw: Vec<u8> = [1000i16, 1000].iter().flat_map(|v| v.to_le_bytes()).collect();
        apply(&mut raw, SampleType::I16, 2, bits_of(Some((false, true, true))), None);
        assert_eq!(raw, [0, 0, 0, 0]);
        // On with no option: the source as it is
        let mut raw = vec![1, 2, 3, 4];
        apply(&mut raw, SampleType::I16, 2, bits_of(Some((false, false, false))), None);
        assert_eq!(raw, [1, 2, 3, 4]);
    }

    #[test]
    fn a_ring_gives_its_newest_frames_and_those_before_them() {
        let mut m = Ring::new();
        m.ready(8_000);
        for i in 0..10 {
            m.push([i as f32, 0.0]);
        }
        let firsts = |v: Vec<[f32; 2]>| v.iter().map(|f| f[0] as i32).collect::<Vec<_>>();
        assert_eq!(firsts(m.last(3, 0)), [7, 8, 9]);
        assert_eq!(firsts(m.last(3, 2)), [5, 6, 7]);
        // No more than it holds
        assert_eq!(firsts(m.last(20, 8)), [0, 1]);
        assert!(m.last(5, 50).is_empty());
        // Round the end of the ring
        for i in 10..KEPT + 5 {
            m.push([i as f32, 0.0]);
        }
        assert_eq!(firsts(m.last(2, 0)), [KEPT as i32 + 3, KEPT as i32 + 4]);
        assert_eq!(m.held(), KEPT);
    }
}
