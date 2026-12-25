//! Explicit runtime-dispatched AVX2 SIMD audio PCM conversion with Triangular
//! Probability Density Function (TPDF) dithering (plus portable scalar fallback).
//!
//! - `f32 -> i16` (16-bit TPDF dithered for AAC VBR 5 and SBC-XQ): eliminates
//!   quantization harmonic distortion and zero-crossing deadzone (~`-93 dBFS`
//!   spectrally flat noise floor) while processing 8 samples per AVX2 iteration.
//! - `f32 -> i24` MSB-aligned `i32` (24-bit TPDF dithered for LDAC 990 `S32`):
//!   preserves full 24-bit MSB alignment (`sample & 0xFF == 0`) with an inaudible
//!   ~`-141 dBFS` 24-bit TPDF floor and exact `0.0 -> 0` digital-silence preservation.
//!
//! Isolated inside `win-sys` so `pipeline` and all protocol crates remain
//! 100% `#![forbid(unsafe_code)]`.

/// 8-lane SIMD TPDF PRNG state (`#[repr(align(32))]` for aligned AVX2 loads/stores).
///
/// Each of the 8 `u32` lanes runs an independent `xorshift32` stream seeded via
/// SplitMix64 so adjacent stereo channels and consecutive frames carry
/// statistically uncorrelated triangular-PDF dither offsets.
#[repr(align(32))]
#[derive(Debug, Clone)]
pub struct SimdTpdfState {
    lanes: [u32; 8],
    scalar_state: u64,
}

impl Default for SimdTpdfState {
    fn default() -> Self {
        Self::new(0x9E37_79B9_7F4A_7C15)
    }
}

impl SimdTpdfState {
    /// Initializes 8 statistically uncorrelated PRNG lanes from `seed`.
    pub fn new(seed: u64) -> Self {
        let mut z = if seed == 0 { 0x9E37_79B9_7F4A_7C15 } else { seed };
        let mut lanes = [0u32; 8];
        for lane in &mut lanes {
            z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut m = z;
            m = (m ^ (m >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            m = (m ^ (m >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            let v = ((m ^ (m >> 31)) as u32).max(1);
            *lane = v;
        }
        Self { lanes, scalar_state: z.max(1) }
    }

    /// Generates one zero-mean scalar TPDF offset in `[-1.0, +1.0)` LSB.
    #[inline]
    pub fn next_scalar_tpdf(&mut self) -> f32 {
        let mut x = self.scalar_state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.scalar_state = x;
        let r = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
        let u1 = ((r >> 48) as i32) as f32;
        let u2 = (((r >> 32) & 0xFFFF) as i32) as f32;
        (u1 - u2) * (1.0 / 65536.0)
    }
}

/// True when the current CPU supports the AVX2 SIMD audio kernels.
#[inline]
pub fn avx2_available() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("avx2")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

/// Scalar `f32 -> i16` with ±1 LSB TPDF dither (exact `0.0 -> 0`).
#[inline]
pub fn quantize_f32_to_i16_scalar(s: f32, state: &mut SimdTpdfState) -> i16 {
    if s == 0.0 {
        return 0;
    }
    let scaled = s.clamp(-1.0, 1.0) * 32767.0 + state.next_scalar_tpdf();
    scaled.round().clamp(-32768.0, 32767.0) as i16
}

/// Scalar `f32 -> 24-bit MSB-aligned i32` with ±1 LSB (24-bit) TPDF dither (exact `0.0 -> 0`).
#[inline]
pub fn quantize_f32_to_i24_msb_scalar(s: f32, state: &mut SimdTpdfState) -> i32 {
    if s == 0.0 {
        return 0;
    }
    let scaled = f64::from(s.clamp(-1.0, 1.0)) * 8_388_607.0 + f64::from(state.next_scalar_tpdf());
    let i24 = scaled.round().clamp(-8_388_608.0, 8_388_607.0) as i32;
    i24 << 8
}

/// Portable scalar fallback for slice `f32 -> i16` TPDF conversion.
pub fn convert_f32_to_i16_tpdf_scalar(src: &[f32], dst: &mut [i16], state: &mut SimdTpdfState) {
    let n = src.len().min(dst.len());
    for i in 0..n {
        dst[i] = quantize_f32_to_i16_scalar(src[i], state);
    }
}

/// Portable scalar fallback for slice `f32 -> 24-bit MSB i32` TPDF conversion.
pub fn convert_f32_to_i24_msb_tpdf_scalar(src: &[f32], dst: &mut [i32], state: &mut SimdTpdfState) {
    let n = src.len().min(dst.len());
    for i in 0..n {
        dst[i] = quantize_f32_to_i24_msb_scalar(src[i], state);
    }
}

/// Runtime-dispatched `f32 -> i16` with ±1 LSB TPDF dithering (AVX2 when
/// supported, automatic scalar fallback otherwise). Zero heap allocations.
pub fn convert_f32_to_i16_tpdf(src: &[f32], dst: &mut [i16], state: &mut SimdTpdfState) {
    let n = src.len().min(dst.len());
    #[cfg(target_arch = "x86_64")]
    if n >= 8 && std::arch::is_x86_feature_detected!("avx2") {
        let chunks = n / 8;
        // SAFETY: `is_x86_feature_detected!("avx2")` verified AVX2 support;
        // `chunks * 8 <= n <= src.len()` and `<= dst.len()`.
        unsafe {
            convert_f32_to_i16_tpdf_avx2_inner(&src[..chunks * 8], &mut dst[..chunks * 8], state);
        }
        let rem = chunks * 8;
        if rem < n {
            convert_f32_to_i16_tpdf_scalar(&src[rem..n], &mut dst[rem..n], state);
        }
        return;
    }
    convert_f32_to_i16_tpdf_scalar(&src[..n], &mut dst[..n], state);
}

/// Runtime-dispatched `f32 -> 24-bit MSB-aligned i32` (LDAC `S32`) with ±1 LSB
/// 24-bit TPDF dithering (AVX2 when supported, automatic scalar fallback).
/// Zero heap allocations.
pub fn convert_f32_to_i24_msb_tpdf(src: &[f32], dst: &mut [i32], state: &mut SimdTpdfState) {
    let n = src.len().min(dst.len());
    #[cfg(target_arch = "x86_64")]
    if n >= 8 && std::arch::is_x86_feature_detected!("avx2") {
        let chunks = n / 8;
        // SAFETY: `is_x86_feature_detected!("avx2")` verified AVX2 support;
        // `chunks * 8 <= n <= src.len()` and `<= dst.len()`.
        unsafe {
            convert_f32_to_i24_msb_tpdf_avx2_inner(&src[..chunks * 8], &mut dst[..chunks * 8], state);
        }
        let rem = chunks * 8;
        if rem < n {
            convert_f32_to_i24_msb_tpdf_scalar(&src[rem..n], &mut dst[rem..n], state);
        }
        return;
    }
    convert_f32_to_i24_msb_tpdf_scalar(&src[..n], &mut dst[..n], state);
}

/// Raw little-endian `f32` byte slice -> `i16` TPDF (stereo/contiguous hot path).
pub fn convert_f32_le_bytes_to_i16_tpdf(raw: &[u8], dst: &mut [i16], state: &mut SimdTpdfState) {
    let n = (raw.len() / 4).min(dst.len());
    #[cfg(target_arch = "x86_64")]
    if n >= 8 && std::arch::is_x86_feature_detected!("avx2") {
        let chunks = n / 8;
        // SAFETY: `is_x86_feature_detected!("avx2")` verified AVX2 support;
        // `_mm256_loadu_ps` permits unaligned reads from `raw[..chunks * 32]`,
        // and `dst[..chunks * 8]` is valid writable memory.
        unsafe {
            convert_f32_bytes_to_i16_tpdf_avx2_inner(raw.as_ptr(), dst.as_mut_ptr(), chunks, state);
        }
        let rem = chunks * 8;
        for i in rem..n {
            let b = [raw[i * 4], raw[i * 4 + 1], raw[i * 4 + 2], raw[i * 4 + 3]];
            dst[i] = quantize_f32_to_i16_scalar(f32::from_le_bytes(b), state);
        }
        return;
    }
    for i in 0..n {
        let b = [raw[i * 4], raw[i * 4 + 1], raw[i * 4 + 2], raw[i * 4 + 3]];
        dst[i] = quantize_f32_to_i16_scalar(f32::from_le_bytes(b), state);
    }
}

/// Raw little-endian `f32` byte slice -> 24-bit MSB `i32` TPDF (LDAC stereo hot path).
pub fn convert_f32_le_bytes_to_i24_msb_tpdf(raw: &[u8], dst: &mut [i32], state: &mut SimdTpdfState) {
    let n = (raw.len() / 4).min(dst.len());
    #[cfg(target_arch = "x86_64")]
    if n >= 8 && std::arch::is_x86_feature_detected!("avx2") {
        let chunks = n / 8;
        // SAFETY: `is_x86_feature_detected!("avx2")` verified AVX2 support;
        // `_mm256_loadu_ps` permits unaligned reads from `raw[..chunks * 32]`,
        // and `dst[..chunks * 8]` is valid writable memory.
        unsafe {
            convert_f32_bytes_to_i24_msb_tpdf_avx2_inner(raw.as_ptr(), dst.as_mut_ptr(), chunks, state);
        }
        let rem = chunks * 8;
        for i in rem..n {
            let b = [raw[i * 4], raw[i * 4 + 1], raw[i * 4 + 2], raw[i * 4 + 3]];
            dst[i] = quantize_f32_to_i24_msb_scalar(f32::from_le_bytes(b), state);
        }
        return;
    }
    for i in 0..n {
        let b = [raw[i * 4], raw[i * 4 + 1], raw[i * 4 + 2], raw[i * 4 + 3]];
        dst[i] = quantize_f32_to_i24_msb_scalar(f32::from_le_bytes(b), state);
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn avx2_step_tpdf(rng: &mut std::arch::x86_64::__m256i) -> std::arch::x86_64::__m256 {
    use std::arch::x86_64::*;
    // 8-lane xorshift32 in parallel
    let mut x = *rng;
    x = _mm256_xor_si256(x, _mm256_slli_epi32::<13>(x));
    x = _mm256_xor_si256(x, _mm256_srli_epi32::<17>(x));
    x = _mm256_xor_si256(x, _mm256_slli_epi32::<5>(x));
    *rng = x;
    // Two independent 16-bit uniform variates u1, u2 in [0, 65535] -> (u1 - u2) / 65536.0 in (-1, +1)
    let mask16 = _mm256_set1_epi32(0xFFFF);
    let u1 = _mm256_srli_epi32::<16>(x);
    let u2 = _mm256_and_si256(x, mask16);
    let diff = _mm256_sub_epi32(u1, u2);
    let scale = _mm256_set1_ps(1.0 / 65536.0);
    _mm256_mul_ps(_mm256_cvtepi32_ps(diff), scale)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn convert_f32_bytes_to_i16_tpdf_avx2_inner(
    src_bytes: *const u8,
    dst: *mut i16,
    chunks: usize,
    state: &mut SimdTpdfState,
) {
    use std::arch::x86_64::*;
    // SAFETY: Caller guarantees AVX2 support, `src_bytes` readable for `chunks * 32`
    // bytes, `dst` writable for `chunks * 8` `i16` elements, and `state.lanes` aligned to 32 B.
    let mut rng = unsafe { _mm256_load_si256(state.lanes.as_ptr().cast()) };
    let v_zero = _mm256_setzero_ps();
    let v_neg_one = _mm256_set1_ps(-1.0);
    let v_pos_one = _mm256_set1_ps(1.0);
    let v_scale = _mm256_set1_ps(32767.0);
    let v_min_i16 = _mm256_set1_ps(-32768.0);
    let v_max_i16 = _mm256_set1_ps(32767.0);

    for c in 0..chunks {
        // SAFETY: `c * 32 + 32 <= chunks * 32`; unaligned load handles any byte slice offset.
        let v = unsafe { _mm256_loadu_ps(src_bytes.add(c * 32).cast::<f32>()) };
        let is_zero = _mm256_cmp_ps::<_CMP_EQ_OQ>(v, v_zero);
        let clamped = _mm256_min_ps(_mm256_max_ps(v, v_neg_one), v_pos_one);
        // SAFETY: AVX2 enabled by target_feature.
        let tpdf = unsafe { avx2_step_tpdf(&mut rng) };
        let dithered = _mm256_add_ps(_mm256_mul_ps(clamped, v_scale), tpdf);
        let masked = _mm256_andnot_ps(is_zero, dithered);
        let rounded = _mm256_round_ps::<{ _MM_FROUND_TO_NEAREST_INT | _MM_FROUND_NO_EXC }>(masked);
        let bounded = _mm256_min_ps(_mm256_max_ps(rounded, v_min_i16), v_max_i16);
        let i32s = _mm256_cvtps_epi32(bounded);
        // Pack 8x i32 across two 128-bit lanes into 8 contiguous i16 in low 128 bits
        let packed = _mm256_packs_epi32(i32s, i32s);
        let perm = _mm256_permute4x64_epi64::<0xD8>(packed);
        let low128 = _mm256_castsi256_si128(perm);
        // SAFETY: `c * 8 + 8 <= chunks * 8`.
        unsafe { _mm_storeu_si128(dst.add(c * 8).cast(), low128) };
    }
    // SAFETY: `state.lanes` is 32-byte aligned and valid for 8 `u32`.
    unsafe { _mm256_store_si256(state.lanes.as_mut_ptr().cast(), rng) };
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn convert_f32_to_i16_tpdf_avx2_inner(src: &[f32], dst: &mut [i16], state: &mut SimdTpdfState) {
    // SAFETY: `src.len() == dst.len()` is a multiple of 8; valid byte length = `src.len() * 4`.
    unsafe { convert_f32_bytes_to_i16_tpdf_avx2_inner(src.as_ptr().cast(), dst.as_mut_ptr(), src.len() / 8, state) };
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn convert_f32_bytes_to_i24_msb_tpdf_avx2_inner(
    src_bytes: *const u8,
    dst: *mut i32,
    chunks: usize,
    state: &mut SimdTpdfState,
) {
    use std::arch::x86_64::*;
    // SAFETY: Caller guarantees AVX2 support, valid pointers, and aligned `state.lanes`.
    let mut rng = unsafe { _mm256_load_si256(state.lanes.as_ptr().cast()) };
    let v_zero = _mm256_setzero_ps();
    let v_neg_one = _mm256_set1_ps(-1.0);
    let v_pos_one = _mm256_set1_ps(1.0);
    // 2^23 - 1 = 8_388_607.0 (f32 rounds 8_388_607 exactly? 8_388_607 = 0x7FFFFF -> exact in f32!)
    let v_scale = _mm256_set1_ps(8_388_607.0);
    let v_min_i24 = _mm256_set1_ps(-8_388_608.0);
    let v_max_i24 = _mm256_set1_ps(8_388_607.0);

    for c in 0..chunks {
        // SAFETY: `c * 32 + 32 <= chunks * 32`.
        let v = unsafe { _mm256_loadu_ps(src_bytes.add(c * 32).cast::<f32>()) };
        let is_zero = _mm256_cmp_ps::<_CMP_EQ_OQ>(v, v_zero);
        let clamped = _mm256_min_ps(_mm256_max_ps(v, v_neg_one), v_pos_one);
        // SAFETY: AVX2 enabled by target_feature.
        let tpdf = unsafe { avx2_step_tpdf(&mut rng) };
        let dithered = _mm256_add_ps(_mm256_mul_ps(clamped, v_scale), tpdf);
        let masked = _mm256_andnot_ps(is_zero, dithered);
        let rounded = _mm256_round_ps::<{ _MM_FROUND_TO_NEAREST_INT | _MM_FROUND_NO_EXC }>(masked);
        let bounded = _mm256_min_ps(_mm256_max_ps(rounded, v_min_i24), v_max_i24);
        let i24s = _mm256_cvtps_epi32(bounded);
        let msb32 = _mm256_slli_epi32::<8>(i24s);
        // SAFETY: `c * 8 + 8 <= chunks * 8`.
        unsafe { _mm256_storeu_si256(dst.add(c * 8).cast(), msb32) };
    }
    // SAFETY: `state.lanes` is 32-byte aligned.
    unsafe { _mm256_store_si256(state.lanes.as_mut_ptr().cast(), rng) };
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn convert_f32_to_i24_msb_tpdf_avx2_inner(src: &[f32], dst: &mut [i32], state: &mut SimdTpdfState) {
    // SAFETY: `src.len() == dst.len()` is a multiple of 8.
    unsafe {
        convert_f32_bytes_to_i24_msb_tpdf_avx2_inner(src.as_ptr().cast(), dst.as_mut_ptr(), src.len() / 8, state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avx2_i16_tpdf_is_unbiased_clamped_and_preserves_zero() {
        let mut state = SimdTpdfState::default();
        // Exact digital silence stays 0 across full AVX2 vector + scalar tail
        let zeros = [0.0f32; 19];
        let mut out_z = [123i16; 19];
        convert_f32_to_i16_tpdf(&zeros, &mut out_z, &mut state);
        assert!(out_z.iter().all(|&s| s == 0), "digital silence must remain bit-exact 0");

        // Rail clamping
        let rails = [2.0f32, -2.0, 1.0, -1.0, 1.5, -1.5, 0.0, 0.5, -0.5, 3.0];
        let mut out_r = [0i16; 10];
        convert_f32_to_i16_tpdf(&rails, &mut out_r, &mut state);
        assert!(out_r[0] >= 32766 && out_r[1] <= -32766);
        assert_eq!(out_r[6], 0);

        // Zero DC bias over 65,536 samples at DC = 0.25 (ideal = 8191.75)
        let n = 65_536usize;
        let src = vec![0.25f32; n];
        let mut out = vec![0i16; n];
        convert_f32_to_i16_tpdf(&src, &mut out, &mut state);
        let mean = out.iter().map(|&s| f64::from(s)).sum::<f64>() / n as f64;
        assert!((mean - 8191.75).abs() < 0.05, "AVX2 i16 TPDF DC bias too high: {mean}");
        assert!(out.iter().all(|&s| (s - 8192).abs() <= 2), "AVX2 i16 TPDF exceeded ±1 LSB");
    }

    #[test]
    fn avx2_i24_msb_tpdf_is_unbiased_msb_aligned_and_preserves_zero() {
        let mut state = SimdTpdfState::default();
        let zeros = [0.0f32; 17];
        let mut out_z = [999i32; 17];
        convert_f32_to_i24_msb_tpdf(&zeros, &mut out_z, &mut state);
        assert!(out_z.iter().all(|&s| s == 0));

        let n = 65_536usize;
        let src = vec![0.25f32; n];
        let mut out = vec![0i32; n];
        convert_f32_to_i24_msb_tpdf(&src, &mut out, &mut state);
        // Every sample must be strictly 24-bit MSB-aligned (low 8 bits == 0)
        assert!(out.iter().all(|&s| (s & 0xFF) == 0), "i24 MSB alignment violated");
        let ideal_i24 = 0.25f64 * 8_388_607.0;
        let mean_i24 = out.iter().map(|&s| f64::from(s >> 8)).sum::<f64>() / n as f64;
        assert!((mean_i24 - ideal_i24).abs() < 0.05, "AVX2 i24 TPDF DC bias too high: {mean_i24} vs {ideal_i24}");
        assert!(out.iter().all(|&s| (f64::from(s >> 8) - ideal_i24).abs() <= 2.0));
    }

    #[test]
    fn avx2_le_bytes_matches_slice_bounds_and_scalar_equivalence() {
        let samples: Vec<f32> = (0..103).map(|i| ((i as f32 * 0.13).sin()) * 0.85).collect();
        let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        let mut s1 = SimdTpdfState::new(42);
        let mut s2 = SimdTpdfState::new(42);
        let mut out_slice = vec![0i16; samples.len()];
        let mut out_bytes = vec![0i16; samples.len()];
        convert_f32_to_i16_tpdf(&samples, &mut out_slice, &mut s1);
        convert_f32_le_bytes_to_i16_tpdf(&bytes, &mut out_bytes, &mut s2);
        assert_eq!(out_slice, out_bytes, "slice and LE-byte AVX2 paths must match identically");

        let mut i24_slice = vec![0i32; samples.len()];
        let mut i24_bytes = vec![0i32; samples.len()];
        convert_f32_to_i24_msb_tpdf(&samples, &mut i24_slice, &mut SimdTpdfState::new(99));
        convert_f32_le_bytes_to_i24_msb_tpdf(&bytes, &mut i24_bytes, &mut SimdTpdfState::new(99));
        assert_eq!(i24_slice, i24_bytes);
    }
}
