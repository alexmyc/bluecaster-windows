//! AAC encoder (Fraunhofer FDK AAC).
//!
//! A2DP's AAC is MPEG-2/4 AAC-LC; each media packet carries one access unit
//! as a LATM AudioMuxElement with the StreamMuxConfig in band
//! (muxConfigPresent = 1, no LOAS sync layer) and no media payload header,
//! as Android and PipeWire send it. The encoder is fdk-aac, under the
//! Fraunhofer FDK AAC licence (free redistribution with the licence text, but
//! no patent licence: AAC is patent-encumbered and licensing it is the
//! distributor's matter); it is built in the separate `fdkaac-sys` crate
//! (THIRD_PARTY_LICENSES.md §3).

use fdkaac_sys::{Encoder as FdkEncoder, ffi};

use crate::{CodecKind, Encoded, Encoder, EncoderConfig, EncoderError, Pcm, PcmFormat, Quality};

const CODEC: CodecKind = CodecKind::Aac;

/// Worst-case byte overhead of one LATM `AudioMuxElement(muxConfigPresent=1)`
/// header with `HEADER_PERIOD = 1`, `AudioMuxVersion = 1` (`AUDIOMUXVER = 2`),
/// explicit signaling, `PayloadLengthInfo` (up to 4 bytes for <= 1019 B), and
/// byte alignment (~105 bits = 14 bytes; 16 bytes gives a 2-byte safety margin).
///
/// FDK-AAC's `AACENC_PEAK_BITRATE` (`maxBitsPerFrame`) bounds only the raw AAC
/// access unit (`qcOut->totalBits` in `qc_main.cpp`) *before* `tpenc_latm.cpp`
/// prepends the LATM header. Subtracting this reserve guarantees that every
/// wire-level LATM packet strictly obeys both `config.mtu` and the sink's
/// negotiated A2DP `bit_rate` ceiling even during short-block transient bursts.
pub const LATM_HEADER_RESERVE_BYTES: u16 = 16;

/// Target bit rate per quality, as v1 (MediumHigh is LHDC V5 only: High)
fn quality_bitrate(quality: Quality) -> u32 {
    match quality {
        Quality::High | Quality::MediumHigh | Quality::LowLatency => 256_000,
        Quality::Standard => 192_000,
        Quality::Mobile => 128_000,
    }
}

/// fdk-aac's variable bit rate mode (3 medium .. 5 very high) per quality
fn vbr_mode(quality: Quality) -> u32 {
    match quality {
        Quality::High | Quality::MediumHigh | Quality::LowLatency => 5,
        Quality::Standard => 4,
        Quality::Mobile => 3,
    }
}

/// Target audio lowpass bandwidth in Hz for iOS-grade AAC-LC transparency.
///
/// FDK-AAC's built-in CBR table (`bandwidth.cpp`) hard-caps stereo bandwidth at
/// 17,000 Hz even at 256-320 kbps, noticeably rolling off air/sparkle compared
/// to Apple CoreAudio AAC (~19.5-20 kHz at 256 kbps). Setting `AACENC_BANDWIDTH`
/// explicitly unlocks full 20 kHz audible extension when the effective per-channel
/// bit budget permits (avoiding bit starvation if a low-cap sink or tight MTU
/// causes FDK-AAC to step VBR down), while leaving lower bitrates on FDK-AAC's
/// automatic psychoacoustic table (`0`).
fn ios_grade_bandwidth(vbr: bool, quality: Quality, budget_bps: u32, channels: u32, sample_rate: u32) -> u32 {
    let nyquist = sample_rate / 2;
    let per_ch = budget_bps / channels.max(1);
    let target = if vbr {
        match vbr_mode(quality) {
            5 if per_ch >= 104_000 => 20_000,
            5 | 4 if per_ch >= 88_000 => 18_500,
            _ => 0,
        }
    } else if per_ch >= 112_000 {
        20_000
    } else if per_ch >= 90_000 {
        18_500
    } else {
        0
    };
    if target == 0 { 0 } else { target.min(20_000).min(nyquist) }
}

/// AAC-LC encoder for A2DP: 44.1 / 48 kHz, mono or stereo, 16-bit PCM, one
/// 1024-sample access unit per [`Encoder::encode`] call
pub struct AacEncoder {
    enc: FdkEncoder,
    channels: usize,
    /// PCM frames per access unit (1024 for AAC-LC)
    frame_length: usize,
    /// Largest access unit fdk-aac may write (maxOutBufBytes)
    max_out: usize,
    /// Target bit rate in bit/s after the MTU / sink limit
    bitrate: u32,
    /// Effective peak AU bitrate configured via `AACENC_PEAK_BITRATE` (bit/s)
    peak_bitrate: u32,
    /// Effective audio bandwidth reported by fdk-aac after init (Hz)
    bandwidth_hz: u32,
    /// Effective VBR mode (0 = CBR, 1..=5 = VBR)
    bitrate_mode: u32,
    /// Whether FDK-AAC's high-precision Afterburner requantizer is active
    afterburner: bool,
}

impl AacEncoder {
    /// Effective lowpass bandwidth configured in fdk-aac (Hz)
    pub fn bandwidth_hz(&self) -> u32 {
        self.bandwidth_hz
    }

    /// Effective fdk-aac bitrate mode (0 = CBR, 3..=5 = VBR)
    pub fn bitrate_mode(&self) -> u32 {
        self.bitrate_mode
    }

    /// Effective `AACENC_PEAK_BITRATE` configured in fdk-aac (bit/s, LATM-adjusted)
    pub fn peak_bitrate_bps(&self) -> u32 {
        self.peak_bitrate
    }

    /// Whether `AACENC_AFTERBURNER` is active
    pub fn afterburner(&self) -> bool {
        self.afterburner
    }

    pub fn new(config: &EncoderConfig) -> Result<AacEncoder, EncoderError> {
        let unsupported = |what: String| Err(EncoderError::Unsupported { codec: CODEC, what });
        if config.sample_rate != 44100 && config.sample_rate != 48000 {
            return unsupported(format!("sample rate {} (44100 or 48000)", config.sample_rate));
        }
        if config.channels != 1 && config.channels != 2 {
            return unsupported(format!("{} channels (1 or 2)", config.channels));
        }
        // fdk-aac takes 16-bit PCM (INT_PCM); v1 never fed AAC anything else
        if config.bits_per_sample != 16 {
            return unsupported(format!("{}-bit PCM (16)", config.bits_per_sample));
        }

        // Every AAC frame goes out whole in one media packet (no
        // fragmentation), so cap both the bit rate and the peak bit rate so a
        // complete LATM AudioMuxElement fits both the media payload MTU and the
        // sink's negotiated A2DP bit rate ceiling.
        let mtu_bitrate =
            u32::try_from(u64::from(config.mtu) * 8 * u64::from(config.sample_rate) / 1024).unwrap_or(u32::MAX);
        // The configuration's bit rate (the sink's largest), or a lower budget
        // (a further headphone, more headphones), caps it too
        let max_bitrate = match config.peer.aac_max_bitrate {
            0 => mtu_bitrate,
            b => b.min(mtu_bitrate),
        };
        // Reserve the 16-byte in-band LATM StreamMuxConfig + PayloadLengthInfo
        // overhead (~5.5-6.0 kbps) from AACENC_PEAK_BITRATE so wire packets
        // never overshoot `max_bitrate` or `config.mtu` on VBR transient spikes.
        let latm_overhead_bps =
            u32::try_from(u64::from(LATM_HEADER_RESERVE_BYTES) * 8 * u64::from(config.sample_rate) / 1024)
                .unwrap_or(6_000);
        let peak_au_bitrate = max_bitrate.saturating_sub(latm_overhead_bps);
        let dev = crate::dev::overrides();
        let mut bitrate = match dev.aac_bitrate_kbps {
            0 => quality_bitrate(config.quality),
            k => k * 1000,
        };
        if bitrate > max_bitrate {
            if max_bitrate == mtu_bitrate {
                tracing::info!("AAC: bit rate limited to {max_bitrate} bps by the {}-byte media payload", config.mtu);
            } else {
                tracing::info!("AAC: bit rate limited to {max_bitrate} bps by the sink or the stream's budget");
            }
            bitrate = max_bitrate;
        }

        let init_err =
            |what: &str, e: fdkaac_sys::EncError| EncoderError::Init { codec: CODEC, what: format!("{what}: {e}") };
        let mut enc = FdkEncoder::open(0, config.channels).map_err(|e| init_err("aacEncOpen", e))?;
        let channel_mode = if config.channels == 1 { ffi::MODE_1 } else { ffi::MODE_2 };
        // AAC-LC (what A2DP requires), LATM with in-band StreamMuxConfig in
        // every frame (`TT_MP4_LATM_MCP1`, required by A2DP §4.5.3 / RFC 3016
        // because A2DP has no out-of-band AudioSpecificConfig; `HEADER_PERIOD=1`
        // ensures zero-frame decoder recovery after any packet loss),
        // Afterburner for precision requantization, and iOS-grade 20 kHz
        // bandwidth when the effective bit budget permits.
        // AudioMuxVersion 1 (fdk-aac's 2: taraBufferFullness and the ASC
        // length in the StreamMuxConfig) and explicit backward-compatible
        // signaling, as Android (a2dp_aac_encoder.cc) and PipeWire
        // (a2dp-codec-aac.c) send it; fdk-aac's default AudioMuxVersion 0
        // left the JBL Tune 510BT silent (issue #87). The developer override
        // aac_latm_v0 brings back the old StreamMuxConfig.
        let vbr = config.abr;
        let bw_budget = if vbr { peak_au_bitrate } else { bitrate };
        let requested_bw = ios_grade_bandwidth(vbr, config.quality, bw_budget, config.channels, config.sample_rate);
        let mut params = vec![
            // 0 = constant bit rate; 3..5 variable (very high is the
            // High quality's, disabling PNS synthetic noise), the sink having listed VBR
            (ffi::AACENC_BITRATEMODE, "AACENC_BITRATEMODE", if vbr { vbr_mode(config.quality) } else { 0 }),
            (ffi::AACENC_AOT, "AACENC_AOT", ffi::AOT_AAC_LC as u32),
            (ffi::AACENC_SAMPLERATE, "AACENC_SAMPLERATE", config.sample_rate),
            (ffi::AACENC_CHANNELMODE, "AACENC_CHANNELMODE", channel_mode as u32),
            (ffi::AACENC_BITRATE, "AACENC_BITRATE", bitrate),
            (ffi::AACENC_TRANSMUX, "AACENC_TRANSMUX", ffi::TT_MP4_LATM_MCP1 as u32),
            (ffi::AACENC_HEADER_PERIOD, "AACENC_HEADER_PERIOD", 1),
            (ffi::AACENC_AUDIOMUXVER, "AACENC_AUDIOMUXVER", if dev.aac_latm_v0 { 0 } else { 2 }),
            (ffi::AACENC_SIGNALING_MODE, "AACENC_SIGNALING_MODE", if dev.aac_latm_v0 { 0 } else { 1 }),
        ];
        if requested_bw > 0 {
            params.push((ffi::AACENC_BANDWIDTH, "AACENC_BANDWIDTH", requested_bw));
        }
        if !dev.aac_no_peak && peak_au_bitrate > 0 {
            params.push((ffi::AACENC_PEAK_BITRATE, "AACENC_PEAK_BITRATE", peak_au_bitrate));
        }
        if !dev.aac_no_afterburner {
            params.push((ffi::AACENC_AFTERBURNER, "AACENC_AFTERBURNER", 1));
        }
        tracing::debug!(
            "AAC: bit rate {bitrate} bps (quality {:?}, vbr {vbr}, requested bw {requested_bw} Hz, dev override {} kbps), mtu cap {mtu_bitrate}, sink cap {}, peak_au {peak_au_bitrate}, \
             parameters {:?}",
            config.quality,
            dev.aac_bitrate_kbps,
            config.peer.aac_max_bitrate,
            params.iter().map(|&(_, name, value)| (name, value)).collect::<Vec<_>>()
        );
        for (param, name, value) in params {
            enc.set_param(param, value).map_err(|e| init_err(&format!("{name} = {value}"), e))?;
        }
        enc.init().map_err(|e| init_err("initialization", e))?;
        let info = enc.info().map_err(|e| init_err("aacEncInfo", e))?;

        // fdk-aac raises a bit rate below what the configuration needs; then
        // the frames would no longer fit the media payload
        let effective = enc.param(ffi::AACENC_BITRATE);
        let effective_peak = enc.param(ffi::AACENC_PEAK_BITRATE);
        let bandwidth_hz = enc.param(ffi::AACENC_BANDWIDTH);
        let bitrate_mode = enc.param(ffi::AACENC_BITRATEMODE);
        let afterburner = enc.param(ffi::AACENC_AFTERBURNER);
        tracing::debug!(
            "AAC: fdk-aac effective bit rate {effective} bps, peak {effective_peak} bps, mode {bitrate_mode}, bw {bandwidth_hz} Hz, afterburner {afterburner}, delay {} smp, frame length {}, max output {} bytes",
            info.nDelay,
            info.frameLength,
            info.maxOutBufBytes
        );
        if !vbr && effective > mtu_bitrate {
            return unsupported(format!(
                "media MTU {} allows {mtu_bitrate} bps, below the {effective} bps AAC needs",
                config.mtu
            ));
        }

        let encoder = AacEncoder {
            enc,
            channels: config.channels as usize,
            frame_length: info.frameLength as usize,
            max_out: info.maxOutBufBytes as usize,
            bitrate,
            peak_bitrate: effective_peak,
            bandwidth_hz,
            bitrate_mode,
            afterburner: afterburner != 0,
        };
        let mode_label = if bitrate_mode == 0 { "CBR".to_string() } else { format!("VBR{bitrate_mode}") };
        tracing::info!(
            "AAC: rate={} ch={} mtu={} mode={} bitrate={}kbps peak_au={}kbps (wire_cap={}kbps) bw={}Hz afterburner={} delay={}smp frame_len={} max_out={}",
            config.sample_rate,
            config.channels,
            config.mtu,
            mode_label,
            bitrate / 1000,
            effective_peak / 1000,
            max_bitrate / 1000,
            bandwidth_hz,
            afterburner,
            info.nDelay,
            encoder.frame_length,
            encoder.max_out
        );
        Ok(encoder)
    }
}

impl Encoder for AacEncoder {
    fn kind(&self) -> CodecKind {
        CODEC
    }

    fn pcm_format(&self) -> PcmFormat {
        PcmFormat::I16
    }

    /// One access unit: the encoder gets exactly what it encodes per frame,
    /// so it never holds input back and each call yields one frame
    fn pcm_frames_per_encode(&self) -> usize {
        self.frame_length
    }

    fn max_output_bytes(&self) -> usize {
        self.max_out
    }

    fn encode(&mut self, pcm: Pcm<'_>, out: &mut [u8]) -> Result<Encoded, EncoderError> {
        let expected = self.frame_length * self.channels;
        let Pcm::I16(samples) = pcm else {
            return Err(EncoderError::Encode { codec: CODEC, what: "PCM is not I16".into() });
        };
        if samples.len() != expected {
            return Err(EncoderError::InputLength { expected, got: samples.len() });
        }
        if out.len() < self.max_out {
            return Err(EncoderError::OutputTooSmall { have: out.len(), need: self.max_out });
        }
        let result = self
            .enc
            .encode(samples, out)
            .map_err(|e| EncoderError::Encode { codec: CODEC, what: format!("aacEncEncode: {e}") })?;
        if result.in_samples != expected {
            // Not expected with whole frames; samples left out would be lost
            return Err(EncoderError::Encode {
                codec: CODEC,
                what: format!("aacEncEncode took {} of {expected} samples", result.in_samples),
            });
        }
        Ok(Encoded { bytes: result.out_bytes, frames: u32::from(result.out_bytes > 0) })
    }

    fn bitrate_kbps(&self) -> u32 {
        self.bitrate / 1000
    }
}
