//! Test signals for measurements: what the test tone plays when one is
//! chosen (Developer > Measurements, `--test-signal`; audio-capture plays
//! it), and the WAV files saved from them (the window saves them).
//!
//! A signal is written as text, the same in the CLI, the IPC and the
//! settings: `<kind>[:<params>][,level=<dB>][,ch=left|right|both][,swap][,invert][,mono]`.
//!
//! | Kind | Text | Plays |
//! |---|---|---|
//! | tone | `tone` | 1 kHz left, 1.5 kHz right (the test tone) |
//! | sine | `sine:1000` | one frequency on both channels |
//! | sweep | `sweep:20-20000:10` | a logarithmic sweep over the seconds given, then 0.5 s of silence, again |
//! | pink / white | `pink`, `white` | noise, the same on both channels |
//! | stereo noise | `pink:stereo`, `white:stereo` | noise, each channel its own (uncorrelated) |
//! | clicks | `clicks:500` | a 1 ms pulse every so many ms |
//! | ident | `ident` | every 2 s: one 1 kHz beep on the left, then two 1.5 kHz beeps on the right |
//! | beeps | `beeps:100:300` | a beep of so many ms every so many ms, each at a random pitch of 500 Hz to 2 kHz, at least 100 Hz from the one before |
//! | source | `source` | nothing: the stream's own source, through the options below (pipeline::measure) |
//!
//! `level` is the peak in dBFS (-60 to 0; default -6 for the tone, -12 for
//! the rest). After `ch`, in this order: `swap` exchanges the channels,
//! `invert` turns the right one's phase (antiphase), `mono` gives both the
//! average of the two (so `invert,mono` of a signal the same on both
//! channels is silence). Frequencies above 45 % of the sample rate are clamped, so a
//! sweep at 16 kHz stops at 7.2 kHz instead of aliasing. Every signal is
//! deterministic: the same text and rate give the same samples.

#![forbid(unsafe_code)]

use std::fmt;

/// Peak level limits (dBFS)
pub const LEVEL_MIN_DB: f64 = -60.0;
pub const LEVEL_MAX_DB: f64 = 0.0;
/// The default peak of every kind but the tone (dBFS)
pub const DEFAULT_LEVEL_DB: f64 = -12.0;
/// The tone's amplitude (the test tone's, -6 dBFS)
const TONE_AMPLITUDE: f64 = 0.5;
/// The highest frequency a signal names (half of 96 kHz)
pub const MAX_HZ: f64 = 48_000.0;
/// The highest frequency played, as a share of the sample rate
const MAX_SHARE: f64 = 0.45;
/// Silence after each sweep
const SWEEP_GAP_S: f64 = 0.5;
/// Fade in and out of a sweep or a beep (no clicks)
const RAMP_S: f64 = 0.005;
/// The ident cycle, its beeps and their gaps
const IDENT_CYCLE_S: f64 = 2.0;
const IDENT_BEEP_S: f64 = 0.15;
const IDENT_LEFT_HZ: f64 = 1000.0;
const IDENT_RIGHT_HZ: f64 = 1500.0;
/// When the right beeps of an ident cycle start
const IDENT_RIGHT_AT_S: [f64; 2] = [0.5, 0.8];
/// A click's length
const CLICK_S: f64 = 0.001;
/// The beeps' pitches (Hz) and the least step from one to the next
pub const BEEPS_LOW_HZ: f64 = 500.0;
pub const BEEPS_HIGH_HZ: f64 = 2_000.0;
pub const BEEPS_MIN_STEP_HZ: f64 = 100.0;

/// What a signal plays
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    Tone,
    Sine {
        hz: f64,
    },
    Sweep {
        from_hz: f64,
        to_hz: f64,
        seconds: f64,
    },
    /// Noise; `stereo`: each channel its own (uncorrelated), else the same
    Pink {
        stereo: bool,
    },
    White {
        stereo: bool,
    },
    Clicks {
        every_ms: u32,
    },
    Ident,
    /// A beep of `beep_ms` every `every_ms`, each at a random pitch (see
    /// [`BEEPS_LOW_HZ`])
    Beeps {
        beep_ms: u32,
        every_ms: u32,
    },
    /// What the stream plays anyway (its own source), through `swap`,
    /// `invert` and `mono`: nothing is generated (silence here)
    Source,
}

impl Kind {
    /// Every kind with its default parameters, in the order a picker shows
    pub const ALL: [Kind; 11] = [
        Kind::Tone,
        Kind::Sine { hz: 1000.0 },
        Kind::Sweep { from_hz: 20.0, to_hz: 20_000.0, seconds: 10.0 },
        Kind::Pink { stereo: false },
        Kind::Pink { stereo: true },
        Kind::White { stereo: false },
        Kind::White { stereo: true },
        Kind::Clicks { every_ms: 500 },
        Kind::Ident,
        Kind::Beeps { beep_ms: 100, every_ms: 300 },
        Kind::Source,
    ];

    /// The name in the text form
    pub fn name(self) -> &'static str {
        match self {
            Kind::Tone => "tone",
            Kind::Sine { .. } => "sine",
            Kind::Sweep { .. } => "sweep",
            Kind::Pink { stereo: false } => "pink",
            Kind::Pink { stereo: true } => "pink_stereo",
            Kind::White { stereo: false } => "white",
            Kind::White { stereo: true } => "white_stereo",
            Kind::Clicks { .. } => "clicks",
            Kind::Ident => "ident",
            Kind::Beeps { .. } => "beeps",
            Kind::Source => "source",
        }
    }
}

/// Which channels play it
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Channels {
    #[default]
    Both,
    Left,
    Right,
}

impl Channels {
    pub const ALL: [Channels; 3] = [Channels::Both, Channels::Left, Channels::Right];

    pub fn name(self) -> &'static str {
        match self {
            Channels::Both => "both",
            Channels::Left => "left",
            Channels::Right => "right",
        }
    }
}

/// A test signal (see the module's description)
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Signal {
    pub kind: Kind,
    /// Peak in dBFS; None: the kind's default
    pub level_db: Option<f64>,
    pub channels: Channels,
    /// Left and right exchanged
    pub swap: bool,
    /// The right channel's phase turned (antiphase)
    pub invert: bool,
    /// Both channels the average of the two
    pub mono: bool,
}

impl Default for Signal {
    fn default() -> Signal {
        Signal { kind: Kind::Tone, level_db: None, channels: Channels::Both, swap: false, invert: false, mono: false }
    }
}

fn number(s: &str, what: &str) -> Result<f64, String> {
    s.trim().parse::<f64>().ok().filter(|v| v.is_finite()).ok_or_else(|| format!("{what}: not a number ({s})"))
}

fn in_range(v: f64, lo: f64, hi: f64, what: &str) -> Result<f64, String> {
    if (lo..=hi).contains(&v) { Ok(v) } else { Err(format!("{what}: {v} is outside {lo} to {hi}")) }
}

impl Signal {
    /// From the text form (see the module's description), any case
    pub fn parse(text: &str) -> Result<Signal, String> {
        let text = text.trim().to_ascii_lowercase();
        let mut parts = text.split(',');
        let head = parts.next().unwrap_or_default().trim();
        let (name, params) = head.split_once(':').map_or((head, None), |(n, p)| (n, Some(p)));
        let kind = match (name, params) {
            ("tone", None) => Kind::Tone,
            ("sine", p) => Kind::Sine {
                hz: match p {
                    Some(p) => in_range(number(p, "sine")?, 10.0, MAX_HZ, "sine")?,
                    None => 1000.0,
                },
            },
            ("sweep", p) => {
                let (range, secs) = match p {
                    Some(p) => p.split_once(':').map_or((Some(p), None), |(r, s)| (Some(r), Some(s))),
                    None => (None, None),
                };
                let (from_hz, to_hz) = match range {
                    Some(r) => {
                        let (a, b) = r.split_once('-').ok_or_else(|| format!("sweep: <from>-<to> expected ({r})"))?;
                        (
                            in_range(number(a, "sweep")?, 10.0, MAX_HZ, "sweep")?,
                            in_range(number(b, "sweep")?, 10.0, MAX_HZ, "sweep")?,
                        )
                    }
                    None => (20.0, 20_000.0),
                };
                if from_hz >= to_hz {
                    return Err(format!("sweep: {from_hz} Hz is not below {to_hz} Hz"));
                }
                let seconds = match secs {
                    Some(s) => in_range(number(s, "sweep")?, 1.0, 60.0, "sweep seconds")?,
                    None => 10.0,
                };
                Kind::Sweep { from_hz, to_hz, seconds }
            }
            ("pink" | "pink_stereo", None) => Kind::Pink { stereo: name == "pink_stereo" },
            ("white" | "white_stereo", None) => Kind::White { stereo: name == "white_stereo" },
            ("pink", Some("stereo")) => Kind::Pink { stereo: true },
            ("white", Some("stereo")) => Kind::White { stereo: true },
            ("source", None) => Kind::Source,
            ("clicks", p) => Kind::Clicks {
                every_ms: match p {
                    Some(p) => in_range(number(p, "clicks")?, 10.0, 10_000.0, "clicks")?.round() as u32,
                    None => 500,
                },
            },
            ("ident", None) => Kind::Ident,
            ("beeps", p) => {
                let (len, every) = match p {
                    Some(p) => p.split_once(':').map_or((Some(p), None), |(a, b)| (Some(a), Some(b))),
                    None => (None, None),
                };
                let beep_ms = match len {
                    Some(v) => in_range(number(v, "beeps")?, 10.0, 2_000.0, "beep length")?.round() as u32,
                    None => 100,
                };
                let every_ms = match every {
                    Some(v) => in_range(number(v, "beeps")?, 20.0, 10_000.0, "beeps every")?.round() as u32,
                    None => (beep_ms * 3).max(300),
                };
                if beep_ms >= every_ms {
                    return Err(format!("beeps: a {beep_ms} ms beep does not fit every {every_ms} ms"));
                }
                Kind::Beeps { beep_ms, every_ms }
            }
            (n, Some(_)) if matches!(n, "pink" | "white") => {
                return Err(format!("{n} takes stereo or nothing"));
            }
            (n, Some(_)) if matches!(n, "tone" | "ident" | "source") => {
                return Err(format!("{n} takes no parameters"));
            }
            (n, _) => {
                return Err(format!(
                    "unknown signal \"{n}\" (tone, sine, sweep, pink, white, clicks, ident, beeps or source)"
                ));
            }
        };
        let mut signal = Signal { kind, ..Signal::default() };
        for opt in parts {
            match opt.trim() {
                "swap" => signal.swap = true,
                "invert" => signal.invert = true,
                "mono" => signal.mono = true,
                _ => {}
            }
            if matches!(opt.trim(), "swap" | "invert" | "mono") {
                continue;
            }
            let (key, value) = opt
                .split_once('=')
                .ok_or_else(|| format!("unknown option \"{}\" (level=, ch=, swap, invert or mono)", opt.trim()))?;
            match key.trim() {
                "level" => {
                    signal.level_db = Some(in_range(number(value, "level")?, LEVEL_MIN_DB, LEVEL_MAX_DB, "level")?);
                }
                "ch" => {
                    signal.channels = Channels::ALL
                        .into_iter()
                        .find(|c| c.name() == value.trim())
                        .ok_or_else(|| format!("ch: left, right or both ({value})"))?;
                }
                k => return Err(format!("unknown option \"{k}\" (level=, ch=, swap, invert or mono)")),
            }
        }
        Ok(signal)
    }

    /// The peak amplitude (0..1)
    pub fn amplitude(&self) -> f64 {
        match (self.level_db, self.kind) {
            (Some(db), _) => 10f64.powf(db / 20.0),
            (None, Kind::Tone) => TONE_AMPLITUDE,
            (None, _) => 10f64.powf(DEFAULT_LEVEL_DB / 20.0),
        }
    }

    /// The samples at `sample_rate`
    pub fn generator(&self, sample_rate: u32) -> SignalGen {
        SignalGen::new(*self, sample_rate)
    }
}

/// The text form, which [`Signal::parse`] reads back
impl fmt::Display for Signal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            Kind::Sine { hz } => write!(f, "sine:{hz}")?,
            Kind::Sweep { from_hz, to_hz, seconds } => write!(f, "sweep:{from_hz}-{to_hz}:{seconds}")?,
            Kind::Clicks { every_ms } => write!(f, "clicks:{every_ms}")?,
            Kind::Beeps { beep_ms, every_ms } => write!(f, "beeps:{beep_ms}:{every_ms}")?,
            Kind::Pink { stereo: true } => f.write_str("pink:stereo")?,
            Kind::White { stereo: true } => f.write_str("white:stereo")?,
            k => f.write_str(k.name())?,
        }
        if let Some(db) = self.level_db {
            write!(f, ",level={db}")?;
        }
        if self.channels != Channels::Both {
            write!(f, ",ch={}", self.channels.name())?;
        }
        for (on, name) in [(self.swap, "swap"), (self.invert, "invert"), (self.mono, "mono")] {
            if on {
                write!(f, ",{name}")?;
            }
        }
        Ok(())
    }
}

/// A fade of `ramp` seconds in and out of a stretch `len` seconds long,
/// at `t` seconds into it (0 outside)
fn envelope(t: f64, len: f64, ramp: f64) -> f64 {
    if !(0.0..len).contains(&t) {
        0.0
    } else if t < ramp {
        t / ramp
    } else if t > len - ramp {
        (len - t) / ramp
    } else {
        1.0
    }
}

/// A beep: `hz` for [`IDENT_BEEP_S`] from `start`, at `t` seconds
fn beep(t: f64, start: f64, hz: f64) -> f64 {
    let e = envelope(t - start, IDENT_BEEP_S, RAMP_S);
    if e == 0.0 { 0.0 } else { e * (std::f64::consts::TAU * hz * (t - start)).sin() }
}

/// A signal's samples, frame after frame (stereo)
#[derive(Debug, Clone)]
pub struct SignalGen {
    signal: Signal,
    sample_rate: u32,
    amplitude: f64,
    /// Frames since the start
    n: u64,
    /// Noise: xorshift state and the pink filter's
    /// Per channel (the right one's for stereo noise)
    rng: [u32; 2],
    pink: [[f64; 7]; 2],
    /// Beeps: the pitch of the one playing and their own random state
    beep_hz: f64,
    beep_rng: u32,
}

impl SignalGen {
    pub fn new(signal: Signal, sample_rate: u32) -> SignalGen {
        let sample_rate = sample_rate.max(1000);
        SignalGen {
            signal,
            sample_rate,
            amplitude: signal.amplitude(),
            n: 0,
            rng: [0x2545_F491, 0x9E37_79B9],
            pink: [[0.0; 7]; 2],
            beep_hz: 0.0,
            beep_rng: 0x6A09_E667,
        }
    }

    /// The next beep's pitch: random in the beeps' range (whole Hz), at
    /// least [`BEEPS_MIN_STEP_HZ`] from the last
    fn next_beep_hz(&mut self) -> f64 {
        let (lo, hi) = (BEEPS_LOW_HZ, self.clamp_hz(BEEPS_HIGH_HZ));
        loop {
            let mut x = self.beep_rng;
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            self.beep_rng = x;
            let hz = (lo + (x as f64 / u32::MAX as f64) * (hi - lo)).round();
            if (hz - self.beep_hz).abs() >= BEEPS_MIN_STEP_HZ || hi - lo < 2.0 * BEEPS_MIN_STEP_HZ {
                self.beep_hz = hz;
                return hz;
            }
        }
    }

    fn clamp_hz(&self, hz: f64) -> f64 {
        hz.min(self.sample_rate as f64 * MAX_SHARE)
    }

    /// White noise in -1..1 of channel `c`'s generator
    fn noise(&mut self, c: usize) -> f64 {
        let mut x = self.rng[c];
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.rng[c] = x;
        (x as f64 / u32::MAX as f64) * 2.0 - 1.0
    }

    /// Pink noise of channel `c`: Paul Kellet's refined filter of white
    fn pink(&mut self, c: usize) -> f64 {
        let w = self.noise(c);
        let b = &mut self.pink[c];
        b[0] = 0.99886 * b[0] + w * 0.0555179;
        b[1] = 0.99332 * b[1] + w * 0.0750759;
        b[2] = 0.96900 * b[2] + w * 0.1538520;
        b[3] = 0.86650 * b[3] + w * 0.3104856;
        b[4] = 0.55000 * b[4] + w * 0.5329522;
        b[5] = -0.7616 * b[5] - w * 0.0168980;
        let v = b[0] + b[1] + b[2] + b[3] + b[4] + b[5] + b[6] + w * 0.5362;
        b[6] = w * 0.115926;
        (v * 0.2).clamp(-1.0, 1.0)
    }

    /// The next frame, before the level and the channel choice: left, right
    fn raw(&mut self) -> (f64, f64) {
        use std::f64::consts::TAU;
        let rate = self.sample_rate as f64;
        let t = self.n as f64 / rate;
        match self.signal.kind {
            Kind::Tone => {
                // Whole numbers of Hz: the phase repeats every second
                let t = (self.n % u64::from(self.sample_rate)) as f64 / rate;
                ((TAU * 1000.0 * t).sin(), (TAU * self.clamp_hz(1500.0) * t).sin())
            }
            Kind::Sine { hz } => {
                let v = (TAU * self.clamp_hz(hz) * t).sin();
                (v, v)
            }
            Kind::Sweep { from_hz, to_hz, seconds } => {
                let (f1, f2) = (self.clamp_hz(from_hz), self.clamp_hz(to_hz));
                let period = ((seconds + SWEEP_GAP_S) * rate).round() as u64;
                let t = (self.n % period) as f64 / rate;
                let v = if f1 >= f2 {
                    0.0
                } else {
                    // Exponential sine sweep (Farina): the frequency goes
                    // from f1 to f2 over `seconds`
                    let k = (f2 / f1).ln();
                    let phase = TAU * f1 * seconds / k * ((t * k / seconds).exp() - 1.0);
                    envelope(t, seconds, RAMP_S) * phase.sin()
                };
                (v, v)
            }
            Kind::White { stereo } => {
                let l = self.noise(0);
                (l, if stereo { self.noise(1) } else { l })
            }
            Kind::Pink { stereo } => {
                let l = self.pink(0);
                (l, if stereo { self.pink(1) } else { l })
            }
            Kind::Source => (0.0, 0.0),
            Kind::Clicks { every_ms } => {
                let period = (u64::from(every_ms) * u64::from(self.sample_rate)).div_ceil(1000).max(1);
                let len = (CLICK_S * rate).round().max(1.0);
                let i = (self.n % period) as f64;
                // A raised-cosine pulse, peak 1
                let v = if i < len { 0.5 - 0.5 * (TAU * (i + 0.5) / len).cos() } else { 0.0 };
                (v, v)
            }
            Kind::Beeps { beep_ms, every_ms } => {
                let period = (u64::from(every_ms) * u64::from(self.sample_rate)).div_ceil(1000).max(1);
                let i = self.n % period;
                if i == 0 {
                    self.next_beep_hz();
                }
                let t = i as f64 / rate;
                let e = envelope(t, f64::from(beep_ms) / 1000.0, RAMP_S);
                let v = if e == 0.0 { 0.0 } else { e * (TAU * self.beep_hz * t).sin() };
                (v, v)
            }
            Kind::Ident => {
                let cycle = (IDENT_CYCLE_S * rate).round() as u64;
                let t = (self.n % cycle) as f64 / rate;
                let left = beep(t, 0.0, IDENT_LEFT_HZ);
                let right = IDENT_RIGHT_AT_S.iter().map(|&s| beep(t, s, self.clamp_hz(IDENT_RIGHT_HZ))).sum();
                (left, right)
            }
        }
    }

    /// The next stereo frame
    pub fn next_frame(&mut self) -> [f32; 2] {
        let (l, r) = self.raw();
        self.n += 1;
        let a = self.amplitude;
        let (mut l, mut r) = match self.signal.channels {
            Channels::Both => (a * l, a * r),
            Channels::Left => (a * l, 0.0),
            Channels::Right => (0.0, a * r),
        };
        if self.signal.swap {
            std::mem::swap(&mut l, &mut r);
        }
        if self.signal.invert {
            r = -r;
        }
        if self.signal.mono {
            let m = (l + r) / 2.0;
            (l, r) = (m, m);
        }
        [l as f32, r as f32]
    }

    /// Fill `out` with interleaved stereo f32 samples (little-endian bytes,
    /// as WASAPI delivers them); `out.len()` must be a multiple of 8
    pub fn fill(&mut self, out: &mut [u8]) {
        for frame in out.as_chunks_mut::<8>().0 {
            let [l, r] = self.next_frame();
            frame[..4].copy_from_slice(&l.to_le_bytes());
            frame[4..].copy_from_slice(&r.to_le_bytes());
        }
    }
}

/// `seconds` of `signal` at `sample_rate` as a WAV file: stereo, 32-bit
/// float (WAVE_FORMAT_IEEE_FLOAT)
pub fn wav(signal: &Signal, sample_rate: u32, seconds: f64) -> Vec<u8> {
    let frames = (seconds.max(0.0) * f64::from(sample_rate)).round() as u32;
    let data_len = frames * 8;
    let mut out = Vec::with_capacity(data_len as usize + 58);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(50 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    // fmt: format 3 (IEEE float), 2 channels, 32 bits
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&18u32.to_le_bytes());
    out.extend_from_slice(&3u16.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 8).to_le_bytes());
    out.extend_from_slice(&8u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    // fact: the frame count (required for non-PCM)
    out.extend_from_slice(b"fact");
    out.extend_from_slice(&4u32.to_le_bytes());
    out.extend_from_slice(&frames.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    let mut g = signal.generator(sample_rate);
    for _ in 0..frames {
        for v in g.next_frame() {
            out.extend_from_slice(&v.to_le_bytes());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frames(text: &str, rate: u32, n: usize) -> Vec<[f32; 2]> {
        let mut g = Signal::parse(text).unwrap().generator(rate);
        (0..n).map(|_| g.next_frame()).collect()
    }

    fn peak(v: &[[f32; 2]], ch: usize) -> f32 {
        v.iter().map(|f| f[ch].abs()).fold(0.0, f32::max)
    }

    #[test]
    fn stereo_noise_is_uncorrelated() {
        let corr = |text: &str| {
            let mut g = Signal::parse(text).unwrap().generator(48_000);
            let (mut lr, mut ll, mut rr) = (0.0, 0.0, 0.0);
            for _ in 0..48_000 {
                let [l, r] = g.next_frame();
                let (l, r) = (f64::from(l), f64::from(r));
                (lr, ll, rr) = (lr + l * r, ll + l * l, rr + r * r);
            }
            lr / (ll * rr).sqrt()
        };
        for kind in ["white", "pink"] {
            assert!((corr(kind) - 1.0).abs() < 1e-9, "{kind}");
            let c = corr(&format!("{kind}:stereo"));
            assert!(c.abs() < 0.05, "{kind}:stereo correlation {c}");
        }
        assert_eq!(Signal::parse("pink_stereo").unwrap().to_string(), "pink:stereo");
        let mut g = Signal::parse("source").unwrap().generator(48_000);
        assert_eq!(g.next_frame(), [0.0, 0.0]);
    }

    #[test]
    fn swap_invert_and_mono() {
        let s = Signal::parse("sine:1000,ch=left,swap,invert").unwrap();
        assert_eq!(s.to_string(), "sine:1000,ch=left,swap,invert");
        assert_eq!(Signal::parse(&s.to_string()).unwrap(), s);
        // Left only, swapped to the right and inverted
        let tenth = |text: &str| {
            let mut g = Signal::parse(text).unwrap().generator(48_000);
            (0..10).map(|_| g.next_frame()).last().unwrap()
        };
        let plain = tenth("sine:1000");
        assert!(plain[0] > 0.0);
        assert_eq!(tenth("sine:1000,ch=left,swap,invert"), [0.0, -plain[0]]);
        assert_eq!(tenth("sine:1000,invert"), [plain[0], -plain[1]]);
        // Antiphase and mono: silence
        let mut g = Signal::parse("pink,invert,mono").unwrap().generator(48_000);
        assert!((0..1000).all(|_| g.next_frame() == [0.0, 0.0]));
        // Mono of the tone: both the average of 1 kHz and 1.5 kHz
        let mut g = Signal::parse("tone,mono").unwrap().generator(48_000);
        assert!((0..1000).all(|_| {
            let [l, r] = g.next_frame();
            l == r
        }));
        assert!(Signal::parse("sine,flip").unwrap_err().contains("swap"));
    }

    #[test]
    fn the_text_form_reads_back() {
        for text in [
            "tone",
            "sine:440",
            "sweep:20-20000:10",
            "sweep:100-8000:5,level=-18",
            "pink,ch=left",
            "white,level=-30,ch=right",
            "clicks:250",
            "ident,level=-6",
        ] {
            let s = Signal::parse(text).unwrap();
            assert_eq!(s.to_string(), text);
            assert_eq!(Signal::parse(&s.to_string()).unwrap(), s);
        }
        // Defaults and any case
        assert_eq!(Signal::parse(" Sweep ").unwrap().to_string(), "sweep:20-20000:10");
        assert_eq!(Signal::parse("sine").unwrap().to_string(), "sine:1000");
        assert_eq!(Signal::parse("clicks").unwrap().to_string(), "clicks:500");
        for kind in Kind::ALL {
            let s = Signal { kind, ..Signal::default() };
            assert_eq!(Signal::parse(&s.to_string()).unwrap(), s);
        }
    }

    #[test]
    fn bad_text_is_refused() {
        for bad in [
            "",
            "square",
            "sine:5",
            "sine:x",
            "sweep:2000-100",
            "sweep:20-20000:0",
            "tone:5",
            "pink,level=3",
            "pink,level=-70",
            "pink,ch=middle",
            "pink,gain=1",
            "pink,level",
            "clicks:5",
        ] {
            assert!(Signal::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_tone_is_the_test_tone() {
        let v = frames("tone", 48_000, 480);
        for (i, f) in v.iter().enumerate() {
            let t = i as f64 / 48_000.0;
            assert_eq!(f[0], (0.5 * (std::f64::consts::TAU * 1000.0 * t).sin()) as f32);
            assert_eq!(f[1], (0.5 * (std::f64::consts::TAU * 1500.0 * t).sin()) as f32);
        }
    }

    #[test]
    fn the_level_sets_the_peak() {
        let v = frames("sine:1000", 48_000, 4800);
        assert!((peak(&v, 0) - 0.2512).abs() < 0.001, "{}", peak(&v, 0));
        let v = frames("sine:1000,level=0", 48_000, 4800);
        assert!((peak(&v, 1) - 1.0).abs() < 0.001);
        let v = frames("white,level=-6", 48_000, 48_000);
        assert!(peak(&v, 0) <= 0.502 && peak(&v, 0) > 0.45);
        let v = frames("pink", 48_000, 48_000);
        assert!(peak(&v, 0) <= 0.2512 + 1e-6 && peak(&v, 0) > 0.05, "{}", peak(&v, 0));
    }

    #[test]
    fn one_channel_leaves_the_other_silent() {
        let v = frames("pink,ch=left", 48_000, 4800);
        assert!(peak(&v, 0) > 0.0);
        assert_eq!(peak(&v, 1), 0.0);
        let v = frames("sine:500,ch=right", 48_000, 4800);
        assert_eq!(peak(&v, 0), 0.0);
        assert!(peak(&v, 1) > 0.2);
    }

    #[test]
    fn beeps_come_at_random_pitches_in_their_range_far_enough_apart() {
        assert_eq!(Signal::parse("beeps").unwrap().to_string(), "beeps:100:300");
        assert_eq!(Signal::parse("beeps:50").unwrap().to_string(), "beeps:50:300");
        assert!(Signal::parse("beeps:300:200").is_err());
        let mut g = Signal::parse("beeps:100:200,level=0").unwrap().generator(48_000);
        let mut last = 0.0;
        let mut seen = Vec::new();
        for beep in 0..200 {
            let frames: Vec<[f32; 2]> = (0..9_600).map(|_| g.next_frame()).collect();
            let hz = g.beep_hz;
            assert!((BEEPS_LOW_HZ..=BEEPS_HIGH_HZ).contains(&hz), "{hz}");
            if beep > 0 {
                assert!((hz - last).abs() >= BEEPS_MIN_STEP_HZ, "{last} -> {hz}");
            }
            last = hz;
            seen.push(hz);
            // Sound for 100 ms, then silence
            assert!(frames[1_000..4_000].iter().any(|f| f[0].abs() > 0.5));
            assert!(frames[5_000..].iter().all(|f| f[0] == 0.0));
        }
        // All over the range, and the same every time
        assert!(seen.iter().any(|&h| h < 800.0) && seen.iter().any(|&h| h > 1_700.0));
        let mut again = Signal::parse("beeps:100:200,level=0").unwrap().generator(48_000);
        (0..9_600).for_each(|_| _ = again.next_frame());
        assert_eq!(again.beep_hz, seen[0]);
    }

    #[test]
    fn clicks_come_at_their_interval() {
        let v = frames("clicks:100,level=0", 48_000, 48_000);
        let starts: Vec<usize> = (0..v.len()).filter(|&i| v[i][0] > 0.0 && (i == 0 || v[i - 1][0] == 0.0)).collect();
        assert_eq!(starts.len(), 10);
        assert!(starts.windows(2).all(|w| w[1] - w[0] == 4800), "{starts:?}");
        // A pulse of 1 ms that peaks near full scale
        assert!(peak(&v[..48], 0) > 0.99);
        assert_eq!(v[48][0], 0.0);
    }

    #[test]
    fn the_sweep_rises_and_rests() {
        let rate = 48_000;
        let v = frames("sweep:100-10000:2,level=0", rate, rate as usize * 3);
        // Zero crossings per 0.1 s grow from the start to the end of the sweep
        let crossings =
            |from: usize| v[from..from + 4800].windows(2).filter(|w| (w[0][0] >= 0.0) != (w[1][0] >= 0.0)).count();
        let early = crossings(4800);
        let late = crossings(rate as usize * 2 - 9600);
        assert!(early < 60 && late > 1000, "{early} {late}");
        // Then silence until the next sweep at 2.5 s
        assert_eq!(peak(&v[rate as usize * 2 + 10..rate as usize * 2 + 23_000], 0), 0.0);
        assert!(peak(&v[rate as usize * 5 / 2 + 480..rate as usize * 3], 0) > 0.5);
    }

    #[test]
    fn frequencies_stop_below_the_nyquist() {
        // At 16 kHz a 20 kHz sweep top is clamped to 7.2 kHz: no aliasing
        // into lower tones, the samples stay finite
        let v = frames("sweep:20-20000:1,level=0", 16_000, 16_000);
        assert!(v.iter().all(|f| f[0].is_finite()));
        let late = v[14_000..15_000].windows(2).filter(|w| (w[0][0] >= 0.0) != (w[1][0] >= 0.0)).count();
        assert!(late > 300, "{late}");
    }

    #[test]
    fn ident_beeps_once_left_twice_right() {
        let rate = 48_000;
        let v = frames("ident,level=0", rate, rate as usize * 2);
        let beeps = |ch: usize| {
            let on: Vec<bool> = v.chunks(480).map(|c| c.iter().any(|f| f[ch].abs() > 0.1)).collect();
            on.windows(2).filter(|w| !w[0] && w[1]).count() + usize::from(on[0])
        };
        assert_eq!(beeps(0), 1);
        assert_eq!(beeps(1), 2);
    }

    #[test]
    fn the_same_text_gives_the_same_samples() {
        assert_eq!(frames("pink", 44_100, 1000), frames("pink", 44_100, 1000));
    }

    #[test]
    fn a_wav_file_of_float_samples() {
        let s = Signal::parse("sine:1000").unwrap();
        let w = wav(&s, 48_000, 0.5);
        assert_eq!(&w[..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(w[4..8].try_into().unwrap()) as usize, w.len() - 8);
        assert_eq!(&w[8..16], b"WAVEfmt ");
        assert_eq!(u16::from_le_bytes([w[20], w[21]]), 3);
        assert_eq!(u16::from_le_bytes([w[22], w[23]]), 2);
        assert_eq!(u32::from_le_bytes(w[24..28].try_into().unwrap()), 48_000);
        assert_eq!(&w[50..54], b"data");
        assert_eq!(u32::from_le_bytes(w[54..58].try_into().unwrap()), 24_000 * 8);
        assert_eq!(w.len(), 58 + 24_000 * 8);
        let mut g = s.generator(48_000);
        let first = g.next_frame();
        let second = g.next_frame();
        assert_eq!(f32::from_le_bytes(w[58 + 8..62 + 8].try_into().unwrap()), second[0]);
        assert_eq!(f32::from_le_bytes(w[58..62].try_into().unwrap()), first[0]);
    }
}
