//! Packs codec frames into A2DP media payloads.
//!
//! Frames are collected until the next would not fit the payload size; each
//! round of the encode thread ends with a flush, so a packet never waits for
//! the next round (as v1). The media payload header goes in front: SBC,
//! LDAC and Opus (and Opus 05) carry the frame count in the low 4 bits (no fragmentation),
//! LHDC V5 the frame count shifted left by 2 and a sequence number; the
//! others none. LDAC, Opus and AAC send each encoder output as a packet of its
//! own. FastStream packets are always three padded SBC frames (PipeWire), so
//! a round does not flush a partly filled one ([`Packetizer::end_round`]).
//! aptX Adaptive's encoder outputs whole media packets, its own RTP header
//! included: each goes out as is. SSC has no media payload header either: its
//! encoder outputs whole payloads of one or two frames, and its RTP timestamp
//! counts packets (1, 2, 3, ...) as a Galaxy phone's does, not samples.

use bt_host::media::{MAX_MEDIA_PACKET_SIZE, MediaPacket, RTP_HEADER_SIZE};
use codec::CodecKind;

/// L2CAP basic header overhead (4 bytes) before the RTP header inside each ACL frame.
pub const L2CAP_HEADER_SIZE: usize = 4;
/// Bluetooth Classic EDR `2-DH5` maximum baseband ACL payload (bytes).
pub const EDR_2DH5_MAX_ACL: usize = 679;
/// Bluetooth Classic EDR `3-DH5` maximum baseband ACL payload (bytes).
pub const EDR_3DH5_MAX_ACL: usize = 1021;
/// Largest AVDTP media payload (RTP + L2CAP excluded) that fits cleanly inside
/// a single `2-DH5` slot without spilling into a second baseband packet (`679 - 16 = 663 B`).
pub const EDR_2DH5_MAX_MEDIA: u16 = (EDR_2DH5_MAX_ACL - L2CAP_HEADER_SIZE - RTP_HEADER_SIZE) as u16;
/// Largest AVDTP media payload (RTP + L2CAP excluded) that fits cleanly inside
/// a single `3-DH5` slot without spilling into a second baseband packet (`1021 - 16 = 1005 B`).
pub const EDR_3DH5_MAX_MEDIA: u16 = (EDR_3DH5_MAX_ACL - L2CAP_HEADER_SIZE - RTP_HEADER_SIZE) as u16;

/// Target Bluetooth EDR baseband slot boundary used to eliminate split-slot
/// air-time waste and reduce 2.4 GHz collision probability.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdrSlotMode {
    /// EDR 2 Mbps (`2-DH5`, 679 B ACL ceiling -> 663 B media payload max).
    TwoDh5,
    /// EDR 3 Mbps (`3-DH5`, 1021 B ACL ceiling -> 1005 B media payload max).
    ThreeDh5,
}

impl EdrSlotMode {
    pub const fn max_acl_bytes(self) -> usize {
        match self {
            EdrSlotMode::TwoDh5 => EDR_2DH5_MAX_ACL,
            EdrSlotMode::ThreeDh5 => EDR_3DH5_MAX_ACL,
        }
    }

    pub const fn max_media_mtu(self) -> u16 {
        match self {
            EdrSlotMode::TwoDh5 => EDR_2DH5_MAX_MEDIA,
            EdrSlotMode::ThreeDh5 => EDR_3DH5_MAX_MEDIA,
        }
    }
}

/// Aligns a peer-negotiated AVDTP media `mtu` strictly within the chosen EDR
/// baseband slot boundary (`2-DH5` or `3-DH5`) so L2CAP + RTP + media never
/// overflows by a few bytes into a second split baseband slot.
pub fn edr_aligned_mtu(negotiated_mtu: u16, mode: EdrSlotMode) -> u16 {
    negotiated_mtu.min(mode.max_media_mtu())
}

/// Each encoder output is a packet of its own. libldac sizes each output for
/// one packet (frames per 2-DH5 / 3-DH5): send it as is, as Android does,
/// rather than merging outputs. Opus: one frame per packet (Android;
/// PipeWire's decoder takes no other). AAC: one LATM AudioMuxElement per
/// packet; concatenated ones (small frames of quiet audio) are not
/// decodable, and sinks such as the JBL Tune 510BT stay silent (issue #87).
/// aptX Adaptive: one RTP packet per output. SSC: one or two frames per
/// packet as a Galaxy phone sends them, which its encoder outputs together.
fn one_output_per_packet(kind: CodecKind) -> bool {
    matches!(
        kind,
        CodecKind::Ldac
            | CodecKind::Opus
            | CodecKind::Opus05
            | CodecKind::Aac
            | CodecKind::AptxAdaptive
            | CodecKind::Ssc
    )
}

pub struct Packetizer {
    kind: CodecKind,
    header: usize,
    /// Largest codec data per packet (header excluded)
    max_raw: usize,
    packet: MediaPacket,
    frames: u32,
    first_ts: u32,
    last_frame_len: usize,
    lhdc_seq: u8,
    /// SSC: packets sent in this stream, the RTP timestamp of the last
    ssc_packets: u32,
    /// Dynamic 2.4 GHz congestion coalescing: when true for multi-frame codecs
    /// (`SBC` / `SBC-XQ`), holds partial packets at `end_round` whenever another
    /// complete frame fits inside the EDR slot boundary, cutting RF packet count.
    congestion_coalesce: bool,
}

/// Codec data that fits one media payload of `mtu` bytes (RTP header
/// excluded) for `kind`
pub fn max_raw(kind: CodecKind, mtu: u16, sample_rate: u32) -> usize {
    let mtu = mtu as usize;
    match kind {
        CodecKind::Sbc | CodecKind::SbcXq | CodecKind::Ldac | CodecKind::Opus | CodecKind::Opus05 => mtu - 1,
        CodecKind::LhdcV5 => mtu - 2,
        // The encoder's RTP header and one codec packet
        CodecKind::AptxAdaptive => (mtu + RTP_HEADER_SIZE).min(MAX_MEDIA_PACKET_SIZE),
        // No RTP header, no media payload header: three 72-byte frames
        CodecKind::FastStream => (mtu + RTP_HEADER_SIZE).min(codec::sbc::FASTSTREAM_MAX_PAYLOAD),
        // aptX and aptX LL go without the RTP header: the whole L2CAP MTU is
        // payload; whole 4-byte aptX frames
        CodecKind::Aptx | CodecKind::AptxLl => {
            let mut max = (mtu + RTP_HEADER_SIZE).min(MAX_MEDIA_PACKET_SIZE);
            if kind == CodecKind::AptxLl && sample_rate > 0 {
                // Low latency: packets of at most ~7.5 ms like PipeWire (4
                // bytes per 4 samples: samples = bytes)
                let ll = (sample_rate as usize * 75) / 10000;
                if ll >= 4 {
                    max = max.min(ll);
                }
            }
            max & !3
        }
        _ => mtu,
    }
}

impl Packetizer {
    pub fn new(kind: CodecKind, mtu: u16, sample_rate: u32) -> Packetizer {
        let header = kind.media_header_len();
        let max_raw = max_raw(kind, mtu, sample_rate).min(MAX_MEDIA_PACKET_SIZE - header);
        tracing::debug!(
            "packetizer: {kind}, mtu {mtu}, {sample_rate} Hz, media header {header} bytes, up to {max_raw} codec \
             bytes per packet, rtp {}, {}",
            kind.uses_rtp(),
            if one_output_per_packet(kind) { "one encoder output per packet" } else { "frames merged up to the limit" }
        );
        Packetizer {
            kind,
            header,
            max_raw,
            packet: MediaPacket { len: header as u16, rtp: kind.uses_rtp(), ..Default::default() },
            frames: 0,
            first_ts: 0,
            last_frame_len: 0,
            lhdc_seq: 0,
            ssc_packets: 0,
            congestion_coalesce: false,
        }
    }

    /// Creates a packetizer whose effective media MTU is aligned strictly within
    /// the selected Bluetooth EDR baseband slot boundary (`2-DH5` or `3-DH5`).
    pub fn new_edr_aligned(kind: CodecKind, mtu: u16, sample_rate: u32, mode: EdrSlotMode) -> Packetizer {
        Self::new(kind, edr_aligned_mtu(mtu, mode), sample_rate)
    }

    /// Enables or disables dynamic RF congestion coalescing for multi-frame codecs.
    pub fn set_congestion_coalesce(&mut self, active: bool) {
        self.congestion_coalesce = active;
    }

    /// Maximum codec payload bytes per packet (excluding media payload header).
    pub fn max_raw_bytes(&self) -> usize {
        self.max_raw
    }

    pub fn reset(&mut self) {
        self.packet.len = self.header as u16;
        self.frames = 0;
        self.last_frame_len = 0;
        self.lhdc_seq = 0;
        self.ssc_packets = 0;
    }

    fn raw_len(&self) -> usize {
        self.packet.len as usize - self.header
    }

    /// Adds one encoder output (`frames` codec frames whose first sample has
    /// RTP timestamp `timestamp`); returns the packets sent through `send`
    pub fn push(&mut self, data: &[u8], frames: u32, timestamp: u32, send: &mut dyn FnMut(&MediaPacket)) -> u32 {
        let mut sent = 0;
        // SBC and LDAC count frames in 4 bits: a packet holds at most 15
        let count_full = self.header == 1 && self.frames + frames > 15;
        if (self.raw_len() + data.len() > self.max_raw || count_full) && self.frames > 0 {
            sent += self.flush(send);
        }
        if self.frames == 0 && self.raw_len() == 0 {
            self.first_ts = timestamp;
        }
        let at = self.packet.len as usize;
        if at + data.len() <= MAX_MEDIA_PACKET_SIZE {
            self.packet.data[at..at + data.len()].copy_from_slice(data);
            self.packet.len += data.len() as u16;
            self.frames += frames;
            if frames == 1 && !data.is_empty() {
                self.last_frame_len = data.len();
            }
        } else {
            tracing::debug!(
                "packetizer: {} byte encoder output dropped, larger than a packet ({} free)",
                data.len(),
                MAX_MEDIA_PACKET_SIZE - at
            );
        }
        if one_output_per_packet(self.kind) {
            sent += self.flush(send);
        }
        sent
    }

    /// The end of an encode round: sends what is collected, except a
    /// FastStream or SBC-XQ packet that still has room for another complete
    /// frame; returns the packets sent (0 or 1).
    pub fn end_round(&mut self, send: &mut dyn FnMut(&MediaPacket)) -> u32 {
        if self.kind == CodecKind::FastStream && self.raw_len() < self.max_raw {
            return 0;
        }
        // SBC-XQ emits constant-size frames (e.g. 184 B at 48 kHz Dual Channel
        // bitpool 43 = 552 kbps). 10 ms WASAPI rounds produce 3.75 frames/round
        // (3, 4, 4, 4); flushing the leftover 1- or 2-frame runt packet on each
        // 4-frame round inflates packet/RF rate by +40% (175 pkt/s vs 125 pkt/s
        // on Marshall Emberton II MTU 660). Holding partial SBC-XQ packets when
        // another frame fits `max_raw` packs uniform MTU-aligned packets with
        // zero runt packets and <= 5.3 ms carry-over latency.
        if (self.kind == CodecKind::SbcXq || (self.congestion_coalesce && self.kind == CodecKind::Sbc))
            && self.frames > 0
            && self.frames < 15
            && self.last_frame_len > 0
            && self.raw_len() + self.last_frame_len <= self.max_raw
        {
            return 0;
        }
        self.flush(send)
    }

    /// Sends what is collected; returns the packets sent (0 or 1)
    pub fn flush(&mut self, send: &mut dyn FnMut(&MediaPacket)) -> u32 {
        if self.frames == 0 {
            return 0;
        }
        match self.kind {
            CodecKind::Sbc | CodecKind::SbcXq | CodecKind::Ldac | CodecKind::Opus | CodecKind::Opus05 => {
                self.packet.data[0] = (self.frames & 0x0F) as u8
            }
            CodecKind::LhdcV5 => {
                // Android A2DP_VendorBuildCodecHeaderLhdcV5: frames << 2,
                // latency bits 1..0 = 0; then the packet sequence number
                self.packet.data[0] = ((self.frames & 0x3F) << 2) as u8;
                self.packet.data[1] = self.lhdc_seq;
                self.lhdc_seq = self.lhdc_seq.wrapping_add(1);
            }
            _ => {}
        }
        self.packet.timestamp = if self.kind == CodecKind::Ssc {
            // A Galaxy phone numbers the packets of a stream from 1; the
            // frames carry their own sequence number
            self.ssc_packets = self.ssc_packets.wrapping_add(1);
            self.ssc_packets
        } else {
            self.first_ts
        };
        // RFC 3016 §4.1: for MP4A-LATM (A2DP AAC), the RTP Marker bit (M)
        // indicates AudioMuxElement boundaries and MUST be 1 when the packet
        // carries a complete AudioMuxElement (matching iOS, Android AOSP, and
        // PipeWire so strict sinks decode immediately without reassembly wait).
        self.packet.marker = self.packet.rtp && (self.kind == CodecKind::Aac || codec::dev::overrides().rtp_marker);
        tracing::trace!(
            "packetizer: packet timestamp {}, {} frames, {} bytes, header {:02x?}",
            self.packet.timestamp,
            self.frames,
            self.packet.len,
            &self.packet.data[..self.header]
        );
        send(&self.packet);
        self.packet.len = self.header as u16;
        self.frames = 0;
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sbc_frames_fill_the_mtu() {
        // 119-byte SBC frames (48k joint stereo bitpool 53), mtu 679: 5 fit
        let mut p = Packetizer::new(CodecKind::Sbc, 679, 48000);
        let mut out = Vec::new();
        let frame = [0x9Cu8; 119];
        let mut ts = 0;
        for _ in 0..12 {
            p.push(&frame, 1, ts, &mut |pk| out.push((pk.payload().to_vec(), pk.timestamp)));
            ts += 128;
        }
        p.flush(&mut |pk| out.push((pk.payload().to_vec(), pk.timestamp)));
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].0[0], 5);
        assert_eq!(out[0].0.len(), 1 + 5 * 119);
        assert_eq!(out[1].1, 5 * 128);
        assert_eq!(out[2].0[0], 2);
    }

    #[test]
    fn edr_baseband_slot_alignment_eliminates_split_slot_overflow() {
        // Peer advertises 1023 B MTU (which would overflow 3-DH5 by 18 bytes after L2CAP+RTP).
        // `edr_aligned_mtu` caps strictly at 1005 B (`1005 + 16 = 1021 B == 3-DH5`).
        assert_eq!(edr_aligned_mtu(1023, EdrSlotMode::ThreeDh5), EDR_3DH5_MAX_MEDIA);
        assert_eq!(usize::from(EDR_3DH5_MAX_MEDIA) + RTP_HEADER_SIZE + L2CAP_HEADER_SIZE, EDR_3DH5_MAX_ACL);

        // Peer on 2-DH5 caps strictly at 663 B (`663 + 16 = 679 B == 2-DH5`).
        assert_eq!(edr_aligned_mtu(679, EdrSlotMode::TwoDh5), EDR_2DH5_MAX_MEDIA);
        assert_eq!(usize::from(EDR_2DH5_MAX_MEDIA) + RTP_HEADER_SIZE + L2CAP_HEADER_SIZE, EDR_2DH5_MAX_ACL);

        // SBC-XQ aligned to 3-DH5 packs 5 x 184 B = 920 B + 1 B hdr = 921 B media -> 937 B ACL <= 1021 B
        let mut p3 = Packetizer::new_edr_aligned(CodecKind::SbcXq, 1023, 48_000, EdrSlotMode::ThreeDh5);
        let mut pkts = Vec::new();
        for i in 0..6u32 {
            p3.push(&[0x9Cu8; 184], 1, i * 128, &mut |pk| pkts.push(pk.payload().len()));
        }
        assert_eq!(pkts.len(), 1);
        assert!(pkts[0] + RTP_HEADER_SIZE + L2CAP_HEADER_SIZE <= EDR_3DH5_MAX_ACL);

        // SBC dynamic congestion coalescing holds partial packets across rounds until full
        let mut pc = Packetizer::new_edr_aligned(CodecKind::Sbc, 679, 48_000, EdrSlotMode::TwoDh5);
        pc.set_congestion_coalesce(true);
        let mut emitted = Vec::new();
        pc.push(&[0x9Cu8; 119], 1, 0, &mut |pk| emitted.push(pk.payload()[0]));
        assert_eq!(pc.end_round(&mut |pk| emitted.push(pk.payload()[0])), 0, "must coalesce under RF congestion");
        assert!(emitted.is_empty());
        pc.set_congestion_coalesce(false);
        assert_eq!(pc.end_round(&mut |pk| emitted.push(pk.payload()[0])), 1);
        assert_eq!(emitted, vec![1]);
    }

    #[test]
    fn sbc_xq_frames_fill_the_mtu() {
        // 200-byte SBC XQ frames (44.1k dual channel bitpool 47): 5 in 1023,
        // with SBC's media payload header and RTP
        let mut p = Packetizer::new(CodecKind::SbcXq, 1023, 44100);
        let mut out = Vec::new();
        for i in 0..6 {
            p.push(&[0x9Cu8; 200], 1, i * 128, &mut |pk| out.push((pk.payload().to_vec(), pk.rtp)));
        }
        assert_eq!(out.len(), 1);
        assert_eq!((out[0].0[0], out[0].0.len(), out[0].1), (5, 1 + 5 * 200, true));
    }

    #[test]
    fn sbc_xq_48khz_emberton_mtu_660_packs_uniform_three_frame_packets_without_runts() {
        // Marshall Emberton II: 48 kHz DualChannel bitpool 43 -> 184 B/frame,
        // negotiated media MTU 660 (max_raw = 659 -> exactly 3 frames = 553 B media = 569 B ACL).
        // Over 4 x 10 ms WASAPI rounds (4, 4, 4, 3 = 15 frames = 40 ms): must emit
        // exactly 5 uniform 3-frame packets (125.0 pkt/s) with ZERO 1-frame 185 B runts.
        let mut p = Packetizer::new(CodecKind::SbcXq, 660, 48000);
        let mut out: Vec<(u8, usize, u32, bool)> = Vec::new();
        let frame = [0x9Cu8; 184];
        let mut ts = 0u32;
        for round in 0..8u32 {
            let frames = if round % 4 == 3 { 3 } else { 4 };
            for _ in 0..frames {
                p.push(&frame, 1, ts, &mut |pk| {
                    out.push((pk.payload()[0], pk.payload().len(), pk.timestamp, pk.rtp));
                });
                ts += 128;
            }
            p.end_round(&mut |pk| {
                out.push((pk.payload()[0], pk.payload().len(), pk.timestamp, pk.rtp));
            });
        }
        // 80 ms = 30 frames -> 10 uniform 3-frame 553-byte packets (exact 125.0 pkt/s)
        assert_eq!(out.len(), 10);
        for (i, &(n_frames, len, pkt_ts, rtp)) in out.iter().enumerate() {
            assert_eq!(n_frames, 3, "packet {i} must carry exactly 3 SBC-XQ frames (no runt)");
            assert_eq!(len, 1 + 3 * 184, "packet {i} must be 553 B media (569 B ACL <= 2-DH5)");
            assert_eq!(pkt_ts, (i as u32) * 3 * 128, "packet {i} RTP timestamp must stay monotonic");
            assert!(rtp);
        }
    }

    #[test]
    fn sbc_frames_of_changing_length_share_a_packet() {
        // SBC ABR changes the bitpool between frames: 119-byte frames
        // (bitpool 53), then 115 (51) and 51 (19) bytes, mtu 679 (678 bytes
        // of frames)
        let mut p = Packetizer::new(CodecKind::Sbc, 679, 48000);
        let mut out = Vec::new();
        let mut ts = 0;
        let mut push = |p: &mut Packetizer, len: usize, bitpool: u8, out: &mut Vec<(Vec<u8>, u32)>| {
            let mut frame = vec![0u8; len];
            frame[0] = 0x9C;
            frame[2] = bitpool;
            p.push(&frame, 1, ts, &mut |pk| out.push((pk.payload().to_vec(), pk.timestamp)));
            ts += 128;
        };
        for _ in 0..3 {
            push(&mut p, 119, 53, &mut out);
        }
        for _ in 0..2 {
            push(&mut p, 115, 51, &mut out);
        }
        // 3 * 119 + 2 * 115 = 587: one more 115 does not fit, a 51 does
        push(&mut p, 51, 19, &mut out);
        assert!(out.is_empty());
        push(&mut p, 115, 51, &mut out);
        p.flush(&mut |pk| out.push((pk.payload().to_vec(), pk.timestamp)));
        assert_eq!(out.len(), 2);
        let (first, ts0) = &out[0];
        assert_eq!((first[0], first.len(), *ts0), (6, 1 + 3 * 119 + 2 * 115 + 51, 0));
        // Each frame keeps its own header and bitpool
        let starts = [0, 119, 238, 357, 472, 587].map(|o| 1 + o);
        let bitpools: Vec<u8> = starts.iter().map(|&o| first[o + 2]).collect();
        assert!(starts.iter().all(|&o| first[o] == 0x9C));
        assert_eq!(bitpools, [53, 53, 53, 51, 51, 19]);
        assert_eq!((out[1].0[0], out[1].0.len(), out[1].1), (1, 1 + 115, 6 * 128));
    }

    #[test]
    fn faststream_packets_are_three_frames() {
        assert_eq!(max_raw(CodecKind::FastStream, 1023, 48000), 216);
        let mut p = Packetizer::new(CodecKind::FastStream, 1023, 48000);
        let mut out = Vec::new();
        // Rounds of 3.75 frames (10 ms at 48 kHz): never a partial packet
        for round in 0..8u32 {
            let frames = if round % 4 == 3 { 3 } else { 4 };
            for _ in 0..frames {
                p.push(&[0x9Cu8; 72], 1, 0, &mut |pk| out.push((pk.payload().len(), pk.rtp)));
            }
            p.end_round(&mut |pk| out.push((pk.payload().len(), pk.rtp)));
        }
        // 30 frames: 10 packets of 216 bytes, no RTP, no header
        assert_eq!(out, vec![(216, false); 10]);
        // Other codecs flush at the end of every round
        let mut p = Packetizer::new(CodecKind::Sbc, 1023, 48000);
        p.push(&[0x9Cu8; 119], 1, 0, &mut |_| {});
        assert_eq!(p.end_round(&mut |_| {}), 1);
    }

    #[test]
    fn frame_count_fits_four_bits() {
        // Small mono SBC frames: 46 bytes, 22 would fit 1023 bytes
        let mut p = Packetizer::new(CodecKind::Sbc, 1023, 48000);
        let mut out = Vec::new();
        for i in 0..20 {
            p.push(&[0u8; 46], 1, i * 128, &mut |pk| out.push(pk.payload()[0]));
        }
        p.flush(&mut |pk| out.push(pk.payload()[0]));
        assert_eq!(out, vec![15, 5]);
    }

    #[test]
    fn lhdc_header_and_sequence() {
        let mut p = Packetizer::new(CodecKind::LhdcV5, 1023, 48000);
        let mut out = Vec::new();
        p.push(&[1, 2, 3], 3, 0, &mut |pk| out.push(pk.payload().to_vec()));
        p.flush(&mut |pk| out.push(pk.payload().to_vec()));
        p.push(&[4], 1, 720, &mut |pk| out.push(pk.payload().to_vec()));
        p.flush(&mut |pk| out.push(pk.payload().to_vec()));
        assert_eq!(out[0], vec![3 << 2, 0, 1, 2, 3]);
        assert_eq!(out[1], vec![1 << 2, 1, 4]);
    }

    #[test]
    fn ssc_payloads_go_out_as_encoded() {
        // No media payload header; small frames are not merged
        let mut p = Packetizer::new(CodecKind::Ssc, 660, 44100);
        let mut out = Vec::new();
        p.push(&[0xFF, 0xF0, 1], 1, 0, &mut |pk| out.push((pk.payload().to_vec(), pk.timestamp, pk.rtp)));
        p.push(&[0xFF, 0xE6, 2, 0xFF, 0xE6, 3], 2, 864, &mut |pk| {
            out.push((pk.payload().to_vec(), pk.timestamp, pk.rtp))
        });
        assert_eq!(p.flush(&mut |_| unreachable!()), 0);
        // The timestamp counts packets from 1, whatever their frames
        assert_eq!(out, vec![(vec![0xFF, 0xF0, 1], 1, true), (vec![0xFF, 0xE6, 2, 0xFF, 0xE6, 3], 2, true)]);
        // ... and starts over with the stream
        p.reset();
        out.clear();
        p.push(&[0xFF, 0xF0, 4], 1, 2592, &mut |pk| out.push((pk.payload().to_vec(), pk.timestamp, pk.rtp)));
        assert_eq!(out, vec![(vec![0xFF, 0xF0, 4], 1, true)]);
        assert_eq!(max_raw(CodecKind::Ssc, 660, 44100), 660);
    }

    #[test]
    fn opus_one_frame_per_packet() {
        // Small (low bit rate) Opus frames are not merged; Opus 05 the same
        for kind in [CodecKind::Opus, CodecKind::Opus05] {
            let mut p = Packetizer::new(kind, 1011, 48000);
            let mut out = Vec::new();
            p.push(&[0xFC, 1, 2], 1, 0, &mut |pk| out.push((pk.payload().to_vec(), pk.timestamp)));
            p.push(&[0xFC, 3], 1, 960, &mut |pk| out.push((pk.payload().to_vec(), pk.timestamp)));
            p.flush(&mut |pk| out.push((pk.payload().to_vec(), pk.timestamp)));
            assert_eq!(out, vec![(vec![1, 0xFC, 1, 2], 0), (vec![1, 0xFC, 3], 960)], "{kind}");
            assert_eq!(max_raw(kind, 1011, 48000), 1010);
        }
    }

    #[test]
    fn aptx_adaptive_packets_go_out_as_encoded() {
        // The encoder's RTP header and codec packet, no media payload header,
        // no BTstack RTP header, one packet per output
        let mut p = Packetizer::new(CodecKind::AptxAdaptive, 1011, 48000);
        let mut out = Vec::new();
        let rtp = [0x80, 0x60, 0, 7, 0, 0, 0x02, 0xA0, 0, 0, 0, 0xA3];
        let packet: Vec<u8> = rtp.iter().copied().chain([0x81, 0x00, 0xD0, 0xA1]).collect();
        p.push(&packet, 1, 0, &mut |pk| out.push((pk.payload().to_vec(), pk.rtp)));
        p.push(&packet, 1, 672, &mut |pk| out.push((pk.payload().to_vec(), pk.rtp)));
        assert_eq!(p.end_round(&mut |pk| out.push((pk.payload().to_vec(), pk.rtp))), 0);
        assert_eq!(out, vec![(packet.clone(), false), (packet, false)]);
        assert_eq!(max_raw(CodecKind::AptxAdaptive, 1011, 48000), 1023);
    }

    #[test]
    fn aac_one_frame_per_packet() {
        // Small AAC frames (silence) are not merged into one packet, and each
        // complete AudioMuxElement sets RTP Marker = 1 per RFC 3016 §4.1.
        let mut p = Packetizer::new(CodecKind::Aac, 660, 48000);
        let mut out = Vec::new();
        p.push(&[0x47, 1, 2], 1, 0, &mut |pk| out.push((pk.payload().to_vec(), pk.timestamp, pk.marker)));
        p.push(&[0x47, 3], 1, 1024, &mut |pk| out.push((pk.payload().to_vec(), pk.timestamp, pk.marker)));
        p.flush(&mut |pk| out.push((pk.payload().to_vec(), pk.timestamp, pk.marker)));
        assert_eq!(out, vec![(vec![0x47, 1, 2], 0, true), (vec![0x47, 3], 1024, true)]);
    }

    #[test]
    fn aptx_ll_packets_are_short_and_whole_frames() {
        assert_eq!(max_raw(CodecKind::AptxLl, 1023, 48000), 360);
        assert_eq!(max_raw(CodecKind::Aptx, 1023, 48000), 1032);
        assert_eq!(max_raw(CodecKind::Aptx, 1679, 48000), 1688);
        assert!(!CodecKind::Aptx.uses_rtp());
    }

    #[test]
    fn sbc_xq_48khz_bp38_emberton_mtu_660_packs_uniform_four_frame_packets() {
        // Marshall Emberton II negotiated media payload MTU = 660 (1-byte SBC header + 659 B).
        // Dual-Channel SBC-XQ at 48 kHz, bitpool 38 -> frame_len = 12 + 4 * 38 = 164 bytes.
        // 4 frames * 164 B + 1 B SBC header = 657 B (<= 659 B MTU, and 657 + 16 = 673 B <= 679 B 2-DH5),
        // delivering 492 kbps at a uniform 93.75 pkt/s with zero 1-frame runt flushes.
        let mut p = Packetizer::new(CodecKind::SbcXq, 660, 48000);
        let mut out = Vec::new();
        let frame = [0x9Cu8; 164];
        let mut ts = 0u32;
        // 40 consecutive 10 ms WASAPI rounds (400 ms = 150 frames -> 37 full 4-frame packets)
        for round in 0..40u32 {
            let frames = if round % 4 == 3 { 3 } else { 4 };
            for _ in 0..frames {
                p.push(&frame, 1, ts, &mut |pk| out.push((pk.payload()[0], pk.payload().len())));
                ts += 128;
            }
            p.end_round(&mut |pk| out.push((pk.payload()[0], pk.payload().len())));
        }
        assert_eq!(out.len(), 37);
        assert!(
            out.iter().all(|&(n, len)| n == 4 && len == 657),
            "every MTU-660 bp38 SBC-XQ packet must be exactly 4 frames (657 B), got: {:?}",
            &out[..out.len().min(6)]
        );
    }
}
