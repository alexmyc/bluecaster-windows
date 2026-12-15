//! LC3 / QoS presets (v1 le_audio_presets.{h,cpp}).
//!
//! The table holds the BAP 1.0 configurations BlueCaster can use: codec
//! configuration settings (BAP Table 3.12, e.g. "48_2" = 48 kHz, 10 ms, 100
//! octets) combined with a unicast QoS setting (BAP Table 5.2: "_1" low
//! latency, "_2" high reliability), plus GMAP's low-latency settings for a
//! Unicast Game Terminal ("32_1_gr" ... "48_4_gr", GMAP 1.0 Table 3.16:
//! RTN 1, max transport latency 15 ms (7.5 ms frames) / 20 ms (10 ms),
//! presentation delay 10 ms). Every built-in preset is unframed with a
//! presentation delay of 40 ms unless it is a "_gr" one. GMAP's "_gs"
//! settings ("32_1_gs" ... "48_2_gs") are for the microphone direction of a
//! gaming headset (presentation delay 60 ms).
//!
//! v1's table (name, Hz, frame us, octets, RTN, max latency ms, target
//! latency):
//! low latency 16_1_1 .. 48_6_1 (RTN 2 below 48 kHz, 5 at 48 kHz),
//! high reliability 16_2_2, 24_2_2, 32_2_2, 48_2_2 (RTN 13, 95 ms),
//! 48_4_2, 48_6_2 (RTN 13, 100 ms), and the six "_gr" presets.

use crate::defs::{TARGET_LATENCY_HIGH_RELIABILITY, TARGET_LATENCY_LOW};

/// One preset (v1 struct StreamPreset)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamPreset {
    /// e.g. "48_2_2"
    pub name: String,
    pub sampling_hz: u32,
    /// 10000 or 7500
    pub frame_us: u16,
    /// Per codec frame and channel
    pub octets: u16,
    /// TARGET_LATENCY_* (Config Codec)
    pub target_latency: u8,
    /// 0 unframed
    pub framing: u8,
    /// Retransmission number
    pub rtn: u8,
    pub max_transport_latency_ms: u16,
    pub presentation_delay_us: u32,
    /// A vendor codec in place of LC3; None: LC3
    pub vendor: Option<VendorCodec>,
}

/// A vendor codec of a preset: its Codec_ID and the vendor LTV types its
/// Codec Specific Configuration uses for the sampling frequency and the
/// channel allocation (octets per frame keep the standard type)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VendorCodec {
    /// Coding format 0xFF, company (LE), vendor codec (LE)
    pub codec_id: [u8; 5],
    pub sampling_ltv: u8,
    pub allocation_ltv: u8,
    /// The short name for the log, e.g. "Game Mode"
    pub name: &'static str,
    /// One codec frame carries both channels: a stereo device gets one
    /// ASE with both locations and one frame per SDU (the game codec as
    /// the reference dongle streams it since its firmware update)
    pub joint_stereo: bool,
}

/// Game Mode (vendor codec, experimental): the game codec of
/// LE Audio gaming dongles, as the reference dongle configures it
/// (captured with tools/emu/lea_probe.py): company 0x000A codec 0x0002,
/// vendor LTVs 0x81 (sampling frequency, BAP codes) and 0x83 (channel
/// allocation)
pub const GAME_CODEC: VendorCodec = VendorCodec {
    codec_id: [0xFF, 0x0A, 0x00, 0x02, 0x00],
    sampling_ltv: 0x81,
    allocation_ltv: 0x83,
    name: "Game Mode",
    joint_stereo: true,
};

/// Game Mode's one-channel frames, for earbuds that list the codec with
/// one channel per ASE (true wireless, e.g. Aurvana Ace 3)
pub const GAME_CODEC_TWS: VendorCodec = VendorCodec { joint_stereo: false, ..GAME_CODEC };

/// Game Mode's preset name, either form (the UI and a device's profile
/// name this one)
pub const GAME: &str = "game_48";
/// Game Mode's one-channel form: planned in place of [`GAME`] for earbuds
/// that take one channel per ASE, never listed on its own
pub const GAME_TWS: &str = "game_48_tws";

impl VendorCodec {
    /// Game Mode, either form
    pub fn is_game(&self) -> bool {
        self.codec_id == GAME_CODEC.codec_id
    }
}

/// The game codec preset of the reference dongle (firmware updated 2026-12-07; for
/// earbuds of one channel per ASE it sends [`game_tws_preset`]): 48 kHz, 5 ms SDUs of 205 octets
/// carrying both channels (five 41-byte blocks), low latency, RTN 2, 5 ms,
/// presentation delay 10 ms. Not in [`PresetTable::new`]'s list and never
/// planned on its own: asked for by name (a device's own preset, or
/// `--le-preset`), encoded by the le-game-codec crate's encoder (a build with the
/// le-game-codec feature) or sent
/// from a developer replay of captured frames.
pub fn game_preset() -> StreamPreset {
    StreamPreset {
        presentation_delay_us: 10000,
        vendor: Some(GAME_CODEC),
        ..make(GAME, 48000, 5000, 205, 2, 5, TARGET_LATENCY_LOW)
    }
}

/// Game Mode for earbuds of one channel per ASE, as the reference dongle streams it
/// to them: one 108-octet frame per earbud and 6.25 ms (138 kbit/s each),
/// RTN 2, 7 ms, presentation delay 13 ms (the dongle's setting for true
/// wireless earbuds; with its usual 10 ms they distort)
pub fn game_tws_preset() -> StreamPreset {
    StreamPreset {
        presentation_delay_us: 13000,
        vendor: Some(GAME_CODEC_TWS),
        ..make(GAME_TWS, 48000, 6250, 108, 2, 7, TARGET_LATENCY_LOW)
    }
}

/// Both forms of Game Mode, for a preset table that may plan it
pub fn game_presets() -> [StreamPreset; 2] {
    [game_preset(), game_tws_preset()]
}

impl StreamPreset {
    /// One frame per SDU: the SDU interval is the frame duration
    pub fn sdu_interval_us(&self) -> u32 {
        self.frame_us as u32
    }

    /// The codec for the log, e.g. "LC3" or "Game Mode"
    pub fn codec_name(&self) -> &'static str {
        self.vendor.map_or("LC3", |v| v.name)
    }

    /// Codec_ID of Config Codec
    pub fn codec_id(&self) -> [u8; 5] {
        self.vendor.map_or([crate::defs::CODING_FORMAT_LC3, 0, 0, 0, 0], |v| v.codec_id)
    }

    /// The frame duration for the log, e.g. "7.5" or "10" (ms)
    pub fn frame_ms(&self) -> String {
        let us = u32::from(self.frame_us);
        if us.is_multiple_of(1000) { (us / 1000).to_string() } else { format!("{}", f64::from(us) / 1000.0) }
    }

    /// Bit rate of one channel
    pub fn kbps_per_channel(&self) -> u32 {
        self.octets as u32 * 8 * 1000 / self.frame_us as u32
    }
}

/// The presets the stream may use, by name: the built-in ones, plus what
/// modules add (v1 stream_presets() / add_stream_preset() /
/// find_stream_preset(), a process-wide table there; one per LE core
/// session here)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresetTable {
    presets: Vec<StreamPreset>,
}

impl PresetTable {
    /// The built-in presets (BAP Table 5.2, GMAP Table 3.16)
    pub fn new() -> PresetTable {
        const LL: u8 = TARGET_LATENCY_LOW;
        const HR: u8 = TARGET_LATENCY_HIGH_RELIABILITY;
        let presets = vec![
            // BAP 1.0 Table 5.2, low latency
            make("16_1_1", 16000, 7500, 30, 2, 8, LL),
            make("16_2_1", 16000, 10000, 40, 2, 10, LL),
            make("24_1_1", 24000, 7500, 45, 2, 8, LL),
            make("24_2_1", 24000, 10000, 60, 2, 10, LL),
            make("32_1_1", 32000, 7500, 60, 2, 8, LL),
            make("32_2_1", 32000, 10000, 80, 2, 10, LL),
            make("48_1_1", 48000, 7500, 75, 5, 15, LL),
            make("48_2_1", 48000, 10000, 100, 5, 20, LL),
            make("48_3_1", 48000, 7500, 90, 5, 15, LL),
            make("48_4_1", 48000, 10000, 120, 5, 20, LL),
            make("48_5_1", 48000, 7500, 117, 5, 15, LL),
            make("48_6_1", 48000, 10000, 155, 5, 20, LL),
            // high reliability (media)
            make("16_2_2", 16000, 10000, 40, 13, 95, HR),
            make("24_2_2", 24000, 10000, 60, 13, 95, HR),
            make("32_2_2", 32000, 10000, 80, 13, 95, HR),
            make("48_2_2", 48000, 10000, 100, 13, 95, HR),
            make("48_4_2", 48000, 10000, 120, 13, 100, HR),
            make("48_6_2", 48000, 10000, 155, 13, 100, HR),
            // GMAP 1.0 Table 3.16, UGG -> UGT (game audio to a gaming
            // headset): RTN 1, max transport latency 15 ms (7.5 ms frames) /
            // 20 ms (10 ms), presentation delay 10 ms. Used by TMAP / GMAP.
            make_gr("32_1_gr", 32000, 7500, 60, 15),
            make_gr("32_2_gr", 32000, 10000, 80, 20),
            make_gr("48_1_gr", 48000, 7500, 75, 15),
            make_gr("48_2_gr", 48000, 10000, 100, 20),
            make_gr("48_3_gr", 48000, 7500, 90, 15),
            make_gr("48_4_gr", 48000, 10000, 120, 20),
            // GMAP 1.0, UGT -> UGG (the gaming headset's microphone): RTN 1,
            // max transport latency 15 ms (7.5 ms frames) / 20 ms (10 ms),
            // presentation delay 60 ms. Written from memory of the GMAP
            // table and Zephyr's gmap_lc3_preset.h (the spec could not be
            // fetched): the 60 ms presentation delay is the least sure value.
            make_gs("32_1_gs", 32000, 7500, 60, 15),
            make_gs("32_2_gs", 32000, 10000, 80, 20),
            make_gs("48_1_gs", 48000, 7500, 75, 15),
            make_gs("48_2_gs", 48000, 10000, 100, 20),
        ];
        PresetTable { presets }
    }

    pub fn presets(&self) -> &[StreamPreset] {
        &self.presets
    }

    /// Adds a preset, or replaces the one with the same name
    pub fn add(&mut self, preset: StreamPreset) {
        match self.presets.iter_mut().find(|p| p.name == preset.name) {
            Some(p) => *p = preset,
            None => self.presets.push(preset),
        }
    }

    pub fn find(&self, name: &str) -> Option<&StreamPreset> {
        self.presets.iter().find(|p| p.name == name)
    }
}

impl Default for PresetTable {
    fn default() -> Self {
        PresetTable::new()
    }
}

/// What a stream tries when nothing else is asked for, best first (v1
/// StreamRequest::preset_order)
pub const DEFAULT_PRESET_ORDER: [&str; 6] = ["48_6_2", "48_4_2", "48_2_2", "32_2_2", "24_2_2", "16_2_2"];

/// `order` with the BAP low-latency twin ("_1": 20 ms at most on the
/// radio) of each high-reliability preset ("_2") ahead of the whole list,
/// in the same order; the rest stays behind them as the fallback (issue
/// #86: a MediaTek controller took 48_6_2's 100 ms as a 30 ms ISO interval
/// with three SDUs per burst, which stalled most streams and added ~100 ms)
pub fn low_latency_first(order: &[String]) -> Vec<String> {
    let table = PresetTable::new();
    let mut out: Vec<String> = order
        .iter()
        .filter_map(|n| n.strip_suffix("_2").map(|base| format!("{base}_1")))
        .filter(|n| table.find(n).is_some())
        .collect();
    for n in order {
        if !out.contains(n) {
            out.push(n.clone());
        }
    }
    out
}

/// The microphone of a conversational stream, best first: low latency, at
/// most 32 kHz (plan_stream tries those with the sink preset's frame
/// duration first)
pub const DEFAULT_SOURCE_PRESET_ORDER: [&str; 6] = ["32_2_1", "32_1_1", "24_2_1", "24_1_1", "16_2_1", "16_1_1"];

/// A BAP preset: unframed, presentation delay 40 ms
fn make(name: &str, hz: u32, frame_us: u16, octets: u16, rtn: u8, latency_ms: u16, target_latency: u8) -> StreamPreset {
    StreamPreset {
        name: name.to_string(),
        sampling_hz: hz,
        frame_us,
        octets,
        target_latency,
        framing: 0,
        rtn,
        max_transport_latency_ms: latency_ms,
        presentation_delay_us: 40000,
        vendor: None,
    }
}

/// A GMAP low-latency setting: unframed, RTN 1, presentation delay 10 ms
fn make_gr(name: &str, hz: u32, frame_us: u16, octets: u16, latency_ms: u16) -> StreamPreset {
    StreamPreset { presentation_delay_us: 10000, ..make(name, hz, frame_us, octets, 1, latency_ms, TARGET_LATENCY_LOW) }
}

/// A GMAP game-source setting (the headset's microphone): unframed, RTN 1,
/// presentation delay 60 ms
fn make_gs(name: &str, hz: u32, frame_us: u16, octets: u16, latency_ms: u16) -> StreamPreset {
    StreamPreset { presentation_delay_us: 60000, ..make(name, hz, frame_us, octets, 1, latency_ms, TARGET_LATENCY_LOW) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::defs::TARGET_LATENCY_BALANCED;

    #[test]
    fn low_latency_first_puts_the_bap_twins_ahead() {
        let default: Vec<String> = DEFAULT_PRESET_ORDER.iter().map(|s| s.to_string()).collect();
        let order = low_latency_first(&default);
        assert_eq!(
            order,
            [
                "48_6_1", "48_4_1", "48_2_1", "32_2_1", "24_2_1", "16_2_1", "48_6_2", "48_4_2", "48_2_2", "32_2_2",
                "24_2_2", "16_2_2"
            ]
        );
        let table = PresetTable::new();
        for n in &order[..6] {
            let p = table.find(n).unwrap();
            assert!(p.max_transport_latency_ms <= 20, "{n}");
        }
        // Applied twice: the same; names without a twin stay where they are
        assert_eq!(low_latency_first(&order), order);
        let gr = vec!["48_3_gr".to_string(), "48_2_2".to_string()];
        assert_eq!(low_latency_first(&gr), ["48_2_1", "48_3_gr", "48_2_2"]);
    }

    /// v1's table (le_audio_presets.cpp at b819893), written out field by
    /// field: name, Hz, frame us, octets, target latency, framing, RTN,
    /// max transport latency ms, presentation delay us
    type Row = (&'static str, u32, u16, u16, u8, u8, u8, u16, u32);
    const V1: [Row; 24] = [
        ("16_1_1", 16000, 7500, 30, 1, 0, 2, 8, 40000),
        ("16_2_1", 16000, 10000, 40, 1, 0, 2, 10, 40000),
        ("24_1_1", 24000, 7500, 45, 1, 0, 2, 8, 40000),
        ("24_2_1", 24000, 10000, 60, 1, 0, 2, 10, 40000),
        ("32_1_1", 32000, 7500, 60, 1, 0, 2, 8, 40000),
        ("32_2_1", 32000, 10000, 80, 1, 0, 2, 10, 40000),
        ("48_1_1", 48000, 7500, 75, 1, 0, 5, 15, 40000),
        ("48_2_1", 48000, 10000, 100, 1, 0, 5, 20, 40000),
        ("48_3_1", 48000, 7500, 90, 1, 0, 5, 15, 40000),
        ("48_4_1", 48000, 10000, 120, 1, 0, 5, 20, 40000),
        ("48_5_1", 48000, 7500, 117, 1, 0, 5, 15, 40000),
        ("48_6_1", 48000, 10000, 155, 1, 0, 5, 20, 40000),
        ("16_2_2", 16000, 10000, 40, 3, 0, 13, 95, 40000),
        ("24_2_2", 24000, 10000, 60, 3, 0, 13, 95, 40000),
        ("32_2_2", 32000, 10000, 80, 3, 0, 13, 95, 40000),
        ("48_2_2", 48000, 10000, 100, 3, 0, 13, 95, 40000),
        ("48_4_2", 48000, 10000, 120, 3, 0, 13, 100, 40000),
        ("48_6_2", 48000, 10000, 155, 3, 0, 13, 100, 40000),
        ("32_1_gr", 32000, 7500, 60, 1, 0, 1, 15, 10000),
        ("32_2_gr", 32000, 10000, 80, 1, 0, 1, 20, 10000),
        ("48_1_gr", 48000, 7500, 75, 1, 0, 1, 15, 10000),
        ("48_2_gr", 48000, 10000, 100, 1, 0, 1, 20, 10000),
        ("48_3_gr", 48000, 7500, 90, 1, 0, 1, 15, 10000),
        ("48_4_gr", 48000, 10000, 120, 1, 0, 1, 20, 10000),
    ];
    /// Added for the microphone (not in v1)
    const GS: [Row; 4] = [
        ("32_1_gs", 32000, 7500, 60, 1, 0, 1, 15, 60000),
        ("32_2_gs", 32000, 10000, 80, 1, 0, 1, 20, 60000),
        ("48_1_gs", 48000, 7500, 75, 1, 0, 1, 15, 60000),
        ("48_2_gs", 48000, 10000, 100, 1, 0, 1, 20, 60000),
    ];

    #[test]
    fn table_equals_v1() {
        let t = PresetTable::new();
        assert_eq!(t.presets().len(), V1.len() + GS.len());
        for (p, &(name, hz, frame_us, octets, tl, framing, rtn, latency, pd)) in
            t.presets()[V1.len()..].iter().zip(GS.iter())
        {
            assert_eq!(
                (p.name.as_str(), p.sampling_hz, p.frame_us, p.octets, p.target_latency, p.framing, p.rtn),
                (name, hz, frame_us, octets, tl, framing, rtn)
            );
            assert_eq!((p.max_transport_latency_ms, p.presentation_delay_us), (latency, pd));
        }
        for name in DEFAULT_SOURCE_PRESET_ORDER {
            assert!(t.find(name).is_some_and(|p| p.sampling_hz <= 32000), "{name}");
        }
        for (p, &(name, hz, frame_us, octets, tl, framing, rtn, latency, pd)) in t.presets().iter().zip(V1.iter()) {
            assert_eq!(
                (p.name.as_str(), p.sampling_hz, p.frame_us, p.octets, p.target_latency),
                (name, hz, frame_us, octets, tl)
            );
            assert_eq!(
                (p.framing, p.rtn, p.max_transport_latency_ms, p.presentation_delay_us),
                (framing, rtn, latency, pd)
            );
        }
        for name in DEFAULT_PRESET_ORDER {
            assert!(t.find(name).is_some(), "{name}");
        }
        assert_eq!(PresetTable::default(), t);
    }

    #[test]
    fn derived_values() {
        let t = PresetTable::new();
        let p = t.find("48_6_2").unwrap();
        assert_eq!((p.sdu_interval_us(), p.kbps_per_channel()), (10000, 124));
        let p = t.find("48_3_gr").unwrap();
        assert_eq!((p.sdu_interval_us(), p.kbps_per_channel()), (7500, 96));
        assert_eq!(t.find("16_2_1").unwrap().kbps_per_channel(), 32);
        assert!(t.find("48_6_3").is_none());
    }

    #[test]
    fn add_or_replace() {
        let mut t = PresetTable::new();
        let n = t.presets().len();
        let mut p = t.find("48_2_2").unwrap().clone();
        p.rtn = 7;
        t.add(p);
        assert_eq!(t.presets().len(), n);
        assert_eq!(t.find("48_2_2").unwrap().rtn, 7);
        p = make("48_2_x", 48000, 10000, 100, 4, 50, TARGET_LATENCY_BALANCED);
        t.add(p.clone());
        assert_eq!(t.presets().len(), n + 1);
        assert_eq!(t.find("48_2_x"), Some(&p));
    }
}
