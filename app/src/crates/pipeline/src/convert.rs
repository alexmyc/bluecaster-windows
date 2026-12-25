//! Sample format conversion and downmix, as v1's encode thread did them:
//! float is clamped to [-1, 1] and scaled (truncating like a C cast), 16-bit
//! feeding a 24-bit encoder is shifted to the top of 32 bits, and channels
//! beyond the ones sent are dropped (stereo from multichannel = front L/R).

/// Sample type of captured audio
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleType {
    F32,
    I16,
    /// 32-bit signed (24-bit audio MSB-aligned)
    I32,
}

impl SampleType {
    pub fn bytes(self) -> usize {
        match self {
            SampleType::I16 => 2,
            SampleType::F32 | SampleType::I32 => 4,
        }
    }
}

/// Stateless float -> 16-bit truncating helper (kept for legacy callers/tests)
#[inline]
fn f32_to_i16(s: f32) -> i16 {
    (s.clamp(-1.0, 1.0) * 32767.0) as i16
}

/// Zero-coloration TPDF (Triangular Probability Density Function) dither
/// state backed by runtime-dispatched AVX2 SIMD 8-lane PRNG (with scalar
/// fallback) for quantizing 32-bit float / 24-bit PCM down to 16-bit PCM
/// (AAC / SBC-XQ) and 24-bit MSB `i32` PCM (LDAC 990).
///
/// Replaces signal-correlated truncation harmonic distortion and zero-crossing
/// deadzone with an inaudible spectrally flat noise floor (~`-93 dBFS` at 16-bit,
/// ~`-141 dBFS` at 24-bit, zero DC bias, zero EQ/coloration, zero allocations).
#[derive(Debug, Clone, Default)]
pub struct TpdfDither {
    state: win_sys::simd_dsp::SimdTpdfState,
}

impl TpdfDither {
    pub fn new(seed: u64) -> Self {
        Self { state: win_sys::simd_dsp::SimdTpdfState::new(seed) }
    }

    /// Generates one zero-mean triangular-PDF random offset in `[-1.0, +1.0)` LSB.
    #[inline]
    fn next_tpdf(&mut self) -> f32 {
        self.state.next_scalar_tpdf()
    }

    /// Quantizes one normalized float sample in `[-1.0, 1.0]` to `i16` with
    /// ±1 LSB TPDF dither and round-to-nearest. Exact digital silence (`0.0`)
    /// stays bit-exact `0` so silent gaps and muted channels remain noise-free
    /// and compress to minimal AAC frames.
    #[inline]
    pub fn quantize_f32(&mut self, s: f32) -> i16 {
        win_sys::simd_dsp::quantize_f32_to_i16_scalar(s, &mut self.state)
    }

    /// Quantizes one normalized float sample in `[-1.0, 1.0]` to 24-bit MSB-aligned
    /// `i32` (LDAC `S32`) with ±1 LSB (24-bit) TPDF dither (exact `0.0 -> 0`).
    #[inline]
    pub fn quantize_f32_to_i24_msb(&mut self, s: f32) -> i32 {
        win_sys::simd_dsp::quantize_f32_to_i24_msb_scalar(s, &mut self.state)
    }

    /// Quantizes one 32-bit MSB-aligned (24-bit) signed integer sample to `i16`
    /// with ±1 LSB TPDF dither (exact `0` stays `0`).
    #[inline]
    pub fn quantize_i32(&mut self, s: i32) -> i16 {
        if s == 0 {
            return 0;
        }
        let scaled = (f64::from(s) / 65536.0) as f32 + self.next_tpdf();
        scaled.round().clamp(-32768.0, 32767.0) as i16
    }

    /// True when the active CPU dispatches the explicit AVX2 SIMD TPDF kernels.
    #[inline]
    pub fn avx2_active() -> bool {
        win_sys::simd_dsp::avx2_available()
    }
}

/// Transparent float32 -> 32-bit MSB-aligned signed PCM (24-bit LDAC `S32`)
/// using symmetric round-to-nearest instead of truncating toward zero, eliminating
/// quantization bias while preserving bit-exact `0.0 -> 0`.
#[inline]
fn f32_to_i32(s: f32) -> i32 {
    if s == 0.0 {
        return 0;
    }
    (s.clamp(-1.0, 1.0) as f64 * 2_147_483_647.0).round() as i32
}

#[inline]
fn sample(raw: &[u8], i: usize, t: SampleType) -> [u8; 4] {
    let b = t.bytes();
    let mut s = [0u8; 4];
    s[..b].copy_from_slice(&raw[i * b..i * b + b]);
    s
}

/// Appends `raw` (interleaved, `in_ch` channels of `t`) to `out` as 16-bit
/// with `out_ch` channels. `out` must have the capacity (no allocation).
pub fn append_i16(raw: &[u8], t: SampleType, in_ch: usize, out_ch: usize, out: &mut Vec<i16>) {
    let frames = raw.len() / (in_ch * t.bytes());
    let use_ch = out_ch.min(in_ch);
    for f in 0..frames {
        for c in 0..out_ch {
            // Mono input sent as stereo: the one channel on both
            let i = f * in_ch + c.min(use_ch - 1);
            let s = sample(raw, i, t);
            out.push(match t {
                SampleType::F32 => f32_to_i16(f32::from_le_bytes(s)),
                SampleType::I16 => i16::from_le_bytes([s[0], s[1]]),
                SampleType::I32 => (i32::from_le_bytes(s) >> 16) as i16,
            });
        }
    }
}

/// As [`append_i16`], to 32-bit MSB-aligned
pub fn append_i32(raw: &[u8], t: SampleType, in_ch: usize, out_ch: usize, out: &mut Vec<i32>) {
    // Fast auto-vectorized hot path for bit-transparent stereo float32 -> 24-bit MSB i32 (LDAC)
    if t == SampleType::F32 && in_ch == 2 && out_ch == 2 {
        let samples = (raw.len() / 8) * 2;
        out.extend(raw[..samples * 4].as_chunks::<4>().0.iter().map(|&b| f32_to_i32(f32::from_le_bytes(b))));
        return;
    }
    let frames = raw.len() / (in_ch * t.bytes());
    let use_ch = out_ch.min(in_ch);
    for f in 0..frames {
        for c in 0..out_ch {
            let i = f * in_ch + c.min(use_ch - 1);
            let s = sample(raw, i, t);
            out.push(match t {
                SampleType::F32 => f32_to_i32(f32::from_le_bytes(s)),
                SampleType::I16 => i16::from_le_bytes([s[0], s[1]]) as i32 * 65536,
                SampleType::I32 => i32::from_le_bytes(s),
            });
        }
    }
}

/// `raw` (interleaved, `in_ch` channels of `t`) as float with `out_ch`
/// channels, the channels picked as [`append_i16`] does, into `out` (one
/// value per sample sent; frames beyond its length are left out). For the
/// playback EQ, which works on float.
pub fn to_f32(raw: &[u8], t: SampleType, in_ch: usize, out_ch: usize, out: &mut [f32]) {
    let frames = (raw.len() / (in_ch * t.bytes())).min(out.len() / out_ch);
    let use_ch = out_ch.min(in_ch);
    for f in 0..frames {
        for c in 0..out_ch {
            let i = f * in_ch + c.min(use_ch - 1);
            let s = sample(raw, i, t);
            out[f * out_ch + c] = match t {
                SampleType::F32 => f32::from_le_bytes(s),
                SampleType::I16 => f32::from(i16::from_le_bytes([s[0], s[1]])) / 32768.0,
                SampleType::I32 => (f64::from(i32::from_le_bytes(s)) / 2_147_483_648.0) as f32,
            };
        }
    }
}

/// Appends `raw` (interleaved, `in_ch` channels of `t`) to `out` as 16-bit
/// with `out_ch` channels, applying runtime-dispatched AVX2 16-bit TPDF
/// dithering when down-quantizing `F32` or `I32` input (`I16` input passes
/// through bit-exact untouched). `out` must have sufficient capacity (zero alloc).
pub fn append_i16_dithered(
    raw: &[u8],
    t: SampleType,
    in_ch: usize,
    out_ch: usize,
    dither: &mut TpdfDither,
    out: &mut Vec<i16>,
) {
    // Explicit AVX2 SIMD stereo hot path (8 samples/vector, zero heap allocations)
    if t == SampleType::F32 && in_ch == 2 && out_ch == 2 {
        let samples = (raw.len() / 8) * 2;
        if samples == 0 {
            return;
        }
        let base = out.len();
        out.resize(base + samples, 0);
        win_sys::simd_dsp::convert_f32_le_bytes_to_i16_tpdf(
            &raw[..samples * 4],
            &mut out[base..base + samples],
            &mut dither.state,
        );
        return;
    }
    let frames = raw.len() / (in_ch * t.bytes());
    let use_ch = out_ch.min(in_ch);
    for f in 0..frames {
        for c in 0..out_ch {
            let i = f * in_ch + c.min(use_ch - 1);
            let s = sample(raw, i, t);
            out.push(match t {
                SampleType::F32 => dither.quantize_f32(f32::from_le_bytes(s)),
                SampleType::I16 => i16::from_le_bytes([s[0], s[1]]),
                SampleType::I32 => dither.quantize_i32(i32::from_le_bytes(s)),
            });
        }
    }
}

/// Appends `raw` as 24-bit MSB-aligned `i32` (LDAC `S32`) with runtime-dispatched
/// AVX2 24-bit TPDF dithering on `F32` input (`I32` passes through bit-exact).
pub fn append_i32_dithered(
    raw: &[u8],
    t: SampleType,
    in_ch: usize,
    out_ch: usize,
    dither: &mut TpdfDither,
    out: &mut Vec<i32>,
) {
    if t == SampleType::F32 && in_ch == 2 && out_ch == 2 {
        let samples = (raw.len() / 8) * 2;
        if samples == 0 {
            return;
        }
        let base = out.len();
        out.resize(base + samples, 0);
        win_sys::simd_dsp::convert_f32_le_bytes_to_i24_msb_tpdf(
            &raw[..samples * 4],
            &mut out[base..base + samples],
            &mut dither.state,
        );
        return;
    }
    let frames = raw.len() / (in_ch * t.bytes());
    let use_ch = out_ch.min(in_ch);
    for f in 0..frames {
        for c in 0..out_ch {
            let i = f * in_ch + c.min(use_ch - 1);
            let s = sample(raw, i, t);
            out.push(match t {
                SampleType::F32 => dither.quantize_f32_to_i24_msb(f32::from_le_bytes(s)),
                SampleType::I16 => i16::from_le_bytes([s[0], s[1]]) as i32 * 65536,
                SampleType::I32 => i32::from_le_bytes(s),
            });
        }
    }
}

/// Float samples appended as 16-bit with runtime-dispatched AVX2 ±1 LSB TPDF dithering
pub fn append_f32_as_i16_dithered(src: &[f32], dither: &mut TpdfDither, out: &mut Vec<i16>) {
    if src.is_empty() {
        return;
    }
    let base = out.len();
    out.resize(base + src.len(), 0);
    win_sys::simd_dsp::convert_f32_to_i16_tpdf(src, &mut out[base..base + src.len()], &mut dither.state);
}

/// Float samples appended as 24-bit MSB `i32` with runtime-dispatched AVX2 ±1 LSB TPDF dithering
pub fn append_f32_as_i32_dithered(src: &[f32], dither: &mut TpdfDither, out: &mut Vec<i32>) {
    if src.is_empty() {
        return;
    }
    let base = out.len();
    out.resize(base + src.len(), 0);
    win_sys::simd_dsp::convert_f32_to_i24_msb_tpdf(src, &mut out[base..base + src.len()], &mut dither.state);
}

/// Float samples appended as 16-bit, as float input is (clamped, truncated)
pub fn append_f32_as_i16(src: &[f32], out: &mut Vec<i16>) {
    out.extend(src.iter().map(|&s| f32_to_i16(s)));
}

/// Float samples appended as 32-bit MSB-aligned, as float input is
pub fn append_f32_as_i32(src: &[f32], out: &mut Vec<i32>) {
    out.extend(src.iter().map(|&s| f32_to_i32(s)));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn float_path_matches_the_direct_one_for_float_input() {
        let v = [0.5f32, -0.25, 1.5, -0.001, 0.75, 0.1];
        let raw = f32_bytes(&v);
        let mut direct = Vec::with_capacity(6);
        append_i16(&raw, SampleType::F32, 2, 2, &mut direct);
        let mut f = [0.0f32; 6];
        to_f32(&raw, SampleType::F32, 2, 2, &mut f);
        let mut via = Vec::with_capacity(6);
        append_f32_as_i16(&f, &mut via);
        assert_eq!(direct, via);
        // Mono doubled, and integers scaled to [-1, 1)
        let mono: Vec<u8> = [16384i16, -32768].iter().flat_map(|s| s.to_le_bytes()).collect();
        let mut f = [0.0f32; 4];
        to_f32(&mono, SampleType::I16, 1, 2, &mut f);
        assert_eq!(f, [0.5, 0.5, -1.0, -1.0]);
    }

    fn f32_bytes(v: &[f32]) -> Vec<u8> {
        v.iter().flat_map(|s| s.to_le_bytes()).collect()
    }

    #[test]
    fn float_to_16_clamps_and_truncates() {
        let mut out = Vec::with_capacity(8);
        append_i16(&f32_bytes(&[0.5, -0.5, 2.0, -2.0]), SampleType::F32, 2, 2, &mut out);
        assert_eq!(out, vec![16383, -16383, 32767, -32767]);
    }

    #[test]
    fn multichannel_keeps_front_pair_and_mono_doubles() {
        let mut out = Vec::with_capacity(8);
        append_i16(&f32_bytes(&[0.5, -0.5, 0.25, 0.1]), SampleType::F32, 4, 2, &mut out);
        assert_eq!(out, vec![16383, -16383]);
        out.clear();
        let mono: Vec<u8> = [1000i16, 2000].iter().flat_map(|s| s.to_le_bytes()).collect();
        append_i16(&mono, SampleType::I16, 1, 2, &mut out);
        assert_eq!(out, vec![1000, 1000, 2000, 2000]);
    }

    #[test]
    fn sixteen_to_32_is_msb_aligned() {
        let mut out = Vec::with_capacity(2);
        let raw: Vec<u8> = [-1i16, 1].iter().flat_map(|s| s.to_le_bytes()).collect();
        append_i32(&raw, SampleType::I16, 2, 2, &mut out);
        assert_eq!(out, vec![-65536, 65536]);
    }

    #[test]
    fn tpdf_dither_is_unbiased_bounded_and_preserves_i16_bit_exact() {
        // I16 input must pass through bit-exact without re-dithering
        let orig = [0i16, 1, -1, 16384, -32768, 32767];
        let raw_i16: Vec<u8> = orig.iter().flat_map(|s| s.to_le_bytes()).collect();
        let mut dither = TpdfDither::default();
        let mut out = Vec::with_capacity(orig.len());
        append_i16_dithered(&raw_i16, SampleType::I16, 2, 2, &mut dither, &mut out);
        assert_eq!(out, orig);

        // Exact digital silence stays bit-exact 0
        assert_eq!(dither.quantize_f32(0.0), 0);
        assert_eq!(dither.quantize_i32(0), 0);

        // Zero-mean and bounded ±1 LSB around DC input (0.25 -> 8191.75)
        let n = 32_768usize;
        let src = vec![0.25f32; n];
        let mut dithered = Vec::with_capacity(n);
        append_f32_as_i16_dithered(&src, &mut dither, &mut dithered);
        let mean: f64 = dithered.iter().map(|&s| f64::from(s)).sum::<f64>() / n as f64;
        assert!((mean - 8191.75).abs() < 0.05, "TPDF dither DC bias too large: mean={mean}");
        assert!(dithered.iter().all(|&s| (s - 8192).abs() <= 2), "TPDF dither exceeded ±1 LSB");

        // Exact clamping at rails
        let rails = [2.0f32, -2.0, 1.0, -1.0];
        let mut rail_out = Vec::with_capacity(4);
        append_f32_as_i16_dithered(&rails, &mut dither, &mut rail_out);
        assert!(rail_out[0] >= 32766);
        assert!(rail_out[1] <= -32766);
        assert!(rail_out[2] >= 32766);
        assert!(rail_out[3] <= -32766);

        // Low-level -78 dBFS sine wave (~4 LSB peak): verify TPDF preserves fundamental
        // accurately without truncation deadzone collapse
        let mut dither2 = TpdfDither::default();
        let amp = 4.0f32 / 32767.0;
        let samples: Vec<f32> =
            (0..4096).map(|i| amp * (2.0 * std::f32::consts::PI * 32.0 * i as f32 / 4096.0).sin()).collect();
        let mut q = Vec::with_capacity(4096);
        append_f32_as_i16_dithered(&samples, &mut dither2, &mut q);
        let mut corr = 0.0f64;
        for (i, &s) in q.iter().enumerate() {
            corr += f64::from(s) * (2.0 * std::f64::consts::PI * 32.0 * i as f64 / 4096.0).sin();
        }
        let recovered_amp = 2.0 * corr / 4096.0;
        assert!((recovered_amp - 4.0).abs() < 0.15, "low-level sine amplitude distorted: {recovered_amp}");
    }

    #[test]
    fn f32_to_i32_is_symmetric_rounded_and_exact_zero() {
        assert_eq!(f32_to_i32(0.0), 0);
        assert_eq!(f32_to_i32(-0.0), 0);
        assert_eq!(f32_to_i32(1.0), i32::MAX);
        assert_eq!(f32_to_i32(-1.0), -i32::MAX);
        assert_eq!(f32_to_i32(0.5), -f32_to_i32(-0.5));
        // 0.5 * 2147483647 = 1073741823.5 -> rounds cleanly to 1073741824 (not truncated to 1073741823)
        assert_eq!(f32_to_i32(0.5), 1_073_741_824);
    }
}
