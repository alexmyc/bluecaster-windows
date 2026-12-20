//! Pure-Rust (`#![forbid(unsafe_code)]`) fuzzing entry points for untrusted
//! over-the-air Bluetooth protocol and descriptor parsers:
//! - [`fuzz_avdtp_negotiation`]: AVDTP remote SEP capability TLV parsing & codec negotiation (`codec::caps`).
//! - [`fuzz_hid_descriptor`]: BLE HOGP HID report descriptor parsing & input decoding (`hid-input`).

#![forbid(unsafe_code)]

use codec::CodecKind;
use codec::caps::{AacCapabilities, RemoteCaps, SbcCapabilities, choose};
use hid_input::{Decoder, ReportDescriptor};

/// Feeds an arbitrary untrusted byte sequence through AVDTP remote capability
/// registration (`SBC`, `AAC`, and variable-length vendor TLV blocks),
/// codec negotiation (`choose`), and `SET_CONFIGURATION` serialization.
///
/// Security invariant: MUST never panic, index out of bounds, or overflow on
/// any remote peer input.
pub fn fuzz_avdtp_negotiation(data: &[u8]) {
    let mut caps = RemoteCaps::default();
    let mut pos = 0usize;
    let mut seid: u8 = 1;

    // Interpret arbitrary chunks as a sequence of remote SEP capability TLVs.
    while pos < data.len() && seid <= 62 {
        let tag = data[pos];
        pos += 1;
        match tag % 3 {
            0 => {
                // SBC capability record (7 bytes)
                if pos + 7 > data.len() {
                    break;
                }
                let sbc = SbcCapabilities {
                    sampling_frequency: data[pos],
                    channel_mode: data[pos + 1],
                    block_length: data[pos + 2],
                    subbands: data[pos + 3],
                    allocation_method: data[pos + 4],
                    min_bitpool: data[pos + 5],
                    max_bitpool: data[pos + 6],
                };
                pos += 7;
                let _ = sbc.allows_xq();
                let _ = sbc.sample_rates();
                let _ = sbc.channel_modes();
                let _ = sbc.block_lengths();
                let _ = sbc.subband_counts();
                let _ = sbc.allocations();
                caps.add_sbc_caps(seid, sbc);
            }
            1 => {
                // AAC capability record (7 bytes)
                if pos + 7 > data.len() {
                    break;
                }
                let sr = u16::from_le_bytes([data[pos + 1], data[pos + 2]]);
                let br = u32::from_le_bytes([data[pos + 4], data[pos + 5], data[pos + 6], 0]);
                let aac = AacCapabilities {
                    object_types: data[pos],
                    sampling_frequency: sr,
                    channels: data[pos + 3],
                    bit_rate: br,
                    vbr: (tag & 0x80) != 0,
                };
                pos += 7;
                let _ = aac.usable();
                let _ = aac.object_type_names();
                let _ = aac.sample_rates();
                let _ = aac.channel_counts();
                caps.add_aac_caps(seid, aac);
            }
            _ => {
                // Vendor-specific AVDTP media codec info TLV (arbitrary length 0..=63)
                if pos >= data.len() {
                    break;
                }
                let len = usize::from(data[pos] & 0x3F).min(data.len() - pos - 1);
                pos += 1;
                let vendor_info = &data[pos..pos + len];
                pos += len;
                let _ = caps.add_vendor(seid, vendor_info);
            }
        }
        seid = seid.saturating_add(1);
    }

    // Also pass the entire raw slice directly as a single vendor TLV block
    let _ = caps.add_vendor(62, data);

    // Exercise codec selection, fallback, and SET_CONFIGURATION across all active codecs
    let filtered = caps.clone().without_developer_codecs();
    let _ = filtered.best();
    let _ = filtered.sbc_bitpool_range(53);
    let _ = filtered.aac_max_bitrate();
    let _ = filtered.aac_vbr();

    for requested in [None, Some(CodecKind::Ldac), Some(CodecKind::Aac), Some(CodecKind::SbcXq), Some(CodecKind::Sbc)] {
        if let Ok(choice) = choose(&filtered, requested, true) {
            for rate in [44_100u32, 48_000, 96_000] {
                for bits in [16u8, 24] {
                    let _ = filtered.configuration_vbr(choice.kind, rate, 2, bits, true);
                }
            }
        }
    }
}

/// Feeds an arbitrary untrusted byte sequence through the BLE HOGP HID report
/// descriptor parser (`ReportDescriptor::parse`) and, when valid, exercises
/// input report decoding, feature report handling, and stuck-key release.
///
/// Security invariant: MUST never panic, allocate unboundedly, or leave any
/// key/button held after `Decoder::release_all()`.
pub fn fuzz_hid_descriptor(data: &[u8]) {
    let Ok(desc) = ReportDescriptor::parse(data) else {
        return;
    };

    let mut decoder = Decoder::new(&desc);
    let _ = decoder.kind();
    let _ = decoder.uses_report_ids();
    let _ = decoder.leds();

    // Probe report lengths across representative report IDs
    for id in [0u8, 1, 2, 3, 255] {
        let _ = desc.report_len(id);
    }

    // Feed slices of the fuzzer input as untrusted HID input & feature reports
    if !data.is_empty() {
        let _ = decoder.decode(data);
        let mid = data.len() / 2;
        let _ = decoder.decode(&data[mid..]);
        let _ = decoder.decode_with_id(data[0], &data[1..]);
        for rid in decoder.resolution_feature_report_ids() {
            let _ = decoder.apply_feature_report(rid, data);
        }
    }

    let _ = decoder.release_all();
    assert!(!decoder.any_held(), "Decoder::release_all() must release all held inputs");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avdtp_negotiation_handles_empty_truncated_and_realistic_payloads() {
        // Empty, single-byte, and malformed truncated payloads
        fuzz_avdtp_negotiation(&[]);
        fuzz_avdtp_negotiation(&[0xFF]);
        fuzz_avdtp_negotiation(&[0x02, 0x05, 0x2D, 0x01]);

        // Realistic LDAC vendor TLV (Sony 0x0000012D, Codec 0x00AA, 48/96kHz, Stereo)
        let ldac_tlv: &[u8] = &[0x02, 0x08, 0x2D, 0x01, 0x00, 0x00, 0xAA, 0x00, 0x3C, 0x07];
        fuzz_avdtp_negotiation(ldac_tlv);

        // Adversarial high-entropy / boundary byte patterns
        let mut pat = Vec::with_capacity(512);
        for i in 0..512u16 {
            pat.push((i.wrapping_mul(37) ^ (i >> 2)) as u8);
        }
        fuzz_avdtp_negotiation(&pat);
    }

    #[test]
    fn hid_descriptor_handles_empty_truncated_nested_and_standard_mouse() {
        // Empty and truncated items
        fuzz_hid_descriptor(&[]);
        fuzz_hid_descriptor(&[0xFE, 0xFF, 0x00]); // oversized long item
        fuzz_hid_descriptor(&[0xA4; 64]); // Push depth bomb (must cap cleanly)
        fuzz_hid_descriptor(&[0xA1, 0x01, 0xA1, 0x01, 0xA1, 0x01]); // deep collections

        // Standard 3-button + X/Y/Wheel HID mouse descriptor
        let mouse_desc: &[u8] = &[
            0x05, 0x01, 0x09, 0x02, 0xA1, 0x01, 0x09, 0x01, 0xA1, 0x00, 0x05, 0x09, 0x19, 0x01, 0x29, 0x03, 0x15, 0x00,
            0x25, 0x01, 0x95, 0x03, 0x75, 0x01, 0x81, 0x02, 0x95, 0x01, 0x75, 0x05, 0x81, 0x03, 0x05, 0x01, 0x09, 0x30,
            0x09, 0x31, 0x09, 0x38, 0x15, 0x81, 0x25, 0x7F, 0x75, 0x08, 0x95, 0x03, 0x81, 0x06, 0xC0, 0xC0,
        ];
        fuzz_hid_descriptor(mouse_desc);
    }
}
