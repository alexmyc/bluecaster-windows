//! The A2DP sink tool's receive side (developer mode): what a phone or
//! another PC sends to BlueCaster, depacketized and decoded into
//! interleaved 16-bit stereo PCM.
//!
//! Each codec's packets as Android, PipeWire and BlueCaster's own source
//! send them (tools/a2dp_decode reads the same):
//!
//! | Codec | RTP | Media payload |
//! |:--|:--|:--|
//! | SBC, SBC XQ | yes | 1-byte header (frame count), SBC frames |
//! | FastStream | no | SBC frames, each padded to an even length |
//! | AAC | yes | LATM (MCP1, the StreamMuxConfig in band) |
//! | aptX, aptX LL | no | aptX (4 bytes per 4 stereo samples) |
//! | aptX HD | yes | aptX HD (6 bytes per 4 stereo samples) |
//! | Opus, Opus 05 | yes | 1-byte header (frame count 1), one Opus packet |
//! | SSC | yes | one or two frames, each with its own header |
//!
//! LDAC, LHDC V5 and aptX Adaptive are not here: there is no decoder for
//! them, and the tool offers no endpoint for them.

use codec::CodecKind;

mod format;

pub use format::{StreamFormat, stream_format};

/// What [`Decoder`] counted so far
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DecodeStats {
    pub packets: u64,
    /// Codec frames decoded
    pub frames: u64,
    /// Samples per channel decoded
    pub samples: u64,
    /// Packets missing between two that arrived (RTP sequence numbers;
    /// codecs without RTP: none counted)
    pub lost: u64,
    /// Packets or frames the decoder refused
    pub errors: u64,
    /// Media payload bytes
    pub bytes: u64,
}

enum Inner {
    Sbc(btstack_sys::sbc_decoder::SbcDecoder),
    Aac(fdkaac_sys::Decoder),
}

/// Decodes one configured stream
pub struct Decoder {
    format: StreamFormat,
    inner: Inner,
    last_seq: Option<u16>,
    stats: DecodeStats,
    /// Decoder output before it becomes stereo
    pcm: Vec<i16>,
}

/// AAC-LC: 1024 samples, up to 2 channels (a generous buffer for others)
const AAC_MAX_SAMPLES: usize = 8 * 2048;

impl Decoder {
    pub fn new(format: &StreamFormat) -> Result<Decoder, String> {
        let inner = match format.kind {
            CodecKind::Sbc | CodecKind::SbcXq | CodecKind::FastStream => {
                Inner::Sbc(btstack_sys::sbc_decoder::SbcDecoder::new(u32::from(format.channels)))
            }
            CodecKind::Aac => Inner::Aac(
                fdkaac_sys::Decoder::open(fdkaac_sys::ffi::TT_MP4_LATM_MCP1, 1)
                    .ok_or("the AAC decoder did not open")?,
            ),
            other => return Err(format!("{other} has no decoder in this lean LDAC build")),
        };
        Ok(Decoder { format: format.clone(), inner, last_seq: None, stats: DecodeStats::default(), pcm: Vec::new() })
    }

    pub fn format(&self) -> &StreamFormat {
        &self.format
    }

    pub fn stats(&self) -> DecodeStats {
        self.stats
    }

    /// Decodes one media packet as it arrived; appends interleaved stereo
    /// samples at [`StreamFormat::rate`] to `out`
    pub fn decode(&mut self, packet: &[u8], out: &mut Vec<i16>) {
        self.stats.packets += 1;
        let payload = if self.format.has_rtp() {
            match rtp_payload(packet) {
                Some((seq, payload)) => {
                    if let Some(last) = self.last_seq {
                        let gap = seq.wrapping_sub(last).wrapping_sub(1);
                        // A large jump is a restart, not a loss
                        if gap > 0 && gap < 1000 {
                            self.stats.lost += u64::from(gap);
                        }
                    }
                    self.last_seq = Some(seq);
                    payload
                }
                None => {
                    self.stats.errors += 1;
                    return;
                }
            }
        } else {
            packet
        };
        self.stats.bytes += payload.len() as u64;
        match self.format.kind {
            CodecKind::Sbc | CodecKind::SbcXq => self.decode_sbc(payload, out),
            CodecKind::FastStream => self.decode_faststream(payload, out),
            CodecKind::Aac => self.decode_aac(payload, out),
            _ => {}
        }
    }

    fn decode_sbc(&mut self, payload: &[u8], out: &mut Vec<i16>) {
        // The media payload header: fragmented (bit 7) is not used by any
        // source this tool knows
        let Some((&header, mut frames)) = payload.split_first() else { return };
        if header & 0x80 != 0 {
            self.stats.errors += 1;
            return;
        }
        while !frames.is_empty() {
            match self.sbc_frame(frames, out) {
                Some(n) => frames = &frames[n..],
                None => break,
            }
        }
    }

    /// One SBC frame at the start of `data` into `out`; its length
    fn sbc_frame(&mut self, data: &[u8], out: &mut Vec<i16>) -> Option<usize> {
        let Inner::Sbc(dec) = &mut self.inner else { return None };
        let mut pcm = [0i16; btstack_sys::sbc_decoder::SBC_MAX_FRAME_SAMPLES];
        match dec.decode(data, &mut pcm) {
            Ok(f) => {
                let ch = f.channels.max(1) as usize;
                emit(&mut self.stats, &pcm[..f.samples * ch], ch, out);
                Some(f.bytes)
            }
            Err(_) => {
                self.stats.errors += 1;
                None
            }
        }
    }

    /// FastStream: SBC frames without a header, each padded with a zero
    /// byte to an even length
    fn decode_faststream(&mut self, mut payload: &[u8], out: &mut Vec<i16>) {
        while !payload.is_empty() {
            let Some(n) = self.sbc_frame(payload, out) else { break };
            let padded = if n % 2 == 1 && payload.get(n) == Some(&0) { n + 1 } else { n };
            payload = &payload[padded.min(payload.len())..];
        }
    }

    fn decode_aac(&mut self, payload: &[u8], out: &mut Vec<i16>) {
        let Decoder { inner: Inner::Aac(dec), stats, pcm, .. } = self else { return };
        if dec.fill(payload).is_err() {
            stats.errors += 1;
            return;
        }
        pcm.resize(AAC_MAX_SAMPLES, 0);
        loop {
            match dec.decode_frame(pcm, 0) {
                Ok(()) => {
                    let Some(info) = dec.stream_info() else { break };
                    let (n, ch) = (info.frame_size.max(0) as usize, info.num_channels.max(1) as usize);
                    emit(stats, &pcm[..(n * ch).min(pcm.len())], ch, out);
                }
                Err(e) if e.0 == fdkaac_sys::ffi::AAC_DEC_NOT_ENOUGH_BITS => break,
                Err(_) => {
                    // Before the first StreamMuxConfig nothing decodes: not
                    // counted as an error then
                    if stats.frames > 0 {
                        stats.errors += 1;
                    }
                    break;
                }
            }
        }
    }
}

/// One decoded frame (`channels` interleaved) into `out` as stereo
fn emit(stats: &mut DecodeStats, pcm: &[i16], channels: usize, out: &mut Vec<i16>) {
    stereo_into(pcm, channels, out);
    stats.samples += (pcm.len() / channels.max(1)) as u64;
    stats.frames += 1;
}

/// The RTP header's sequence number and the payload after the header
/// (CSRCs, extension and padding taken off)
pub fn rtp_payload(p: &[u8]) -> Option<(u16, &[u8])> {
    if p.len() < 12 || p[0] >> 6 != 2 {
        return None;
    }
    let mut header = 12 + 4 * usize::from(p[0] & 0x0F);
    if p[0] & 0x10 != 0 {
        let ext = p.get(header + 2..header + 4)?;
        header += 4 + 4 * usize::from(u16::from_be_bytes([ext[0], ext[1]]));
    }
    let padding = if p[0] & 0x20 != 0 { usize::from(*p.last()?) } else { 0 };
    if header + padding > p.len() {
        return None;
    }
    Some((u16::from_be_bytes([p[2], p[3]]), &p[header..p.len() - padding]))
}

/// Interleaved samples of `channels` into stereo: mono to both sides, the
/// first two of more
fn stereo_into(pcm: &[i16], channels: usize, out: &mut Vec<i16>) {
    match channels {
        0 => {}
        1 => out.extend(pcm.iter().flat_map(|&s| [s, s])),
        2 => out.extend_from_slice(pcm),
        n => out.extend(pcm.chunks_exact(n).flat_map(|f| [f[0], f[1]])),
    }
}

#[cfg(test)]
mod tests;
