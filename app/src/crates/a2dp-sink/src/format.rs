//! A configured stream's format: the codec, its rate and channels, read
//! from the configuration a source set (SBC and AAC: BTstack's event
//! already holds rate and channels; vendor codecs: their codec information)

use codec::CodecKind;
use codec::caps::{
    APTX_CODEC_ID, APTX_VENDOR_ID, APTXHD_CODEC_ID, APTXHD_VENDOR_ID, APTXLL_CODEC_ID, APTXLL_VENDOR_ID,
    APTXLL_VENDOR_ID2, FASTSTREAM_CODEC_ID, FASTSTREAM_VENDOR_ID, OPUS_CODEC_ID, OPUS_VENDOR_ID, OPUS05_CODEC_ID,
    OPUS05_VENDOR_ID, SSC_CODEC_ID, SSC_VENDOR_ID,
};

/// What a [`crate::Decoder`] decodes
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamFormat {
    pub kind: CodecKind,
    /// Sample rate of the decoded audio
    pub rate: u32,
    /// Channels the source sends (the decoded audio is always stereo)
    pub channels: u8,
    /// A short description for the log and the tool's screen
    pub description: String,
}

impl StreamFormat {
    /// The packets start with an RTP header
    pub fn has_rtp(&self) -> bool {
        !matches!(self.kind, CodecKind::Aptx | CodecKind::AptxLl | CodecKind::FastStream)
    }
}

/// The format of a stream of `kind`: SBC and AAC with the `rate` and
/// `channels` of their configuration, vendor codecs from `info` (their codec
/// information, vendor and codec ID first)
pub fn stream_format(kind: CodecKind, rate: u32, channels: u8, info: &[u8]) -> Result<StreamFormat, String> {
    let f = |rate: u32, channels: u8, description: String| {
        if rate == 0 || channels == 0 {
            Err(format!("{kind}: no rate or channels in the configuration {info:02X?}"))
        } else {
            Ok(StreamFormat { kind, rate, channels, description })
        }
    };
    match kind {
        CodecKind::Sbc | CodecKind::SbcXq | CodecKind::Aac => {
            f(rate, channels, format!("{kind}, {} kHz, {}", khz(rate), channel_text(channels)))
        }
        _ => {
            let (vendor, codec) = vendor_ids(info).ok_or_else(|| format!("{kind}: no codec information"))?;
            let byte = |i: usize| info.get(i).copied().unwrap_or(0);
            match kind {
                CodecKind::Aptx | CodecKind::AptxHd | CodecKind::AptxLl => {
                    let ids = match kind {
                        CodecKind::Aptx => vendor == APTX_VENDOR_ID && codec == APTX_CODEC_ID,
                        CodecKind::AptxHd => vendor == APTXHD_VENDOR_ID && codec == APTXHD_CODEC_ID,
                        _ => (vendor == APTXLL_VENDOR_ID || vendor == APTXLL_VENDOR_ID2) && codec == APTXLL_CODEC_ID,
                    };
                    if !ids {
                        return Err(format!("{kind}: another codec's information"));
                    }
                    let rate = match byte(6) & 0xF0 {
                        0x10 => 48_000,
                        0x20 => 44_100,
                        0x40 => 32_000,
                        0x80 => 16_000,
                        _ => 0,
                    };
                    // aptX is stereo; mono is not defined for A2DP sources
                    let channels = if byte(6) & 0x0F == 0x02 { 2 } else { 0 };
                    f(rate, channels, format!("{kind}, {} kHz, stereo", khz(rate)))
                }
                CodecKind::FastStream => {
                    if vendor != FASTSTREAM_VENDOR_ID || codec != FASTSTREAM_CODEC_ID {
                        return Err(format!("{kind}: another codec's information"));
                    }
                    let rate = match byte(7) & 0x0F {
                        0x01 => 48_000,
                        0x02 => 44_100,
                        _ => 0,
                    };
                    f(rate, 2, format!("FastStream, {} kHz", khz(rate)))
                }
                CodecKind::Opus => {
                    if vendor != OPUS_VENDOR_ID || codec != OPUS_CODEC_ID {
                        return Err(format!("{kind}: another codec's information"));
                    }
                    let v = byte(6);
                    let channels = match v & 0x07 {
                        0x01 => 1,
                        0x02 | 0x04 => 2,
                        _ => 0,
                    };
                    let rate = if v & 0x80 != 0 { 48_000 } else { 0 };
                    let ms = if v & 0x10 != 0 { 20 } else { 10 };
                    f(rate, channels, format!("Opus, 48 kHz, {}, {ms} ms", channel_text(channels)))
                }
                CodecKind::Opus05 => {
                    if vendor != OPUS05_VENDOR_ID || codec != OPUS05_CODEC_ID {
                        return Err(format!("{kind}: another codec's information"));
                    }
                    // The main direction's channels (one stream: mono, or
                    // stereo as one coupled stream)
                    let channels = byte(6);
                    if channels > 2 {
                        return Err(format!("Opus 05: {channels} channels"));
                    }
                    f(48_000, channels, format!("Opus 05, 48 kHz, {}", channel_text(channels)))
                }
                CodecKind::Ssc => {
                    if vendor != SSC_VENDOR_ID || codec != SSC_CODEC_ID {
                        return Err(format!("{kind}: another codec's information"));
                    }
                    let (rate, bits) = match byte(6) & !0x08 {
                        0x20 => (44_100, 16),
                        0x10 => (48_000, 16),
                        0x04 => (48_000, 24),
                        0x02 => (96_000, 24),
                        _ => (0, 0),
                    };
                    f(rate, 2, format!("SSC, {} kHz, {bits}-bit", khz(rate)))
                }
                _ => Err(format!("{kind} has no decoder")),
            }
        }
    }
}

fn vendor_ids(info: &[u8]) -> Option<(u32, u16)> {
    let b = info.get(..6)?;
    Some((u32::from_le_bytes([b[0], b[1], b[2], b[3]]), u16::from_le_bytes([b[4], b[5]])))
}

fn khz(rate: u32) -> String {
    if rate.is_multiple_of(1000) { (rate / 1000).to_string() } else { format!("{:.1}", f64::from(rate) / 1000.0) }
}

fn channel_text(channels: u8) -> &'static str {
    if channels == 1 { "mono" } else { "stereo" }
}
