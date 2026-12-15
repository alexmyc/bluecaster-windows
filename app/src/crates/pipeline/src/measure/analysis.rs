//! The window's analysis of the kept samples: the spectrum of one side and
//! the delay between the input and the output.
//!
//! The delay: both sides as short-time spectra on one grid of time (a row
//! every [`HOP_US`], placed by when each ring's newest frame came), in
//! [`DELAY_BANDS`] bands, each band's mean over the time taken away (a
//! steady difference of level or response does not count). The lag at
//! which the output's rows look most like the input's is the delay. Only
//! a sound that changes has one: a sweep, clicks, noise, speech or music;
//! a steady sine or silence gives none.

use super::{FLOOR_DB, LOW_HZ, MAX_BANDS, MAX_FFT_LEN, MIN_BANDS, MIN_FFT_LEN};

/// What one side holds: frames at a rate, the newest at `end_us`
#[derive(Debug, Clone, PartialEq)]
pub struct Side {
    pub rate: u32,
    pub frames: Vec<[f32; 2]>,
    pub end_us: u64,
}

/// How much later the output hears the input, and how alike the two are at
/// that lag (0..1)
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Delay {
    pub ms: f64,
    pub score: f64,
}

/// One side's spectrum
#[derive(Debug, Clone, PartialEq)]
pub struct Spectrum {
    pub rate: u32,
    /// The bands' centre frequencies (Hz)
    pub bands_hz: Vec<f64>,
    /// Each band's highest level (dBFS: a full-scale sine is 0), left and
    /// right; [`FLOOR_DB`] above half the rate
    pub left: Vec<f64>,
    pub right: Vec<f64>,
    /// The strongest frequency of either channel (Hz) and its level
    pub peak_hz: f64,
    pub peak_db: f64,
    /// RMS of each channel (dBFS)
    pub rms_left: f64,
    pub rms_right: f64,
    /// How alike the channels are over the FFT's frames, +1 (one sound) to
    /// -1 (one sound in antiphase); None: a channel is silent
    pub correlation: Option<f64>,
    /// How much later the right channel has the left's sound (ms; - : it
    /// comes first), within [`MAX_LR_LAG_MS`]; None: the channels are not
    /// alike enough (one silent, two sounds)
    pub lr_lag_ms: Option<f64>,
    /// The last [`SCOPE_MS`] as (left, right), at most [`SCOPE_POINTS`] of
    /// them (every so many frames), oldest first: the XY scope
    pub scope: Vec<[f32; 2]>,
}

/// What the XY scope shows: the last so many ms, in so many points at most
pub const SCOPE_MS: u32 = 20;
pub const SCOPE_POINTS: usize = 512;
/// The largest left / right lag looked for (ms), and how alike the
/// channels must be at it (|normalised cross-correlation|)
pub const MAX_LR_LAG_MS: f64 = 5.0;
const MIN_LR_MATCH: f64 = 0.5;
/// Quieter than this (RMS, linear) a channel counts as silent
const SILENT_RMS: f64 = 1e-5;

/// The FFT length asked for as one that is done: a power of two within
/// [`MIN_FFT_LEN`]..=[`MAX_FFT_LEN`]
pub fn fft_len(asked: usize) -> usize {
    asked.clamp(MIN_FFT_LEN, MAX_FFT_LEN).next_power_of_two()
}

/// The spectrum of the last frames (as many as a power of two holds, Hann
/// window) in `bands` bands (within [`MIN_BANDS`]..=[`MAX_BANDS`]) from
/// [`LOW_HZ`] up to `high_hz` (half the rate when 0)
pub fn spectrum(rate: u32, frames: &[[f32; 2]], bands: usize, high_hz: f64) -> Spectrum {
    let bands = bands.clamp(MIN_BANDS, MAX_BANDS);
    // At least 4 points (3 bins): the peak below needs a bin either side
    let n = if frames.len() < 4 { 4 } else { 1 << frames.len().ilog2() };
    let frames = &frames[frames.len().saturating_sub(n)..];
    let window = hann(n);
    let gain: f64 = window.iter().sum::<f64>() / 2.0;
    let mags = |c: usize| {
        let mut re: Vec<f64> = (0..n).map(|i| frames.get(i).map_or(0.0, |f| f64::from(f[c])) * window[i]).collect();
        let mut im = vec![0.0; n];
        fft(&mut re, &mut im);
        (0..=n / 2).map(|k| (re[k].hypot(im[k]) / gain).max(1e-12)).collect::<Vec<f64>>()
    };
    let rms = |c: usize| {
        let p = frames.iter().map(|f| f64::from(f[c]).powi(2)).sum::<f64>() / frames.len().max(1) as f64;
        db(p.sqrt() * std::f64::consts::SQRT_2)
    };
    let (ml, mr) = (mags(0), mags(1));
    let bin_hz = f64::from(rate) / n as f64;
    let nyquist = f64::from(rate) / 2.0;
    let high = if high_hz > LOW_HZ { high_hz } else { nyquist };
    let edge = |i: usize| LOW_HZ * (high / LOW_HZ).powf(i as f64 / bands as f64);
    let band = |m: &[f64], i: usize| {
        let (lo, hi) = (edge(i), edge(i + 1));
        if lo >= nyquist {
            return FLOOR_DB;
        }
        let (k0, k1) = ((lo / bin_hz).floor() as usize, ((hi / bin_hz).ceil() as usize).min(m.len() - 1));
        // A band narrower than a bin: the bin under its centre
        let peak = if k1 <= k0 + 1 {
            m[(((lo * hi).sqrt() / bin_hz).round() as usize).min(m.len() - 1)]
        } else {
            m[k0..=k1].iter().copied().fold(0.0, f64::max)
        };
        db(peak)
    };
    // The strongest bin above the lowest band, refined between its neighbours
    let both: Vec<f64> = ml.iter().zip(&mr).map(|(a, b)| a.max(*b)).collect();
    let k_low = ((LOW_HZ / bin_hz).ceil() as usize).max(1);
    let k =
        (k_low..both.len() - 1).max_by(|&a, &b| both[a].total_cmp(&both[b])).unwrap_or(k_low).clamp(1, both.len() - 2);
    let (a, b, c) = (db(both[k - 1]), db(both[k]), db(both[k + 1]));
    let d = a - 2.0 * b + c;
    let shift = if d.abs() > 1e-9 { (0.5 * (a - c) / d).clamp(-0.5, 0.5) } else { 0.0 };
    Spectrum {
        rate,
        bands_hz: (0..bands).map(|i| (edge(i) * edge(i + 1)).sqrt()).collect(),
        left: (0..bands).map(|i| band(&ml, i)).collect(),
        right: (0..bands).map(|i| band(&mr, i)).collect(),
        peak_hz: (k as f64 + shift) * bin_hz,
        peak_db: b - 0.25 * (a - c) * shift,
        rms_left: rms(0),
        rms_right: rms(1),
        correlation: correlation(frames),
        lr_lag_ms: lr_lag_ms(rate, frames),
        scope: scope(rate, frames),
    }
}

/// Pearson's correlation of the channels (see [`Spectrum::correlation`])
pub fn correlation(frames: &[[f32; 2]]) -> Option<f64> {
    let n = frames.len().max(1) as f64;
    let (ml, mr) = frames.iter().fold((0.0, 0.0), |(a, b), f| (a + f64::from(f[0]), b + f64::from(f[1])));
    let (ml, mr) = (ml / n, mr / n);
    let (mut lr, mut ll, mut rr) = (0.0, 0.0, 0.0);
    for f in frames {
        let (l, r) = (f64::from(f[0]) - ml, f64::from(f[1]) - mr);
        lr += l * r;
        ll += l * l;
        rr += r * r;
    }
    let quiet = SILENT_RMS * SILENT_RMS * n;
    (ll > quiet && rr > quiet).then(|| (lr / (ll * rr).sqrt()).clamp(-1.0, 1.0))
}

/// The right channel's lag behind the left (see [`Spectrum::lr_lag_ms`]):
/// the peak of their cross-correlation (by size: antiphase too), refined
/// between lags
pub fn lr_lag_ms(rate: u32, frames: &[[f32; 2]]) -> Option<f64> {
    let n = frames.len();
    if n < 64 || rate == 0 {
        return None;
    }
    let m = (2 * n).next_power_of_two();
    let mean = |c: usize| frames.iter().map(|f| f64::from(f[c])).sum::<f64>() / n as f64;
    let (ml, mr) = (mean(0), mean(1));
    let side = |c: usize, m0: f64| {
        let mut re = vec![0.0; m];
        for (r, f) in re.iter_mut().zip(frames) {
            *r = f64::from(f[c]) - m0;
        }
        re
    };
    let (mut lr, mut rr) = (side(0, ml), side(1, mr));
    let energy = |v: &[f64]| v.iter().map(|x| x * x).sum::<f64>();
    let norm = (energy(&lr) * energy(&rr)).sqrt();
    if norm < (SILENT_RMS * SILENT_RMS * n as f64) {
        return None;
    }
    let (mut li, mut ri) = (vec![0.0; m], vec![0.0; m]);
    fft(&mut lr, &mut li);
    fft(&mut rr, &mut ri);
    // conj(L) R, then the inverse (conjugate, forward, conjugate): c[k] =
    // sum of l[t] r[t + k], at its peak where the right has the left's sound
    let mut cr: Vec<f64> = (0..m).map(|k| lr[k] * rr[k] + li[k] * ri[k]).collect();
    let mut ci: Vec<f64> = (0..m).map(|k| -(lr[k] * ri[k] - li[k] * rr[k])).collect();
    fft(&mut cr, &mut ci);
    let max = ((f64::from(rate) * MAX_LR_LAG_MS / 1_000.0) as isize).min(n as isize / 2);
    let at = |k: isize| cr[k.rem_euclid(m as isize) as usize] / m as f64;
    let best = (-max..=max).max_by(|&a, &b| at(a).abs().total_cmp(&at(b).abs()))?;
    let peak = at(best);
    if peak.abs() / norm < MIN_LR_MATCH {
        return None;
    }
    let (a, c) = (at(best - 1) * peak.signum(), at(best + 1) * peak.signum());
    let b = peak.abs();
    let d = a - 2.0 * b + c;
    let shift = if d.abs() > 1e-12 { (0.5 * (a - c) / d).clamp(-0.5, 0.5) } else { 0.0 };
    Some((best as f64 + shift) * 1_000.0 / f64::from(rate))
}

/// The scope's points (see [`Spectrum::scope`])
fn scope(rate: u32, frames: &[[f32; 2]]) -> Vec<[f32; 2]> {
    let n = ((u64::from(rate) * u64::from(SCOPE_MS) / 1_000) as usize).min(frames.len());
    let step = n.div_ceil(SCOPE_POINTS).max(1);
    frames[frames.len() - n..].iter().step_by(step).copied().collect()
}

fn hann(n: usize) -> Vec<f64> {
    (0..n).map(|i| 0.5 - 0.5 * (std::f64::consts::TAU * i as f64 / n as f64).cos()).collect()
}

fn db(v: f64) -> f64 {
    (20.0 * v.max(1e-12).log10()).max(FLOOR_DB)
}

/// A row of the short-time spectra every this often (µs)
pub const HOP_US: u64 = 2_000;
/// Each row's sound: this long (µs)
const ROW_US: u64 = 10_000;
/// The longest delay looked for (ms)
pub const MAX_DELAY_MS: f64 = 1_000.0;
/// The bands of the rows, from [`DELAY_LOW_HZ`] to [`DELAY_HIGH_HZ`] (or
/// half the lower rate)
pub const DELAY_BANDS: usize = 24;
const DELAY_LOW_HZ: f64 = 150.0;
const DELAY_HIGH_HZ: f64 = 8_000.0;
/// Below this likeness the delay is not trusted
pub const MIN_SCORE: f64 = 0.3;
/// How much the rows must change (the mean square of a band's distance
/// from its mean, dB²) for a delay to be looked for
const MIN_CHANGE_DB2: f64 = 1.0;
/// Rows quieter than this (dBFS, a band) count as this
const ROW_FLOOR_DB: f64 = -90.0;

/// How much later the output hears the input: None when the sound does not
/// change enough, or the two do not look alike at any lag up to
/// [`MAX_DELAY_MS`]
pub fn delay(input: &Side, output: &Side) -> Option<Delay> {
    if input.rate == 0 || output.rate == 0 {
        return None;
    }
    let high = DELAY_HIGH_HZ.min(f64::from(input.rate.min(output.rate)) / 2.0 * 0.9);
    let end = input.end_us.min(output.end_us);
    let max_lag = (MAX_DELAY_MS * 1_000.0 / HOP_US as f64) as usize;
    let rows_in = rows(input, end, high);
    let rows_out = rows(output, end, high);
    // The output's newest rows against the input's rows that far back
    let used = rows_out.len().min(rows_in.len().saturating_sub(max_lag));
    if used < 100 {
        return None;
    }
    let fin = centred(&rows_in);
    let fout = centred(&rows_out[..used]);
    // A sound that hardly changes (a steady sine: only the window's phase
    // moves it) has no delay to find
    let changes = |rows: &[[f64; DELAY_BANDS]]| {
        rows.iter().flatten().map(|v| v * v).sum::<f64>() / (rows.len() * DELAY_BANDS) as f64 >= MIN_CHANGE_DB2
    };
    if !changes(&fin) || !changes(&fout) {
        return None;
    }
    let score = |lag: usize| {
        let (mut dot, mut a, mut b) = (0.0, 0.0, 0.0);
        for (j, o) in fout.iter().enumerate() {
            let i = &fin[j + lag];
            for k in 0..DELAY_BANDS {
                dot += o[k] * i[k];
                a += o[k] * o[k];
                b += i[k] * i[k];
            }
        }
        if a < 1e-6 || b < 1e-6 { 0.0 } else { dot / (a * b).sqrt() }
    };
    let scores: Vec<f64> = (0..=max_lag).map(score).collect();
    let (best, &s) = scores.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1))?;
    if s < MIN_SCORE {
        return None;
    }
    // Refined between the neighbours
    let shift = match (best.checked_sub(1).map(|i| scores[i]), scores.get(best + 1)) {
        (Some(a), Some(&c)) => {
            let d = a - 2.0 * s + c;
            if d.abs() > 1e-12 { (0.5 * (a - c) / d).clamp(-0.5, 0.5) } else { 0.0 }
        }
        _ => 0.0,
    };
    // Rows count back from `end`: the input's row `j + lag` is `lag` rows
    // before the output's row `j`
    Some(Delay { ms: (best as f64 + shift) * HOP_US as f64 / 1_000.0, score: s })
}

/// A side's short-time spectra, newest row first: row `j` is the sound
/// around `end_us - j * HOP_US`
fn rows(side: &Side, end_us: u64, high: f64) -> Vec<[f64; DELAY_BANDS]> {
    let rate = f64::from(side.rate);
    let len = ((ROW_US as f64 * rate / 1e6) as usize).max(16);
    let n = len.next_power_of_two();
    let window = hann(len);
    let bin_hz = rate / n as f64;
    let edges: Vec<usize> = (0..=DELAY_BANDS)
        .map(|i| {
            let hz = DELAY_LOW_HZ * (high / DELAY_LOW_HZ).powf(i as f64 / DELAY_BANDS as f64);
            ((hz / bin_hz).round() as usize).clamp(1, n / 2)
        })
        .collect();
    // The newest frame came at side.end_us: frame `i` at that less its age
    let newest = side.frames.len() as f64 - 1.0;
    let behind = (side.end_us.saturating_sub(end_us)) as f64 * rate / 1e6;
    let hop = HOP_US as f64 * rate / 1e6;
    let mut out = Vec::new();
    let (mut re, mut im) = (vec![0.0; n], vec![0.0; n]);
    for j in 0.. {
        // The row's last frame
        let last = newest - behind - j as f64 * hop;
        if last < len as f64 {
            break;
        }
        let start = last as usize + 1 - len;
        for (i, w) in window.iter().enumerate() {
            let f = side.frames[start + i];
            re[i] = f64::from(f[0] + f[1]) / 2.0 * w;
        }
        re[len..].fill(0.0);
        im.fill(0.0);
        fft(&mut re, &mut im);
        let mut row = [0.0; DELAY_BANDS];
        for (b, v) in row.iter_mut().enumerate() {
            let (k0, k1) = (edges[b], edges[b + 1].max(edges[b] + 1));
            let e: f64 = (k0..k1).map(|k| re[k] * re[k] + im[k] * im[k]).sum::<f64>() / (k1 - k0) as f64;
            *v = (10.0 * (e / (len * len) as f64).max(1e-30).log10()).max(ROW_FLOOR_DB);
        }
        out.push(row);
    }
    out
}

/// Each band less its mean over the rows
fn centred(rows: &[[f64; DELAY_BANDS]]) -> Vec<[f64; DELAY_BANDS]> {
    let n = rows.len().max(1) as f64;
    let mut mean = [0.0; DELAY_BANDS];
    for r in rows {
        for (m, v) in mean.iter_mut().zip(r) {
            *m += v / n;
        }
    }
    rows.iter()
        .map(|r| {
            let mut c = *r;
            for (v, m) in c.iter_mut().zip(&mean) {
                *v -= m;
            }
            c
        })
        .collect()
}

/// In-place radix-2 FFT (`re.len()` a power of two)
fn fft(re: &mut [f64], im: &mut [f64]) {
    let n = re.len();
    let mut j = 0;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let ang = -std::f64::consts::TAU / len as f64;
        let (wr, wi) = (ang.cos(), ang.sin());
        for start in (0..n).step_by(len) {
            let (mut cr, mut ci) = (1.0, 0.0);
            for k in 0..len / 2 {
                let (a, b) = (start + k, start + k + len / 2);
                let (tr, ti) = (re[b] * cr - im[b] * ci, re[b] * ci + im[b] * cr);
                (re[b], im[b]) = (re[a] - tr, im[a] - ti);
                re[a] += tr;
                im[a] += ti;
                (cr, ci) = (cr * wr - ci * wi, cr * wi + ci * wr);
            }
        }
        len <<= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(hz: f64, amp: f64, rate: u32, n: usize) -> Vec<[f32; 2]> {
        (0..n)
            .map(|i| {
                let v = (amp * (std::f64::consts::TAU * hz * i as f64 / f64::from(rate)).sin()) as f32;
                [v, v / 2.0]
            })
            .collect()
    }

    #[test]
    fn the_right_channels_lag_is_found() {
        // Noise, the right 24 frames later (0.5 ms at 48 kHz)
        let mut x: u32 = 1;
        let noise: Vec<f32> = (0..8_300)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as f32 / u32::MAX as f32 - 0.5
            })
            .collect();
        let frames: Vec<[f32; 2]> = (100..8_292).map(|i| [noise[i], noise[i - 24]]).collect();
        assert!((lr_lag_ms(48_000, &frames).unwrap() - 0.5).abs() < 0.02);
        // The right first, in antiphase
        let frames: Vec<[f32; 2]> = (100..8_192).map(|i| [noise[i], -noise[i + 48]]).collect();
        assert!((lr_lag_ms(48_000, &frames).unwrap() + 1.0).abs() < 0.02);
        // Unrelated, or one silent: none
        let frames: Vec<[f32; 2]> = (0..4_096).map(|i| [noise[i], noise[i + 4_100]]).collect();
        assert_eq!(lr_lag_ms(48_000, &frames), None);
        let frames: Vec<[f32; 2]> = (0..4_096).map(|i| [noise[i], 0.0]).collect();
        assert_eq!(lr_lag_ms(48_000, &frames), None);
    }

    #[test]
    fn the_channels_correlation_and_the_scope() {
        let sine = |i: usize| (i as f32 * 0.05).sin() * 0.5;
        let frames = |r: f32| (0..4_800).map(|i| [sine(i), r * sine(i)]).collect::<Vec<_>>();
        let s = spectrum(48_000, &frames(1.0), 64, 0.0);
        assert!((s.correlation.unwrap() - 1.0).abs() < 1e-6);
        assert!((spectrum(48_000, &frames(-1.0), 64, 0.0).correlation.unwrap() + 1.0).abs() < 1e-6);
        assert_eq!(spectrum(48_000, &frames(0.0), 64, 0.0).correlation, None);
        // Left and right a quarter of a period apart: none
        let quarter: Vec<[f32; 2]> = (0..48_000).map(|i| [sine(i), (i as f32 * 0.05).cos() * 0.5]).collect();
        assert!(correlation(&quarter).unwrap().abs() < 0.01);
        // 20 ms at 48 kHz: 960 frames, every 2nd from the oldest
        assert_eq!(s.scope.len(), 480);
        assert_eq!(*s.scope.last().unwrap(), frames(1.0)[4_798]);
        assert_eq!(scope(48_000, &frames(1.0)[..100]).len(), 100);
    }

    #[test]
    fn a_sine_shows_at_its_frequency_and_level() {
        let s = spectrum(48_000, &sine(1_000.0, 0.5, 48_000, 4_096), 96, 0.0);
        assert!((s.peak_hz - 1_000.0).abs() < 5.0, "{}", s.peak_hz);
        assert!((s.peak_db - -6.02).abs() < 0.5, "{}", s.peak_db);
        assert!((s.rms_left - -6.02).abs() < 0.2, "{}", s.rms_left);
        assert!((s.rms_right - -12.04).abs() < 0.2, "{}", s.rms_right);
        let band = s.bands_hz.iter().position(|&f| f > 1_000.0).unwrap();
        let near = s.left[band - 1].max(s.left[band]);
        assert!((near - -6.02).abs() < 1.5, "{near}");
        assert!(s.left[0] < -60.0, "{}", s.left[0]);
        assert_eq!(s.bands_hz.len(), 96);
        // A 96 kHz stream: up to 48 kHz
        let s = spectrum(96_000, &sine(30_000.0, 0.5, 96_000, 4_096), 96, 0.0);
        assert!((s.peak_hz - 30_000.0).abs() < 20.0, "{}", s.peak_hz);
        assert!(*s.bands_hz.last().unwrap() > 45_000.0);
    }

    #[test]
    fn a_lower_rate_on_a_higher_grid_shows_nothing_above_its_half() {
        let s = spectrum(48_000, &sine(1_000.0, 0.5, 48_000, 4_096), 96, 48_000.0);
        assert!(*s.bands_hz.last().unwrap() > 45_000.0);
        let above = s.bands_hz.iter().position(|&f| f > 25_000.0).unwrap();
        assert!(s.left[above..].iter().all(|&v| v == FLOOR_DB));
        assert!((s.peak_hz - 1_000.0).abs() < 5.0);
    }

    #[test]
    fn a_few_frames_or_none_give_a_spectrum() {
        for n in 0..6 {
            let s = spectrum(48_000, &sine(1_000.0, 0.5, 48_000, n), 64, 0.0);
            assert_eq!(s.left.len(), 64, "{n}");
            assert!(s.peak_hz.is_finite(), "{n}");
        }
    }

    #[test]
    fn the_bands_and_the_fft_are_as_asked_within_their_limits() {
        assert_eq!((fft_len(8_192), fft_len(5_000), fft_len(1), fft_len(1 << 20)), (8_192, 8_192, 1_024, 16_384));
        // 16000 frames: the FFT takes the last 8192
        let s = spectrum(48_000, &sine(100.0, 0.5, 48_000, 16_000), 1_000, 0.0);
        assert_eq!(s.bands_hz.len(), MAX_BANDS);
        assert!((s.peak_hz - 100.0).abs() < 1.0, "{}", s.peak_hz);
        assert_eq!(spectrum(48_000, &sine(100.0, 0.5, 48_000, 16_384), 1, 0.0).left.len(), MIN_BANDS);
    }

    /// Bursts of noise of changing colour (a sound that changes)
    fn bursts(rate: u32, seconds: f64) -> Vec<f32> {
        let mut seed = 12_345u32;
        let mut lp = 0.0f32;
        (0..(f64::from(rate) * seconds) as usize)
            .map(|i| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let white = (seed >> 8) as f32 / (1u32 << 24) as f32 * 2.0 - 1.0;
                let t = i as f64 / f64::from(rate);
                // 70 ms on, 50 off; every other burst dull
                let slot = (t / 0.12) as u64;
                let on = t % 0.12 < 0.07;
                lp += 0.1 * (white - lp);
                let v = if slot.is_multiple_of(2) { white } else { lp * 3.0 };
                if on { v * 0.3 } else { 0.0 }
            })
            .collect()
    }

    #[test]
    fn the_delay_of_a_changing_sound_is_found_across_rates() {
        // The output: the same sound 180 ms later, quieter, at another rate,
        // its newest frame 40 ms after the input's
        let source = bursts(96_000, 3.0);
        let input: Vec<[f32; 2]> = source[..(96_000.0 * 2.7) as usize].iter().map(|&v| [v, v]).collect();
        let in_end_s = input.len() as f64 / 96_000.0;
        let out_end_s = in_end_s + 0.040;
        let delay_s = 0.180;
        let output: Vec<[f32; 2]> = (0..(48_000.0 * 2.5) as usize)
            .map(|i| {
                // Output frame i at time out_end - (len - i) / 48k hears the source at that less the delay
                let t = out_end_s - (48_000.0 * 2.5 - i as f64) / 48_000.0 - delay_s;
                let v = source.get((t * 96_000.0) as usize).copied().unwrap_or(0.0) * 0.2;
                [v, v * 0.8]
            })
            .collect();
        let i = Side { rate: 96_000, frames: input, end_us: 10_000_000 };
        let o = Side { rate: 48_000, frames: output, end_us: 10_040_000 };
        let d = delay(&i, &o).expect("found");
        assert!((d.ms - 180.0).abs() < 2.0, "{d:?}");
        assert!(d.score > 0.6, "{d:?}");
    }

    #[test]
    fn the_delay_of_a_sweep_is_found() {
        // A log sweep 100 Hz - 8 kHz over 1 s, again and again; the output 250 ms later
        let rate = 48_000;
        let at = |t: f64| {
            let (f0, f1, len) = (100.0f64, 8_000.0f64, 1.0);
            let t = t.rem_euclid(len);
            let k = (f1 / f0).ln() / len;
            (0.5 * (std::f64::consts::TAU * f0 * ((k * t).exp() - 1.0) / k).sin()) as f32
        };
        let n = rate as usize * 3;
        let input: Vec<[f32; 2]> = (0..n).map(|i| at(i as f64 / 48_000.0)).map(|v| [v, v]).collect();
        let output: Vec<[f32; 2]> = (0..n).map(|i| at(i as f64 / 48_000.0 - 0.25) * 0.3).map(|v| [v, v]).collect();
        let i = Side { rate, frames: input, end_us: 3_000_000 };
        let o = Side { rate, frames: output, end_us: 3_000_000 };
        let d = delay(&i, &o).expect("found");
        assert!((d.ms - 250.0).abs() < 2.0, "{d:?}");
    }

    #[test]
    fn a_steady_sine_and_silence_have_no_delay() {
        let s = sine(1_000.0, 0.5, 48_000, 48_000 * 2);
        let i = Side { rate: 48_000, frames: s.clone(), end_us: 5_000_000 };
        let o = Side { rate: 48_000, frames: s, end_us: 5_000_000 };
        assert_eq!(delay(&i, &o), None);
        let quiet = Side { rate: 48_000, frames: vec![[0.0; 2]; 48_000 * 2], end_us: 5_000_000 };
        assert_eq!(delay(&quiet, &quiet.clone()), None);
    }
}
