//! A streaming session: connect, pick the codec, set up capture, encoder and
//! stream, then keep streaming and reconnect when the link drops — v1's
//! A2dpService::streaming_thread_func_inner, on the session thread of
//! [`crate::Service`].

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use audio_capture::{Capture, CaptureError, CaptureOptions, Format, Running, SampleFormat, Sink, Source};
use bt_host::{BtHost, ConfigureError, ConnectFailure, HeadsetMic, MediaSink, ReconnectError, SdpRecord};
use codec::caps::{self, ConfigError, Configuration, RemoteCaps, Unavailable};
use codec::{CodecKind, Encoder, EncoderConfig, PeerParams, Quality};
use pipeline::{BufferPreset, CaptureInput, InputFormat, Pipeline, PipelineConfig, SampleType};

use crate::health::{CaptureReading, StreamHealth};
use crate::messages::{CodecStopKind, Msg};
use crate::mute_output::OutputMute;
use crate::service::Inner;
use crate::vendor;

/// What to stream (from a profile, or the command line)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamRequest {
    pub device: [u8; 6],
    pub device_name: String,
    /// None = Auto
    pub codec: Option<CodecKind>,
    pub codec_fallback: bool,
    /// `codec` was chosen though the device did not offer it: it is asked
    /// for anyway, with no fallback (the profile's `codec_forced`)
    pub codec_forced: bool,
    /// `codec`'s settings are not held to what the device lists (the
    /// profile's `unlisted_options`)
    pub unlisted_options: bool,
    /// The codecs of developer mode ([`CodecKind::developer_only`]) may be
    /// used (developer mode, settings `debug_mode`): off, the device's are left out as
    /// if it did not offer them and a chosen one falls back
    pub developer_codecs: bool,
    /// The device's codec order (the profile's `codec_order`; the default
    /// under Auto-select): what Auto picks first, and what a chosen codec
    /// the device does not offer falls back to (the first one it offers)
    pub auto_order: codec::AutoOrder,
    pub quality: Quality,
    pub abr: bool,
    /// LHDC V5: low latency asked for (P9[6] where the device lists it, and
    /// the encoder every 10 ms; issue #543)
    pub lhdcv5_low_latency: bool,
    /// aptX Adaptive: source-timed asked for (a time to play on the
    /// piconet clock; the Bose QC Ultra drops a host-timed stream)
    pub aptxad_source_timed: bool,
    /// SBC / SBC XQ: the bitpool wanted (0 = by quality)
    pub sbc_bitpool: u8,
    /// The same for SBC XQ
    pub sbcxq_bitpool: u8,
    /// SBC / SBC XQ: the lowest bitpool wanted (0 = Auto), each codec its
    /// own; [`StreamRequest::sbc_params`] puts it in the SBC setup
    pub sbc_min_bitpool: u8,
    pub sbcxq_min_bitpool: u8,
    /// SBC / SBC XQ: blocks, subbands, allocation, channel mode wanted (the
    /// defaults when not set; what the device does not list falls back).
    /// Its `min_bitpool` is not used: see [`StreamRequest::sbc_params`].
    pub sbc: codec::sbc::SbcParams,
    /// None = the device's rate
    pub sample_rate: Option<u32>,
    /// None = auto (24-bit where the codec carries it)
    pub bit_depth: Option<u8>,
    /// Under Auto-select, each codec's own settings (the profile's): used
    /// for the codec Auto picks while `DevOverrides::auto_codec_settings`
    /// is on (developer mode), else not
    pub codec_values: Vec<(CodecKind, crate::profiles::CodecValues)>,
    pub source: SourceRequest,
    pub volume_sync: VolumeSync,
    /// The default output device is muted while streaming
    /// (`Settings::mutes_output`)
    pub mute_output: bool,
    pub max_media_payload: u16,
    /// LE Audio (experimental) instead of A2DP: the le_stream session
    /// streams to `device` and these extra devices. None: A2DP.
    pub le: Option<bt_host::LeRequest>,
    /// Hearing aids (ASHA, a proof of concept): `device` is one (the
    /// asha_stream session), or one plays beside the A2DP stream to
    /// `device`. None: no hearing aid.
    pub asha: Option<AshaRequest>,
    /// Headset mode (developer mode, docs/headset-mic-dev.md): the
    /// headphones' microphone goes to `mic_output`. Classic devices switch
    /// to the HFP voice link once streaming ([`crate::voice`]); Auto: only
    /// while an application records from the output's capture side.
    pub headset_mic: HeadsetMic,
    /// Where the microphone goes: a render endpoint id (the profile's
    /// `mic_device_id`), from the command line also a friendly-name part or
    /// a path ending in ".wav" (written instead of rendered). None or
    /// empty: the default output device.
    pub mic_output: Option<String>,
    /// The best call codec the voice link may use (the profile's
    /// `voice_codec` with Auto-select off, `--voice-codec`); None: Auto,
    /// the best both sides have. One the headphones lack falls back to the
    /// next lower one.
    pub voice_codec: Option<voice_link::VoiceCodec>,
    /// What is done to the microphone (the profile's `mic_processing`);
    /// [`crate::Service::set_mic_processing`] changes it while streaming
    pub mic_processing: ipc::MicProcessing,
}

/// How long a status of the stream stays before the hearing aid's state
/// replaces it ("Reconnected", then "Connected, with the hearing aid")
const BESIDE_STATUS_HOLD: Duration = Duration::from_secs(2);

/// What a stream does with hearing aids ([`StreamRequest::asha`])
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AshaRequest {
    /// The stream's device is a hearing aid, or one of a pair: both play
    Device,
    /// This hearing aid plays its own side beside the A2DP stream (bimodal),
    /// this many milliseconds later, at this volume (-128 muted to 0)
    Beside { aid: [u8; 6], delay_ms: u32, volume: i8 },
}

/// The bitpools of a request ([`crate::profiles::Profile::bitpools`]; 0 = Auto)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bitpools {
    pub sbc: u8,
    pub sbcxq: u8,
    pub sbc_min: u8,
    pub sbcxq_min: u8,
}

impl StreamRequest {
    /// The request for the log: its addresses zeroed and an Auracast
    /// broadcast code left out. As numbers, the addresses escaped the
    /// diagnostic bundle's masking (a tester's bundle had them).
    pub fn redacted(&self) -> StreamRequest {
        let mut r = self.clone();
        r.device = [0; 6];
        if let Some(le) = r.le.as_mut() {
            le.extra_devices.iter_mut().for_each(|a| *a = [0; 6]);
            if let Some(code) = le.broadcast.as_mut().and_then(|b| b.code.as_mut()) {
                *code = "<code>".into();
            }
        }
        r
    }

    /// The bitpools, as a profile saved while streaming has them
    pub fn set_bitpools(&mut self, b: Bitpools) {
        self.sbc_bitpool = b.sbc;
        self.sbcxq_bitpool = b.sbcxq;
        self.sbc_min_bitpool = b.sbc_min;
        self.sbcxq_min_bitpool = b.sbcxq_min;
    }

    /// The SBC setup of a `kind` stream (SBC or SBC XQ): [`Self::sbc`] with
    /// that codec's minimum bitpool, as the SET_CONFIGURATION and the
    /// encoder take it
    pub fn sbc_params(&self, kind: CodecKind) -> codec::sbc::SbcParams {
        let min_bitpool = match kind {
            CodecKind::Sbc => self.sbc_min_bitpool,
            CodecKind::SbcXq => self.sbcxq_min_bitpool,
            _ => 0,
        };
        codec::sbc::SbcParams { min_bitpool, ..self.sbc }
    }

    /// Whether a session capturing `source` mutes the default output device.
    /// Never mutes an independent `VirtualDevice` (no physical speakers attached,
    /// so Windows' taskbar speaker icon stays unmuted and Realtek Speakers are
    /// completely untouched), nor test tones / recording inputs / received audio.
    pub fn mutes_output(&self, source: &SourceRequest) -> bool {
        self.mute_output
            && !matches!(
                source,
                SourceRequest::TestTone
                    | SourceRequest::InputDevice { .. }
                    | SourceRequest::Received
                    | SourceRequest::VirtualDevice { auto_switch: true, .. }
            )
    }
}

/// Where a stream's audio comes from. OutputDevice: loopback of that output
/// device (issue #193). A virtual or output device with auto_switch is made
/// the Windows default output while the session runs (issue #86).
/// InputDevice: a recording device (microphone, line in), recorded as it is
/// (developer mode, the Auracast tab). Received: what the A2DP sink tool
/// receives from a phone or another PC (developer mode).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceRequest {
    SystemLoopback,
    VirtualDevice { id: String, name: String, auto_switch: bool },
    OutputDevice { id: String, name: String, auto_switch: bool },
    InputDevice { id: String, name: String },
    Application { exe: String },
    TestTone,
    Received,
}

impl SourceRequest {
    /// The output device a session of this source makes Windows' default
    pub fn default_switch(&self) -> Option<&str> {
        self.default_switch_device().map(|(id, _)| id)
    }

    /// As [`SourceRequest::default_switch`], with the device's name
    pub fn default_switch_device(&self) -> Option<(&str, &str)> {
        match self {
            SourceRequest::VirtualDevice { id, name, auto_switch: true }
            | SourceRequest::OutputDevice { id, name, auto_switch: true }
                if !id.is_empty() =>
            {
                Some((id, name))
            }
            _ => None,
        }
    }

    /// The source as the UI shows it (not waiting: the session says when
    /// an application is not running)
    pub fn info(&self) -> SourceInfo {
        let (kind, name) = match self {
            SourceRequest::SystemLoopback => ("loopback", String::new()),
            SourceRequest::VirtualDevice { name, .. } => ("virtual", name.clone()),
            SourceRequest::OutputDevice { name, .. } => ("output", name.clone()),
            SourceRequest::InputDevice { name, .. } => ("input", name.clone()),
            SourceRequest::Application { exe } => ("app", exe.clone()),
            SourceRequest::TestTone => ("tone", String::new()),
            SourceRequest::Received => ("bluetooth", String::new()),
        };
        SourceInfo { kind, name, waiting: false }
    }
}

impl std::fmt::Display for SourceRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SourceRequest::SystemLoopback => f.write_str("system output"),
            SourceRequest::VirtualDevice { name, .. } => write!(f, "virtual device {}", crate::diag::quoted(name)),
            SourceRequest::OutputDevice { name, .. } => write!(f, "output device {}", crate::diag::quoted(name)),
            SourceRequest::InputDevice { name, .. } => write!(f, "recording device {}", crate::diag::quoted(name)),
            SourceRequest::Application { exe } => write!(f, "app {exe}"),
            SourceRequest::TestTone => f.write_str("test tone"),
            SourceRequest::Received => f.write_str("Bluetooth receive"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VolumeSync {
    Off,
    /// The device the audio comes from (the default output in application
    /// mode)
    Auto,
    Device(String),
}

/// What the session reports about the stream
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct StreamInfo {
    pub codec: String,
    pub bitrate_kbps: u32,
    pub sample_rate: u32,
    pub channels: u32,
    /// Bits per sample the codec carries (16, 24); 0: not reported (LE
    /// Audio)
    pub bits: u32,
    pub source_sample_rate: u32,
    pub source_channels: u32,
    pub source_bits: u32,
    /// The profile's codec the device did not offer (codec fallback)
    pub requested_codec: Option<String>,
    /// ... maybe because another device streams on its endpoint
    pub requested_in_use: bool,
    /// Adaptive bit rate on (LDAC, LHDC V5, SBC and SBC XQ)
    pub abr: bool,
    /// The device's maximum bit rate lowered the profile's (LHDC V5)
    pub bitrate_capped: bool,
    /// OPPO earbuds turned Hi-Res on for this connection, after one
    /// reconnect for it (issue #237)
    pub hi_res_set: bool,
    /// LHDC V5 low latency is in the configuration in use (asked for by the
    /// settings and accepted with the stream)
    pub low_latency: bool,
    /// Where the audio comes from (sent again when an application capture
    /// starts or stops waiting for the app)
    pub source: SourceInfo,
    /// What the codec runs with (A2DP; None for LE Audio)
    pub details: Option<Box<CodecDetails>>,
}

/// What an A2DP stream's codec runs with beyond the summary (Diagnostics)
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CodecDetails {
    /// Bytes a packet may carry after its RTP header: media payload
    /// header and codec data (codecs without an RTP header use those 12
    /// bytes too; FastStream and aptX LL packets are shorter by design)
    pub mtu: u32,
    /// Packets start with an RTP header (not classic aptX, aptX LL,
    /// FastStream)
    pub rtp: bool,
    /// Bytes of the media payload header (frame count ...)
    pub media_header: u32,
    /// PCM frames one codec frame stands for
    pub frame_samples: u32,
    /// Bytes of every codec frame, when they all have the same length
    pub frame_bytes: Option<u32>,
    /// Codec frames per packet, when that follows from the frame length
    pub frames_per_packet: Option<u32>,
    pub sbc: Option<SbcDetails>,
    pub aac: Option<AacDetails>,
    /// Any other codec: what the device's endpoint of it lists, as SBC and
    /// AAC say theirs (issue #86)
    pub device: Option<CodecDeviceCaps>,
    /// aptX Adaptive: its version and how its packets are timed
    pub aptx_adaptive: Option<AptxAdaptiveDetails>,
}

/// aptX Adaptive beyond the summary
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct AptxAdaptiveDetails {
    /// The sink is R2 (capability extension), else R1
    pub r2: bool,
    /// Source-timed: each packet carries its time to play on the piconet
    /// clock (the Bose QC Ultra); else host-timed, the sink paces itself
    pub source_timed: bool,
}

/// SBC, SBC XQ and FastStream frames
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SbcDetails {
    /// "mono", "dual_channel", "stereo", "joint_stereo"
    pub channel_mode: String,
    pub blocks: u32,
    pub subbands: u32,
    /// "loudness", "snr"
    pub allocation: String,
    /// The bitpool the encoder uses
    pub bitpool: u32,
    /// The bitpool range of the configuration (SET_CONFIGURATION); None
    /// for FastStream (its codec information has none)
    pub config_bitpool: Option<(u32, u32)>,
    /// What the device's SBC endpoint offers, when it said
    pub device: Option<SbcDeviceCaps>,
    /// SBC / SBC XQ under ABR: the range the bitpool moves in (floor,
    /// ceiling); `bitpool` is then the one in use now
    pub abr_bitpool: Option<(u32, u32)>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SbcDeviceCaps {
    pub sample_rates: Vec<u32>,
    pub channel_modes: Vec<String>,
    pub blocks: Vec<u32>,
    pub subbands: Vec<u32>,
    pub allocations: Vec<String>,
    pub min_bitpool: u32,
    pub max_bitpool: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct AacDetails {
    /// "MPEG-2 AAC-LC" or "MPEG-4 AAC-LC"
    pub object_type: String,
    /// Constant bit rate (the encoder never uses VBR)
    pub bit_rate: u32,
    /// What the device's AAC endpoint offers, when it said
    pub device: Option<AacDeviceCaps>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct AacDeviceCaps {
    pub object_types: Vec<String>,
    pub sample_rates: Vec<u32>,
    pub channels: Vec<u32>,
    /// Its peak bit rate in bps (0 = not said)
    pub max_bitrate: u32,
    pub vbr: bool,
}

fn channel_mode_key(m: codec::sbc::ChannelMode) -> String {
    use codec::sbc::ChannelMode::*;
    match m {
        Mono => "mono",
        DualChannel => "dual_channel",
        Stereo => "stereo",
        JointStereo => "joint_stereo",
    }
    .into()
}

fn allocation_key(a: codec::sbc::Allocation) -> String {
    match a {
        codec::sbc::Allocation::Loudness => "loudness",
        codec::sbc::Allocation::Snr => "snr",
    }
    .into()
}

/// What a device's SBC endpoint offers, as Diagnostics and the profile
/// editor show it
pub fn sbc_device_caps(d: &caps::SbcCapabilities) -> SbcDeviceCaps {
    SbcDeviceCaps {
        sample_rates: d.sample_rates(),
        channel_modes: d.channel_modes().into_iter().map(channel_mode_key).collect(),
        blocks: d.block_lengths().into_iter().map(u32::from).collect(),
        subbands: d.subband_counts().into_iter().map(u32::from).collect(),
        allocations: d.allocations().into_iter().map(allocation_key).collect(),
        min_bitpool: d.min_bitpool.into(),
        max_bitpool: d.max_bitpool.into(),
    }
}

/// What the stream's codec runs with: the configuration sent, what the
/// device offered and the encoder's setup
pub fn codec_details(
    kind: CodecKind,
    config: &Configuration,
    remote: &RemoteCaps,
    encoder: &dyn Encoder,
    mtu: u16,
    sample_rate: u32,
) -> CodecDetails {
    let e = encoder.details();
    let raw = pipeline::packetizer::max_raw(kind, mtu, sample_rate) as u32;
    let frames_per_packet = e.frame_bytes.filter(|&b| b > 0).map(|b| {
        let n = raw / b;
        // SBC counts frames in 4 bits
        if kind.media_header_len() == 1 { n.min(15) } else { n }
    });
    let sbc = e.sbc.map(|c| SbcDetails {
        channel_mode: channel_mode_key(c.channel_mode),
        blocks: c.blocks.into(),
        subbands: c.subbands.into(),
        allocation: allocation_key(c.allocation),
        bitpool: c.bitpool.into(),
        config_bitpool: match config.request {
            caps::ConfigRequest::Sbc { min_bitpool, max_bitpool, .. } => Some((min_bitpool.into(), max_bitpool.into())),
            _ => None,
        },
        device: remote.sbc_caps.filter(|_| kind != CodecKind::FastStream).as_ref().map(sbc_device_caps),
        abr_bitpool: e.sbc_abr.map(|(lo, hi)| (lo.into(), hi.into())),
    });
    let aac = match config.request {
        caps::ConfigRequest::Aac { object_type, bit_rate, .. } => Some(AacDetails {
            object_type: object_type.name().into(),
            bit_rate,
            device: remote.aac_caps.map(|d| AacDeviceCaps {
                object_types: d.object_type_names().into_iter().map(String::from).collect(),
                sample_rates: d.sample_rates(),
                channels: d.channel_counts().into_iter().map(u32::from).collect(),
                max_bitrate: d.bit_rate,
                vbr: d.vbr,
            }),
        }),
        _ => None,
    };
    let device = (!matches!(kind, CodecKind::Sbc | CodecKind::SbcXq | CodecKind::Aac | CodecKind::FastStream))
        .then(|| codec_device_caps(remote).into_iter().find(|c| c.codec == kind.key()))
        .flatten();
    let aptx_adaptive = (kind == CodecKind::AptxAdaptive)
        .then(|| AptxAdaptiveDetails { r2: remote.aptxad_r2(), source_timed: config.aptxad_source_timed() });
    CodecDetails {
        mtu: raw + kind.media_header_len() as u32,
        rtp: kind.uses_rtp(),
        media_header: kind.media_header_len() as u32,
        frame_samples: encoder.pcm_frames_per_codec_frame() as u32,
        frame_bytes: e.frame_bytes,
        frames_per_packet,
        sbc,
        aac,
        device,
        aptx_adaptive,
    }
}

/// The audio source of a stream
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SourceInfo {
    /// "loopback", "virtual", "output", "app" (profile capture modes) or
    /// "tone"
    pub kind: &'static str,
    /// The virtual or output device's name, or the application's executable
    pub name: String,
    /// Application capture: the application is not running
    pub waiting: bool,
}

/// What a device offered at its last connection (kept in
/// device_codecs.json, [`crate::devices::load_codecs`])
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct KnownCodecs {
    /// Codec keys ([`codec_keys`])
    pub keys: Vec<String>,
    /// Its SBC endpoint's capabilities, when it said
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sbc: Option<SbcDeviceCaps>,
    /// What each codec it offered lists (the codec settings offer only
    /// that, issue #86); empty when last recorded by an older version
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub caps: Vec<CodecDeviceCaps>,
    /// OPPO earbuds took the Hi-Res request once: not asked again until this
    /// record is cleared (issue #237)
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hi_res_asked: bool,
    /// Looked at once whether vivo's game mode brings LE Audio, or found not
    /// to be vivo earbuds: not again until this record is cleared (issue #814).
    /// Kept under a key of its own: 3.1.5-beta.2's "le_audio_asked" took the
    /// TWS 5 Pro for another maker's earbuds (their Device ID names their
    /// chip's maker), and is not read, so such earbuds are looked at again.
    #[serde(default, rename = "vivo_checked", skip_serializing_if = "std::ops::Not::not")]
    pub le_audio_asked: bool,
    /// The vendor of its Device ID record ([`vendor::Vendor::id`]), when
    /// one of [`vendor::VENDORS`]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    /// Codec keys it does not list but streams with: one asked for anyway
    /// that played for a while ([`ASSUMED_AFTER`]), or one the user marked
    /// on its card. Each connection takes those it does not list then as
    /// listed ([`with_assumed`]), so Auto and Home's list have them too; one
    /// it refuses loses the mark ([`run`]). Sony WF-1000XM6 in their LE Audio
    /// mode list SBC and AAC only, yet take LDAC on the SBC endpoint; after a
    /// reset they list LDAC again only once each of their connection modes
    /// (Quality, Stability, LE Audio) was chosen in Sony's app. Kept until
    /// the record is cleared.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assumed: Vec<String>,
    /// Codec keys a maker's setting was asked for ([`vendor::CodecSwitch`])
    /// that it did not bring, or that the setting had already: not asked
    /// again until this record is cleared
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub switch_asked: Vec<String>,
}

/// The device's caps with the codecs it streams with but does not list
/// ([`KnownCodecs::assumed`]) added as if it listed them
pub fn with_assumed(remote: RemoteCaps, assumed: &[CodecKind]) -> RemoteCaps {
    assumed.iter().fold(remote, |r, &k| match r.forcing(k).filter(|_| !r.has(k)) {
        Some(caps) => {
            tracing::info!("codec: {} taken as listed: the device streamed with it before", k.name());
            caps
        }
        None => r,
    })
}

impl KnownCodecs {
    /// `kind` taken as listed (`on`), or no longer; whether it changed. Not
    /// before the device's codecs are known, never SBC (every device's), and
    /// never a codec it lists: a mark kept from before stays for when it
    /// stops listing it again (a change of its connection mode)
    pub fn set_assumed(&mut self, kind: CodecKind, on: bool) -> bool {
        let key = kind.key();
        if self.keys.is_empty() || kind == CodecKind::Sbc || self.keys.iter().any(|k| k == key) {
            return false;
        }
        if self.assumed.iter().any(|c| c == key) == on {
            return false;
        }
        self.assumed.retain(|c| c != key);
        if on {
            self.assumed.push(key.to_string());
        }
        true
    }

    /// The codecs it does not list but streams with: a mark on one it lists
    /// now is left out
    pub fn assumed_unlisted(&self) -> Vec<String> {
        self.assumed.iter().filter(|a| !self.keys.contains(a)).cloned().collect()
    }

    /// What a device offered, from its capabilities
    pub fn of(remote: &caps::RemoteCaps) -> KnownCodecs {
        KnownCodecs {
            keys: codec_keys(remote),
            sbc: remote.sbc_caps.as_ref().map(sbc_device_caps),
            caps: codec_device_caps(remote),
            hi_res_asked: false,
            le_audio_asked: false,
            vendor: None,
            assumed: Vec::new(),
            switch_asked: Vec::new(),
        }
    }

    /// Huawei and Honor earbuds list LDAC only after it was asked for (the
    /// stream does)
    pub fn ldac_on_request(&self) -> bool {
        self.vendor.as_deref() == Some(vendor::HUAWEI)
    }
}

/// What a device's endpoint of one codec lists, as far as the codec
/// settings need it
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CodecDeviceCaps {
    /// Codec key ([`codec_keys`])
    pub codec: String,
    /// Sample rates it lists, lowest first (empty: not said)
    #[serde(default)]
    pub sample_rates: Vec<u32>,
    /// Bit depths it lists (empty: not said, or no choice)
    #[serde(default)]
    pub bit_depths: Vec<u32>,
    /// Its largest bit rate in bps (0 = not said)
    #[serde(default)]
    pub max_bitrate: u32,
    /// LHDC V5: it lists low latency (P9[6], issue #543)
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lhdcv5_low_latency: bool,
}

/// What each codec a device offered lists
pub fn codec_device_caps(remote: &caps::RemoteCaps) -> Vec<CodecDeviceCaps> {
    CodecKind::ALL
        .into_iter()
        .filter(|&k| remote.has(k))
        .map(|k| CodecDeviceCaps {
            codec: k.key().to_string(),
            sample_rates: remote.listed_sample_rates(k),
            bit_depths: remote.listed_bit_depths(k),
            max_bitrate: remote.listed_max_bitrate(k),
            lhdcv5_low_latency: k == CodecKind::LhdcV5 && remote.lhdcv5_lists_low_latency(),
        })
        .collect()
}

/// Codec keys ("ldac", "sbc", ...) of what a device offered
pub fn codec_keys(remote: &caps::RemoteCaps) -> Vec<String> {
    CodecKind::ALL.into_iter().filter(|&k| remote.has(k)).map(|k| k.key().to_string()).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum StreamState {
    Idle,
    Connecting,
    Streaming,
    Reconnecting,
    Error,
}

/// Feeds captured audio into the pipeline. Shared so an application
/// capture can be replaced (the app quits and starts again) while the
/// pipeline keeps running; only one capture writes at a time, so the lock is
/// never contended.
///
/// When `silence_until` is set after a connect-time auto-pause, any residual
/// PCM tail draining out of Windows Audio Engine / VB-CABLE before that
/// deadline is replaced with exact digital silence (`push_silence`),
/// guaranteeing zero audible play-through burst on newly connected headphones.
#[derive(Clone)]
struct SharedInput {
    input: Arc<Mutex<CaptureInput>>,
    silence_until: Option<Instant>,
}

fn is_silence_gate_active(silence_until: Option<Instant>, now: Instant) -> bool {
    silence_until.is_some_and(|until| now < until)
}

impl SharedInput {
    fn new(input: CaptureInput, silence_until: Option<Instant>) -> Self {
        Self { input: Arc::new(Mutex::new(input)), silence_until }
    }

    fn post_pause_gate_active(&self, now: Instant) -> bool {
        is_silence_gate_active(self.silence_until, now)
    }
}

impl Sink for SharedInput {
    fn audio(&mut self, data: &[u8], frames: usize, format: Format) {
        if self.post_pause_gate_active(Instant::now()) {
            let frame_bytes = usize::from(format.channels).max(1) * format.sample_format.bytes_per_sample();
            let n = if frames > 0 { frames } else { data.len() / frame_bytes.max(1) };
            self.silence(n, format);
            return;
        }
        if let Ok(mut input) = self.input.try_lock()
            && !crate::multi_out::primary_audio(&mut input, data, 0, format)
        {
            input.push(data);
        }
        // Hearing aids beside this stream (bimodal, a proof of concept)
        crate::asha::tap_audio(data, format);
        // More headphones (developer mode)
        crate::multi_out::tap_audio(data, 0, format);
    }

    fn silence(&mut self, frames: usize, format: Format) {
        if let Ok(mut input) = self.input.try_lock()
            && !crate::multi_out::primary_audio(&mut input, &[], frames, format)
        {
            input.push_silence(frames);
        }
        crate::asha::tap_silence(frames, format);
        crate::multi_out::tap_audio(&[], frames, format);
    }

    fn discontinuity(&mut self, lost_frames: Option<u64>) {
        if let Ok(mut input) = self.input.try_lock() {
            input.discontinuity(lost_frames);
        }
    }
}

pub(crate) fn input_format(f: Format) -> InputFormat {
    InputFormat {
        sample_rate: f.sample_rate,
        channels: f.channels,
        sample: match f.sample_format {
            SampleFormat::F32 => SampleType::F32,
            SampleFormat::I16 => SampleType::I16,
            SampleFormat::I32 => SampleType::I32,
        },
    }
}

/// Application capture that follows the app: attaches by executable name and
/// notices when the process exits, so it can attach again when it is
/// started anew
struct AppSource {
    exe: String,
    sample_rate: u32,
    running: Option<Running>,
    process_id: u32,
    failed_pid: u32,
}

impl AppSource {
    fn attach(&mut self, input: &SharedInput) -> bool {
        let Some(pid) = session_host::activity::find_process(&self.exe) else {
            tracing::trace!("app capture: {} not found", crate::diag::log_name(&self.exe));
            return false;
        };
        let exe = crate::diag::log_name(&self.exe);
        tracing::debug!("app capture: attaching to {exe} (PID {pid}) at {} Hz", self.sample_rate);
        let options = CaptureOptions {
            preferred_rate: Some(self.sample_rate),
            fill_silence: true,
            raw: false,
            silence_behind: codec::dev::overrides().silence_behind,
        };
        let started = Capture::open(&Source::Application { process_id: pid }, &options)
            .and_then(|c| c.start(Box::new(input.clone())));
        match started {
            Ok(r) => {
                tracing::info!("capturing app {exe} (PID {pid})");
                self.running = Some(r);
                self.process_id = pid;
                true
            }
            Err(e) => {
                if self.failed_pid != pid {
                    tracing::warn!("cannot capture {exe} (PID {pid}): {e}");
                }
                self.failed_pid = pid;
                false
            }
        }
    }

    fn exited(&self) -> bool {
        self.running.is_some()
            && (session_host::activity::process_exited(self.process_id)
                || self.running.as_ref().is_some_and(|r| r.ended()))
    }

    fn detach(&mut self) {
        if let Some(r) = self.running.take() {
            r.stop();
        }
    }
}

/// Device capture (loopback of a device, or the test tone). Windows ends a
/// loopback capture when the device is removed, disabled or its format
/// changes, and when an app takes the device in exclusive mode
/// (AUDCLNT_E_DEVICE_INVALIDATED): it is opened again, until the device is
/// back. While an app holds a virtual cable exclusively, the cable's
/// recording side ("CABLE Output") stands in: the cable passes what that app
/// plays through to it (issue #625).
struct DeviceSource {
    source: Source,
    options: CaptureOptions,
    running: Option<Running>,
    /// Logged once per outage
    failed: bool,
    /// `running` records the device's recording side, not `source`
    on_recording_side: bool,
    /// Another app holds the device exclusively and nothing stands in
    held: bool,
}

impl DeviceSource {
    fn new(source: Source, options: CaptureOptions, on_recording_side: bool) -> DeviceSource {
        DeviceSource { source, options, running: None, failed: false, on_recording_side, held: false }
    }

    fn ended(&self) -> bool {
        self.running.as_ref().is_some_and(Running::ended)
    }

    fn detach(&mut self) {
        if let Some(r) = self.running.take() {
            r.stop();
        }
    }

    /// Opens the source again; the caller starts it (its format may differ).
    /// A device another app holds exclusively: its recording side instead,
    /// if it has one.
    fn reopen(&mut self) -> Option<Capture> {
        match open_or_recording_side(&self.source, &self.options) {
            Ok((c, side)) => {
                self.on_recording_side = side;
                self.held = false;
                Some(c)
            }
            Err(e) => {
                self.held = e.in_exclusive_use();
                if !self.failed {
                    tracing::warn!("audio capture: cannot open the device again yet: {e}");
                }
                self.failed = true;
                None
            }
        }
    }

    /// While the recording side stands in: the device itself, once the app
    /// that held it lets go (the loopback opens again)
    fn device_free(&mut self) -> Option<Capture> {
        if !self.on_recording_side {
            return None;
        }
        let capture = Capture::open(&self.source, &self.options).ok()?;
        tracing::info!("audio capture: the device is free again, capturing it instead of its recording side");
        self.on_recording_side = false;
        Some(capture)
    }

    /// Nothing to capture: another app holds the device exclusively
    fn waiting(&self) -> bool {
        self.held && self.running.is_none()
    }

    fn start(&mut self, capture: Capture, input: &SharedInput) -> bool {
        match capture.start(Box::new(input.clone())) {
            Ok(r) => {
                tracing::info!("audio capture: device opened again, capturing");
                self.running = Some(r);
                self.failed = false;
                true
            }
            Err(e) => {
                if !self.failed {
                    tracing::warn!("audio capture: cannot start the device again yet: {e}");
                }
                self.failed = true;
                false
            }
        }
    }
}

enum ActiveSource {
    Capture(DeviceSource),
    App(AppSource),
}

impl ActiveSource {
    /// Nothing to capture for now: an application capture whose app is not
    /// running, or a device another app holds exclusively
    fn waiting(&self) -> bool {
        match self {
            ActiveSource::Capture(d) => d.waiting(),
            ActiveSource::App(a) => a.running.is_none(),
        }
    }

    fn running(&self) -> Option<&Running> {
        match self {
            ActiveSource::Capture(d) => d.running.as_ref(),
            ActiveSource::App(a) => a.running.as_ref(),
        }
    }

    /// For the stream health log (takes the capture's packet gap)
    fn health(&self) -> CaptureReading {
        self.running().map_or_else(CaptureReading::default, |r| CaptureReading {
            filled_frames: r.filled_frames(),
            packet_gap: r.take_packet_gap(),
        })
    }

    fn stop(&mut self) {
        match self {
            ActiveSource::Capture(d) => d.detach(),
            ActiveSource::App(a) => a.detach(),
        }
    }
}

/// Opens a source at the stream's rate, not started yet: a device's capture,
/// or None for an application ([`start_source`] attaches to it). The error is
/// what ends the session.
fn open_source(request: &SourceRequest, rate: u32) -> Result<Option<(DeviceSource, Capture)>, Msg> {
    let source = match request {
        SourceRequest::TestTone => crate::measure::tone_source(),
        SourceRequest::Received => Source::Received,
        SourceRequest::SystemLoopback => Source::SystemLoopback,
        SourceRequest::VirtualDevice { id, .. } => {
            if id.is_empty() {
                return Err(Msg::new("error.no_virtual_device_selected"));
            }
            Source::RenderDevice { id: id.clone() }
        }
        // Empty only in a hand-edited request (Profile::source gives System
        // Loopback for an output device profile without one)
        SourceRequest::OutputDevice { id, .. } if id.is_empty() => return Err(Msg::new("error.wasapi_init")),
        SourceRequest::OutputDevice { id, .. } => Source::RenderDevice { id: id.clone() },
        SourceRequest::InputDevice { id, .. } if id.is_empty() => return Err(Msg::new("error.wasapi_init")),
        SourceRequest::InputDevice { id, .. } => Source::CaptureDevice { id: id.clone() },
        SourceRequest::Application { exe } => {
            let build = audio_capture::windows_build();
            if build < audio_capture::APP_CAPTURE_MIN_BUILD {
                return Err(Msg::with("error.app_capture_unsupported", &[&build]));
            }
            if exe.is_empty() {
                return Err(Msg::new("error.no_app_selected"));
            }
            return Ok(None);
        }
    };
    let options = CaptureOptions {
        preferred_rate: Some(rate),
        fill_silence: *request != SourceRequest::TestTone,
        raw: false,
        silence_behind: codec::dev::overrides().silence_behind,
    };
    match open_or_recording_side(&source, &options) {
        Ok((c, side)) => Ok(Some((DeviceSource::new(source, options, side), c))),
        Err(e) => {
            tracing::error!("audio capture: {e}");
            let key = if matches!(request, SourceRequest::VirtualDevice { .. }) {
                "error.virtual_capture_init"
            } else {
                "error.wasapi_init"
            };
            Err(Msg::new(key))
        }
    }
}

/// Opens `source`. A render device another app holds exclusively: its paired
/// recording side instead (true), if it has one. A virtual cable passes the
/// exclusive app's audio through to that side; a loopback gets nothing.
///
/// For our dynamically unhidden `CABLE In 16ch` virtual endpoint, briefly retries
/// transient `AUDCLNT_E_DEVICE_INVALIDATED` (`0x8889_0004`) while Windows AudioSrv
/// finishes bringing the endpoint online so we never spuriously fall back to muted speakers.
fn open_or_recording_side(source: &Source, options: &CaptureOptions) -> Result<(Capture, bool), CaptureError> {
    const AUDCLNT_E_DEVICE_INVALIDATED: u32 = 0x8889_0004;
    let is_managed_virtual = matches!(source, Source::RenderDevice { id } if audio_capture::is_vb_cable_16ch_id(id));
    let mut attempts = 0u32;
    let held = loop {
        match Capture::open(source, options) {
            Ok(c) => return Ok((c, false)),
            Err(e) if e.in_exclusive_use() => break e,
            Err(e) if is_managed_virtual && e.hresult() == Some(AUDCLNT_E_DEVICE_INVALIDATED) && attempts < 5 => {
                attempts += 1;
                if let Source::RenderDevice { id } = source {
                    let _ = audio_capture::set_endpoint_visibility(id, true);
                }
                tracing::debug!("audio capture: managed virtual endpoint settling (0x88890004), retry {attempts}/5");
                std::thread::sleep(Duration::from_millis(60));
            }
            Err(e) => return Err(e),
        }
    };
    let render = match source {
        Source::RenderDevice { id } => Some(id.clone()),
        Source::SystemLoopback => audio_capture::default_render_device(),
        _ => None,
    };
    let Some(side) = render.as_deref().and_then(audio_capture::paired_capture_device) else {
        tracing::info!("audio capture: another app holds the device exclusively; it has no recording side");
        return Err(held);
    };
    let mut raw_opts = options.clone();
    raw_opts.raw = true;
    match Capture::open(&Source::CaptureDevice { id: side }, &raw_opts) {
        Ok(c) => {
            tracing::info!("audio capture: another app holds the device exclusively, capturing its raw recording side");
            Ok((c, true))
        }
        Err(e) => {
            tracing::warn!("audio capture: another app holds the device exclusively; its recording side: {e}");
            Err(held)
        }
    }
}

/// System Loopback may stand in when `source` cannot be opened: a chosen
/// virtual or output device only (removed, disabled, held by another app),
/// an empty choice stays the error it is
fn loopback_may_replace(source: &SourceRequest) -> bool {
    matches!(source, SourceRequest::VirtualDevice { id, .. } | SourceRequest::OutputDevice { id, .. } if !id.is_empty())
}

/// What the source [`open_source`] opened delivers. Application capture:
/// float stereo at the requested rate, known before the app runs.
fn source_format(opened: &Option<(DeviceSource, Capture)>, rate: u32) -> Format {
    opened
        .as_ref()
        .map_or(Format { sample_rate: rate, channels: 2, sample_format: SampleFormat::F32 }, |(_, c)| c.format())
}

/// The speakers of what [`open_source`] opened (dwChannelMask; 0 = the
/// usual ones of the channel count, as for application capture)
fn source_mask(opened: &Option<(DeviceSource, Capture)>) -> u32 {
    opened.as_ref().map_or(0, |(_, c)| c.channel_mask())
}

/// Whether a source's new format or speakers need the pipeline anew. A
/// mask not stated is the usual one of the channel count, so application
/// capture and a stereo device count as the same
fn source_changed(old: (Format, u32), new: (Format, u32)) -> bool {
    old.0 != new.0 || !pipeline::mix::same_speakers(usize::from(new.0.channels), old.1, new.1)
}

/// Starts what [`open_source`] opened, into the running pipeline
fn start_source(
    opened: Option<(DeviceSource, Capture)>,
    request: &SourceRequest,
    rate: u32,
    input: &SharedInput,
) -> Option<ActiveSource> {
    match (opened, request) {
        (Some((mut device, capture)), _) => match capture.start(Box::new(input.clone())) {
            Ok(r) => {
                device.running = Some(r);
                Some(ActiveSource::Capture(device))
            }
            Err(e) => {
                tracing::error!("audio capture start: {e}");
                None
            }
        },
        (None, SourceRequest::Application { exe }) => {
            let mut app =
                AppSource { exe: exe.clone(), sample_rate: rate, running: None, process_id: 0, failed_pid: 0 };
            if !app.attach(input) {
                // Not running yet is fine: the capture attaches once it is up
                tracing::info!("{exe} is not running yet, waiting for it");
            }
            Some(ActiveSource::App(app))
        }
        _ => None,
    }
}

/// The capture's format changed under a running stream: a new encoder and
/// pipeline take over, with the same stream settings. Without a pipeline
/// (between reconnects) the next one is started with the new format. The
/// error is what ends the session.
#[allow(clippy::too_many_arguments)]
fn restart_pipeline(
    pipeline: &mut Option<Pipeline>,
    kind: CodecKind,
    encoder_config: &EncoderConfig,
    (format, mask): (Format, u32),
    channels: u32,
    input: &SharedInput,
    host: &BtHost,
    software_gain: Arc<std::sync::atomic::AtomicU32>,
) -> Result<(), Msg> {
    let Some(p) = pipeline.take() else { return Ok(()) };
    let Some(sink) = p.stop() else { return Err(Msg::new("error.encode_thread")) };
    let encoder = match codec::create(kind, encoder_config) {
        Ok(e) => e,
        Err(e) => {
            tracing::error!("encoder: {e}");
            host.return_media_sink(sink);
            return Err(Msg::new("error.encoder_init"));
        }
    };
    let (p, new_input) = start_pipeline(encoder, format, mask, channels, encoder_config.mtu, sink, host, software_gain);
    if let Ok(mut i) = input.input.lock() {
        *i = new_input;
    }
    *pipeline = Some(p);
    Ok(())
}

/// Restores the default output device when the session ends (virtual or
/// output device mode switched it), and dynamically hides managed virtual
/// playback endpoints (`CABLE In 16ch`) once default playback is restored so
/// zero `CABLE` devices appear in Windows' playback menu when idle.
pub(crate) struct DefaultDeviceGuard {
    pub(crate) restore: Option<String>,
    /// Managed virtual endpoint (`CABLE In 16ch`) to hide on drop once
    /// `restore` is back as Windows' default (unless handed over to a
    /// following session on the same device, e.g., during a codec switch).
    virtual_to_hide: Option<String>,
}

impl DefaultDeviceGuard {
    pub(crate) fn none() -> DefaultDeviceGuard {
        DefaultDeviceGuard { restore: None, virtual_to_hide: None }
    }

    pub(crate) fn has_switch(&self) -> bool {
        self.restore.is_some() || self.virtual_to_hide.is_some()
    }

    /// Follows the session's source: its device becomes the default output
    /// when it asks for that, keeping the device to restore; any other source
    /// plays through the device from before, restored now. Before the source
    /// opens: System Loopback captures whatever is the default.
    pub(crate) fn follow(&mut self, source: &SourceRequest) {
        self.follow_for_headphone(source, None);
    }

    pub(crate) fn follow_for_headphone(&mut self, source: &SourceRequest, headphone_name: Option<&str>) {
        match source.default_switch_device() {
            Some((id, name)) => {
                let keep = self.restore.take();
                // Keep any previous virtual endpoint hidden only if switching away from it
                let prev_virtual = self.virtual_to_hide.take();
                *self = DefaultDeviceGuard::switch_keeping(id, name, keep, headphone_name);
                if let Some(prev) = prev_virtual.filter(|p| p != id) {
                    let _ = audio_capture::set_endpoint_visibility(&prev, false);
                }
            }
            None => *self = DefaultDeviceGuard::none(),
        }
    }

    /// Makes `id` the default output device. The device before is restored
    /// at the end even when the switch failed: Windows may have switched
    /// one role (Console, Multimedia) before the other failed.
    pub(crate) fn switch_to(id: &str, name: &str) -> DefaultDeviceGuard {
        DefaultDeviceGuard::switch_keeping(id, name, None, None)
    }

    pub(crate) fn switch_to_for_headphone(id: &str, name: &str, headphone_name: Option<&str>) -> DefaultDeviceGuard {
        DefaultDeviceGuard::switch_keeping(id, name, None, headphone_name)
    }

    /// [`DefaultDeviceGuard::switch_to`], restoring `keep` at the end when
    /// it is a device to restore already. The device to restore is held by
    /// the session agent too (restored if the core goes away).
    fn switch_keeping(id: &str, name: &str, keep: Option<String>, headphone_name: Option<&str>) -> DefaultDeviceGuard {
        // The session before kept it switched for this one: its device to
        // restore is this one's. So is a restore the session agent did not
        // get (it was lost).
        let (handed_restore, handed_virtual) = {
            let mut h = handover();
            (h.restore.take(), h.virtual_to_hide.take())
        };
        let handed = handed_restore.or_else(session_host::default_device::take_lost_restore);
        let is_cable_16ch = audio_capture::is_vb_cable_16ch(name, None, None) || audio_capture::is_vb_cable_16ch_id(id);
        let before = session_host::devices::default_render_device();
        let display_name = crate::diag::quoted(crate::diag::log_name(name));
        if crate::paths::service_mode() {
            // The service's log: no device IDs
            tracing::debug!(
                "default output: switching (one before: {}, handed over: {}, cable16ch: {})",
                before.is_some(),
                handed.is_some(),
                is_cable_16ch
            );
        } else {
            tracing::debug!(
                "default output: switching to {display_name} ({id}), was {before:?}, handed over {handed:?}, cable16ch={is_cable_16ch}"
            );
        }
        let mut restore = keep.or(handed).or_else(|| restore_target(before, id));
        // Never treat a VB-CABLE endpoint as the real device to restore on exit
        if is_cable_16ch && restore.as_deref().is_none_or(|r| r == id || audio_capture::is_any_vb_cable_id(r)) {
            restore = audio_capture::pick_non_virtual_fallback_render_device(Some(id));
        }
        if is_cable_16ch {
            // Dynamically rename virtual endpoint to `<Headphone> (BlueCaster Hi-Fi)`,
            // unhide it, enforce 2ch 24-bit 48000 Hz stereo format, and keep inferior CABLE Input hidden.
            if let Err(e) = audio_capture::activate_vb_cable_16ch(id, headphone_name) {
                tracing::warn!("virtual audio: failed to unhide/prepare {display_name}: {e}");
            }
        }
        if let Err(e) = session_host::default_device::switch_render_default(id, restore.as_deref()) {
            tracing::warn!("failed to make {display_name} the default output device: {e}");
        }
        let virtual_to_hide = if is_cable_16ch {
            Some(id.to_string())
        } else {
            // If we handed over from a different virtual cable, hide the old one now
            if let Some(prev) = handed_virtual.filter(|p| p != id) {
                let _ = audio_capture::set_endpoint_visibility(&prev, false);
            }
            None
        };
        DefaultDeviceGuard { restore, virtual_to_hide }
    }
}

/// RAII shared-mode `CAudioLimiter` protection for our independent virtual
/// headphone endpoint (`<Headphone> (BlueCaster Hi-Fi)`).
///
/// Caps active shared-mode app sessions on the virtual endpoint to `-0.265 dBFS`
/// (`SHARED_LIMITER_HEADROOM_SCALAR = 0.97`), keeping `0 dBFS` peaks strictly
/// below Windows' shared-mode `CAudioLimiter` distortion knee (`-0.14 dBFS`)
/// without altering `Speakers (Realtek(R) Audio)`, raising user-lowered sliders,
/// or affecting WASAPI Exclusive Mode. Restores every touched session on Drop.
struct SharedLimiterGuard {
    endpoint_id: Option<String>,
    saved: Vec<(u32, f32)>,
}

impl SharedLimiterGuard {
    fn new(source: &SourceRequest) -> Self {
        let endpoint_id = match source {
            SourceRequest::VirtualDevice { id, .. } if !id.is_empty() => Some(id.clone()),
            _ => None,
        };
        Self { endpoint_id, saved: Vec::new() }
    }

    fn tick(&mut self, exclusive_passthrough: bool) {
        if exclusive_passthrough {
            return;
        }
        let Some(id) = self.endpoint_id.as_deref() else { return };
        let capped =
            audio_capture::cap_endpoint_sessions_for_limiter(id, audio_capture::SHARED_LIMITER_HEADROOM_SCALAR);
        for (pid, orig) in capped {
            if !self.saved.iter().any(|&(p, _)| p == pid) {
                tracing::debug!(
                    "audio quality: applied -0.265 dBFS pre-mixer CAudioLimiter headroom to pid {pid} (was {:.3})",
                    orig
                );
                self.saved.push((pid, orig));
            }
        }
    }

    fn follow(&mut self, source: &SourceRequest) {
        let next = match source {
            SourceRequest::VirtualDevice { id, .. } if !id.is_empty() => Some(id.clone()),
            _ => None,
        };
        if next != self.endpoint_id {
            self.restore();
            self.endpoint_id = next;
        }
    }

    fn restore(&mut self) {
        if let Some(id) = self.endpoint_id.as_deref()
            && !self.saved.is_empty()
        {
            audio_capture::restore_endpoint_sessions_volume(
                id,
                &self.saved,
                audio_capture::SHARED_LIMITER_HEADROOM_SCALAR,
            );
            self.saved.clear();
        }
    }
}

impl Drop for SharedLimiterGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

/// The device to restore: the one before, unless that is the one switched to
fn restore_target(before: Option<String>, switched_to: &str) -> Option<String> {
    before.filter(|b| b != switched_to)
}

/// A session stopped for one that switches the default output to the same
/// device (its settings changed, issue #203): Windows stays on that device
/// through the reconnect instead of playing through the speakers for a few
/// seconds, and the device to restore passes to the new session
#[derive(Debug, Default, PartialEq)]
struct DefaultHandover {
    /// The device the session about to start switches to (set while the
    /// running one stops)
    next: Option<String>,
    /// The device to restore that the stopped session left to the new one
    restore: Option<String>,
    /// Managed virtual endpoint (`CABLE In 16ch`) kept visible for the next
    /// session on the same device (hidden if the next session fails to start).
    virtual_to_hide: Option<String>,
}

static HANDOVER: Mutex<DefaultHandover> =
    Mutex::new(DefaultHandover { next: None, restore: None, virtual_to_hide: None });

fn handover() -> std::sync::MutexGuard<'static, DefaultHandover> {
    HANDOVER.lock().unwrap_or_else(|e| e.into_inner())
}

impl DefaultHandover {
    /// A session ends with `restore` to restore (and optional `virtual_to_hide`)
    /// while `current` is the default output: kept for the next session when it
    /// switches to the current one; otherwise returned to restore & hide now.
    fn end(
        &mut self,
        current: Option<&str>,
        restore: Option<String>,
        virtual_to_hide: Option<String>,
    ) -> Option<(Option<String>, Option<String>)> {
        if self.next.is_some() && self.next.as_deref() == current {
            self.restore = restore;
            self.virtual_to_hide = virtual_to_hide;
            None
        } else {
            Some((restore, virtual_to_hide))
        }
    }

    /// The device left to restore that no session took over (the new one
    /// ended before switching)
    fn unclaimed(&mut self) -> Option<(Option<String>, Option<String>)> {
        if self.next.is_some() {
            None
        } else {
            let r = self.restore.take();
            let v = self.virtual_to_hide.take();
            (r.is_some() || v.is_some()).then_some((r, v))
        }
    }
}

/// The session about to start switches to `next` (None: it does not, or no
/// session starts): set while the running one stops
pub(crate) fn expect_default_switch(next: Option<&str>) {
    handover().next = next.map(str::to_string);
}

/// After a session ended: restores the device a stopped session left to
/// one that never switched, and hides `CABLE In 16ch` if it was left visible.
pub(crate) fn restore_unclaimed_default() {
    let unclaimed = handover().unclaimed();
    if let Some((restore_id, virtual_id)) = unclaimed {
        if let Some(id) = restore_id.as_deref() {
            restore_default(id);
        }
        if virtual_id.is_some() {
            audio_capture::deactivate_vb_cable_16ch_for_idle(restore_id.as_deref());
        }
    }
}

fn restore_default(id: &str) {
    tracing::debug!("default output: restoring {}", crate::diag::log_name(id));
    if let Err(e) = session_host::default_device::restore_render_default(id) {
        tracing::warn!("could not restore the default output device: {e}");
    }
}

/// Logs the gaps WASAPI reports in the captured audio as they increase, at
/// most every 2 s (v1 WasapiCapture: "Data discontinuity (count=N)"; the
/// capture already skips the ones right after it starts)
#[derive(Default)]
pub(crate) struct DiscontinuityLog {
    reported: u64,
    last: Option<Instant>,
}

const DISCONTINUITY_LOG_INTERVAL: Duration = Duration::from_secs(2);

impl DiscontinuityLog {
    /// The capture's count now; Some((count, new since the last log)) when
    /// it is time to log. A new capture (count below the last) starts over.
    pub(crate) fn check(&mut self, count: u64, now: Instant) -> Option<(u64, u64)> {
        if count < self.reported {
            self.reported = 0;
        }
        if count == self.reported
            || self.last.is_some_and(|t| now.saturating_duration_since(t) < DISCONTINUITY_LOG_INTERVAL)
        {
            return None;
        }
        let new = count - self.reported;
        self.reported = count;
        self.last = Some(now);
        Some((count, new))
    }

    pub(crate) fn tick(&mut self, count: u64) {
        if let Some((count, new)) = self.check(count, Instant::now()) {
            tracing::warn!("capture: data discontinuity (count={count}, {new} new)");
        }
    }
}

impl Drop for DefaultDeviceGuard {
    fn drop(&mut self) {
        let restore_id = self.restore.take();
        let virtual_id = self.virtual_to_hide.take();
        if restore_id.is_some() || virtual_id.is_some() {
            let mut h = handover();
            let current = h.next.is_some().then(session_host::devices::default_render_device).flatten();
            let now = h.end(current.as_deref(), restore_id, virtual_id);
            drop(h);
            match now {
                Some((restore_id, virtual_id)) => {
                    // Idempotent auto-pause BEFORE restoring laptop speakers (with brief
                    // SMTC settle wait) so audio never leaks out of built-in speakers upon
                    // headphone disconnect.
                    let pause_res = win_sys::media_keys::pause_if_playing_and_wait(Duration::from_millis(250));
                    tracing::info!("default output: pre-speaker-restore auto-pause -> {pause_res:?}");
                    if let Some(id) = restore_id.as_deref() {
                        restore_default(id);
                    }
                    if virtual_id.is_some() {
                        // Restore real default first (above), then rename back to standby
                        // label and hide so zero virtual devices remain visible when idle.
                        audio_capture::deactivate_vb_cable_16ch_for_idle(restore_id.as_deref());
                    }
                }
                None => tracing::debug!("default output: kept for the next session"),
            }
        }
    }
}

/// Why a stack is restarted after sleep (also in the log and the flow)
pub(crate) const RESUMED: &str = "the PC resumed from sleep";
const ADAPTER_STOPPED: &str = "the Bluetooth adapter stopped working";

/// The capture rate a profile's Auto sample rate asks for (issue #86)
const AUTO_SAMPLE_RATE: u32 = 48000;

/// How long a packet may wait in the send queue with LHDC V5 low latency
/// (20 packets of 5 ms; normal waits stay under 30 ms; issue #543): a
/// backed-up link costs a short gap instead of ~300 ms of delay that stays
const LL_QUEUE_MAX_WAIT_MS: u32 = 100;

/// How long a packet may wait in the send queue while the controller drops
/// stale audio (bt_host::media_flush_ms). Matches MEDIA_FLUSH_MS (200 ms) so
/// steady-state queuing stays tight (2-6 packets / 10-30 ms) without dropping
/// transient radio jitter spikes.
const FLUSH_QUEUE_MAX_WAIT_MS: u32 = 200;

/// 2-DH5 ACL payload ceiling (`679 B`) minus L2CAP header (`4 B`) and RTP header (`12 B`).
/// Capping `SBC-XQ` media MTU to `663 B` on `2-DH5`-only sinks (e.g. `Technics EAH-AZ80`)
/// packs 3 × 184 B frames (`553 B` media = `569 B` ACL) cleanly into 1 unfragmented 2-DH5
/// baseband slot instead of fragmenting 4 frames (`753 B` ACL) across two baseband slots.
const TWO_DH5_MEDIA_MTU_CAP: u16 = 663;

fn effective_media_mtu(kind: CodecKind, negotiated_mtu: u16, link_2dh5_only: bool) -> u16 {
    if kind == CodecKind::SbcXq && link_2dh5_only { negotiated_mtu.min(TWO_DH5_MEDIA_MTU_CAP) } else { negotiated_mtu }
}

/// Extra jitter-absorption ceiling when single-radio BLE HID coexistence is
/// active alongside BR/EDR A2DP (e.g. Logitech MX Master 3 + EAH-AZ80 /
/// Marshall Emberton II): drop-only cap of 240 ms (verified 0-drop on EAH-AZ80
/// LDAC 990 while keeping steady-state queue at 2-6 packets / 10-30 ms).
const COEX_QUEUE_MAX_WAIT_MS: u32 = 240;

/// Suspends the A2DP stream and starts it again (crate::loss_resync after
/// heavy loss, or stream.resync by hand): the headphones start their buffer
/// from scratch, without the delay they added. The pipeline goes on; its
/// packets are dropped uncounted while the stream is suspended. A stream
/// that does not start again drops the link, so the session connects again.
fn resync_stream(host: &BtHost, why: &str) {
    tracing::info!("stream: {why}; restarting the stream so the headphones drop the delay they added");
    let t = Instant::now();
    if host.restart_stream() {
        tracing::info!("stream: restarted in {} ms", t.elapsed().as_millis());
    } else {
        tracing::warn!("stream: did not start again after the restart, dropping the link to connect again");
        host.drop_acl_link(Duration::from_secs(2));
    }
}

/// Sets how long a packet may wait in the send queue for an encoder set up
/// with `peer` (no BLE HID coexistence).
pub(crate) fn set_queue_max_wait(stats: &bt_host::LinkStats, peer: &PeerParams) {
    set_queue_max_wait_coex(stats, peer, false);
}

/// Coexistence-aware send-queue wait limit: developer mode's override, else
/// LL_QUEUE_MAX_WAIT_MS for LHDC V5 low latency, else COEX_QUEUE_MAX_WAIT_MS
/// when BLE HID coexistence is active with media flush on, else
/// FLUSH_QUEUE_MAX_WAIT_MS with media flush on, else the queue default (0).
pub(crate) fn set_queue_max_wait_coex(stats: &bt_host::LinkStats, peer: &PeerParams, hid_coex: bool) {
    let dev = codec::dev::overrides().queue_max_wait_ms;
    let flush = bt_host::media_flush_ms() > 0;
    let wait = if dev > 0 {
        dev
    } else if peer.lhdcv5_low_latency {
        LL_QUEUE_MAX_WAIT_MS
    } else if flush && hid_coex {
        COEX_QUEUE_MAX_WAIT_MS
    } else if flush {
        FLUSH_QUEUE_MAX_WAIT_MS
    } else {
        0
    };
    stats.queue_max_wait_fixed.store(dev > 0, std::sync::atomic::Ordering::Relaxed);
    stats.queue_max_wait_ms.store(wait, std::sync::atomic::Ordering::Relaxed);
    let effective = stats.effective_queue_max_wait().as_millis();
    if dev > 0 {
        tracing::info!("send queue: packets dropped after {wait} ms (developer mode)");
    } else if peer.lhdcv5_low_latency {
        tracing::info!("send queue: packets dropped after {effective} ms (LHDC V5 low latency)");
    } else if flush && hid_coex {
        if let Some(delay) = stats.sink_delay()
            && effective < u128::from(wait)
        {
            tracing::info!(
                "send queue: packets dropped after {effective} ms (bounded from {wait} ms by {:.1} ms sink delay; BLE HID coexistence active)",
                delay.as_secs_f64() * 1000.0
            );
        } else {
            tracing::info!("send queue: packets dropped after {effective} ms (BLE HID coexistence headroom)");
        }
    } else if wait > 0 {
        tracing::info!("send queue: packets dropped after {effective} ms (stale audio dropped)");
    }
}

/// A new stack (sleep, a stopped adapter): the adapter may take a while to
/// come back
const RESTART_ATTEMPTS: u32 = 10;
/// A link that faded (out of range) on a working stack: three pages right
/// away, for a link that only dropped
const LINK_LOSS_ATTEMPTS: u32 = 3;
/// The wait before each attempt of [`LINK_LOSS_ATTEMPTS`]
const RECONNECT_WAIT: Duration = Duration::from_secs(3);
/// The waits (seconds) before the pages that follow [`LINK_LOSS_ATTEMPTS`]
/// for headphones out of range, about 9 minutes in all: back in range, many
/// do not connect to the PC by themselves. Never for headphones that were
/// turned off or switched away: those connect by themselves, and a page
/// would take them from the phone they may be meant for.
const AWAY_WAITS: [u64; 10] = [15, 30, 60, 60, 60, 60, 60, 60, 60, 60];

/// `back_on`: the headphones were turned off and connected again
fn reconnect_attempts(restarted: bool, back_on: bool) -> u32 {
    if restarted {
        RESTART_ATTEMPTS
    } else if back_on {
        LINK_LOSS_ATTEMPTS
    } else {
        LINK_LOSS_ATTEMPTS + AWAY_WAITS.len() as u32
    }
}

/// The wait before `attempt` (counted from 1), as [`reconnect_attempts`]
fn reconnect_wait(attempt: u32, restarted: bool, back_on: bool) -> Duration {
    if restarted || back_on {
        return RECONNECT_WAIT;
    }
    let away = attempt.checked_sub(LINK_LOSS_ATTEMPTS + 1).and_then(|i| AWAY_WAITS.get(i as usize));
    away.map_or(RECONNECT_WAIT, |&s| Duration::from_secs(s))
}

/// What the streaming loop does about the link
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinkCheck {
    Fine,
    /// The device dropped the link: connect it again on the same stack
    Reconnect,
    /// The stack cannot be used any more: start a new one first
    Restart(&'static str),
    /// The PC is going to sleep and took the adapter (or the link) with it:
    /// stop the stack and wait for the resume, spending no attempt
    SleepThrough,
}

/// What connects again only with Reconnect automatically on: the device
/// gone, by itself or through the PC's sleep. A stack that stopped working is
/// recovered either way.
fn needs_auto_reconnect(check: LinkCheck) -> bool {
    matches!(check, LinkCheck::Reconnect | LinkCheck::SleepThrough | LinkCheck::Restart(RESUMED))
}

fn check_link(lost: bool, stalled: bool, stale: bool, suspending: bool) -> LinkCheck {
    if suspending {
        // A stack left from an earlier sleep is replaced after this one;
        // while the adapter still works, the stream goes on
        return if lost || stalled { LinkCheck::SleepThrough } else { LinkCheck::Fine };
    }
    if stale {
        LinkCheck::Restart(RESUMED)
    } else if stalled {
        LinkCheck::Restart(ADAPTER_STOPPED)
    } else if lost {
        LinkCheck::Reconnect
    } else {
        LinkCheck::Fine
    }
}

/// Headphones turned off: release Windows audio guards, notify Idle
/// (`status.device_off`), and wait for them to reconnect to the PC.
#[allow(clippy::too_many_arguments)]
fn wait_after_device_off(
    inner: &Inner,
    host: &BtHost,
    device: [u8; 6],
    pipeline: &mut Option<Pipeline>,
    active: &mut ActiveSource,
    volume: &mut Option<crate::volume_sync::VolumeSyncer>,
    default_guard: &mut DefaultDeviceGuard,
    switch_default_again: &mut bool,
    output_mute: &mut OutputMute,
) -> bool {
    tracing::info!("the headphones were turned off or disconnected themselves");
    inner.notify(StreamState::Idle, Msg::new("status.device_off"));
    play_through_windows(active, volume, default_guard, switch_default_again, output_mute);
    if !wait_for_device(inner, host, device, pipeline) {
        return false;
    }
    tracing::info!("the headphones connected again, resuming");
    true
}

/// Windows plays through the device before (its speakers) while the
/// headphones are away, as after Disconnect (#132). Detaches volume & virtual
/// capture before hiding `CABLE In 16ch` so zero handles linger on it.
fn play_through_windows(
    active: &mut ActiveSource,
    volume: &mut Option<crate::volume_sync::VolumeSyncer>,
    default_guard: &mut DefaultDeviceGuard,
    switch_default_again: &mut bool,
    output_mute: &mut OutputMute,
) {
    if default_guard.has_switch() {
        if let Some(v) = volume.as_mut() {
            v.stop();
        }
        if default_guard.virtual_to_hide.is_some() {
            active.stop();
        }
        *default_guard = DefaultDeviceGuard::none();
        *switch_default_again = true;
    } else {
        // App-loopback fallback mode: pause active media BEFORE unmuting laptop speakers.
        let _ = win_sys::media_keys::pause_if_playing();
    }
    output_mute.tick(false);
}

fn should_wait_for_late_device_off(back_on: bool, restart_why: Option<&str>, lost_to_device: bool) -> bool {
    !back_on && restart_why.is_none() && lost_to_device
}

/// The headphones ended the link themselves (turned off). Headphones that
/// switch off release A2DP first and drop the link a moment later, so a
/// release is given that moment before reconnecting.
fn device_turned_off(inner: &Inner, host: &BtHost) -> bool {
    let until = Instant::now() + Duration::from_millis(1500);
    loop {
        if host.lost_to_the_device() {
            return true;
        }
        if Instant::now() >= until {
            return false;
        }
        inner.wait_tick(Duration::from_millis(100));
    }
}

/// The headphones were turned off: nothing is sent until they connect to
/// the PC again (true). False when the session ends instead: stopped, or
/// the stack has to start anew (sleep, a stopped adapter), which the next
/// connection does. Another saved device that connects to the PC meanwhile
/// is announced ([`ServiceEvent::OtherDeviceBack`]): the core starts its
/// session, which ends this one (issue #86: with two devices, turning on
/// the other one connected nothing).
fn wait_for_device(inner: &Inner, host: &BtHost, device: [u8; 6], pipeline: &mut Option<Pipeline>) -> bool {
    inner.waiting_for_device();
    host.device_came_back(device);
    if let Some(p) = pipeline.take()
        && let Some(s) = p.stop()
    {
        host.return_media_sink(s);
    }
    let t = Instant::now();
    let back = loop {
        inner.wait_tick(Duration::from_millis(200));
        if inner.stop_requested()
            || inner.power.suspending()
            || inner.power.stale()
            || host.stalled()
            || !inner.auto_reconnect()
        {
            break false;
        }
        match host.link_came_up() {
            Some(a) if a == device => break true,
            Some(a) if is_saved(inner, a) => {
                tracing::info!("device off: {} connected to the PC instead", bt_host::addr_str(&a));
                inner.other_device_back(a);
            }
            Some(a) => tracing::debug!("device off: {} connected, not a saved device", bt_host::addr_str(&a)),
            None => {}
        }
    };
    tracing::debug!("device off: waited {} s, back {back}", t.elapsed().as_secs());
    inner.done_waiting_for_device(back);
    back
}

/// A device saved on Audio Devices (classic)
fn is_saved(inner: &Inner, addr: [u8; 6]) -> bool {
    let a = bt_host::addr_str(&addr);
    crate::devices::load(inner.config_dir()).iter().any(|d| d.address.eq_ignore_ascii_case(&a))
}

/// The PC is going to sleep: the stack is shut down quietly (the pipeline's
/// media sink belongs to it) and the session waits for the resume. Returns
/// why the stack is then started anew, None when the session was stopped.
fn sleep_through(inner: &Inner, pipeline: &mut Option<Pipeline>) -> Option<&'static str> {
    tracing::info!("the PC is going to sleep, reconnecting after it resumes");
    if let Some(p) = pipeline.take() {
        let _ = p.stop();
    }
    inner.shutdown_host_for_sleep();
    let t = Instant::now();
    if !inner.wait_for_resume() {
        tracing::debug!("sleep: stopped while waiting for the resume");
        return None;
    }
    tracing::debug!("sleep: resumed after {} s, stack stale {}", t.elapsed().as_secs(), inner.power.stale());
    Some(if inner.power.stale() { RESUMED } else { ADAPTER_STOPPED })
}

/// A Bluetooth failure on a Realtek adapter that runs its ROM code is the
/// missing firmware, whatever the step that failed (issue #81: the adapter
/// opens and HCI comes up, then nothing connects or streams)
fn rom_or(host: &BtHost, msg: Msg) -> Msg {
    if !host.realtek_rom_firmware() {
        return msg;
    }
    tracing::warn!("{}: the Realtek firmware is not loaded", msg.english());
    Msg::new("firmware.rom_running")
}

/// The SDP records of the device streamed to, asked once a session: for
/// the vendor checks and the device's Services tag
/// ([`Inner::learn_services`])
enum Records {
    NotAsked,
    /// The services thread asks
    Asking(std::sync::mpsc::Receiver<Option<Vec<SdpRecord>>>),
    Known(Option<Vec<SdpRecord>>),
}

impl Records {
    fn get(&mut self, host: &BtHost, device: [u8; 6]) -> Option<&[SdpRecord]> {
        if let Records::Asking(rx) = self {
            let got = rx.recv_timeout(bt_host::sdp_services::DEADLINE + Duration::from_secs(3)).ok().flatten();
            // Its query failed (the link went down meanwhile): asked again
            *self = if got.is_some() { Records::Known(got) } else { Records::NotAsked };
        }
        if let Records::NotAsked = self {
            *self = Records::Known(ask_records(host, device));
        }
        match self {
            Records::Known(r) => r.as_deref(),
            _ => None,
        }
    }

    /// Whether the records were asked for and came
    fn known(&self) -> bool {
        matches!(self, Records::Known(Some(_)))
    }

    /// The records known now, taken (for the services thread)
    fn take_known(&mut self) -> Option<Vec<SdpRecord>> {
        match std::mem::replace(self, Records::NotAsked) {
            Records::Known(r) => r,
            other => {
                *self = other;
                None
            }
        }
    }
}

/// The device's SDP records; a moment's wait while the dialog's query runs
fn ask_records(host: &BtHost, device: [u8; 6]) -> Option<Vec<SdpRecord>> {
    for _ in 0..5 {
        match host.device_services(device) {
            Ok(r) => return Some(r),
            Err(bt_host::ServicesError::Busy) => std::thread::sleep(Duration::from_millis(500)),
            Err(e) => {
                tracing::info!("SDP records not known ({e:?})");
                return None;
            }
        }
    }
    tracing::info!("SDP records not known (another query runs)");
    None
}

/// Earbuds of a vendor's protocol: by the maker's id in their Device ID
/// record, or by the maker's own service ([`vendor::Vendor::claim`]); never
/// by their name (the user may choose that). Developer mode may say always
/// or never.
fn vendor_made(host: &BtHost, req: &StreamRequest, records: &mut Records, id: &str) -> bool {
    let Some(v) = vendor::vendor(id) else { return false };
    match vendor::mode(id) {
        vendor::Mode::Never => {
            tracing::info!("{}: left alone (developer mode)", v.name);
            return false;
        }
        vendor::Mode::Always => {
            tracing::info!("{}: its protocol whatever the Device ID (developer mode)", v.name);
            return true;
        }
        vendor::Mode::Auto => {}
    }
    let listed = records.get(host, req.device);
    let d = listed.and_then(bt_host::device_id);
    // Earbuds whose Device ID names their chip's maker (vivo TWS 5 Pro:
    // Bestechnic, issue #814) are theirs by their own service, for the
    // vendors that say so (Vendor::service_over_device_id)
    let claim = v.claim(d, listed.is_some_and(|r| v.lists_own_service(r)));
    match d {
        None if claim.theirs() => {
            tracing::info!("{}: no Device ID from the device, their own service listed", v.name)
        }
        None => tracing::info!("{}: no Device ID from the device, left alone", v.name),
        Some(d) => tracing::info!(
            "{}: Device ID {}:{:04X}:{:04X} ({})",
            v.name,
            d.source,
            d.vendor,
            d.product,
            match claim {
                vendor::Claim::DeviceId => "theirs",
                vendor::Claim::ServiceOverDeviceId => "another maker's, their own service listed",
                _ => "not theirs",
            }
        ),
    }
    claim.theirs()
}

/// Whether the device lists a codec AirPods never offer (they list SBC and AAC)
fn lists_codec_airpods_lack(remote: &RemoteCaps) -> bool {
    CodecKind::ALL.iter().any(|&k| !matches!(k, CodecKind::Sbc | CodecKind::SbcXq | CodecKind::Aac) && remote.has(k))
}

fn connect_error(f: Option<ConnectFailure>) -> Msg {
    Msg::new(match f {
        Some(ConnectFailure::Stalled) => "error.btstack_no_answer",
        Some(ConnectFailure::NoAnswer) => "error.connect_no_answer",
        Some(ConnectFailure::LinkLost) => "error.connect_link_lost",
        Some(ConnectFailure::Refused) => "error.connect_refused",
        Some(ConnectFailure::AuthFailed) => "error.connect_auth_failed",
        _ => "error.pairing_hint",
    })
}

/// How long a source-timed stream waits for its piconet clock reading
const PICONET_CLOCK_WAIT: Duration = Duration::from_millis(1500);

/// The A2DP link's piconet clock reading. Read Clock goes out when the
/// sink's capabilities arrive (bt-host); on a busy controller its answer can
/// come after AVDTP OPEN, so this waits up to [`PICONET_CLOCK_WAIT`], unless
/// the controller does not have the command.
fn piconet_clock(host: &BtHost) -> Option<(u32, Instant)> {
    let deadline = Instant::now() + PICONET_CLOCK_WAIT;
    loop {
        let link = host.stats().link();
        let reading = link.piconet_clock;
        if reading.is_none() && link.piconet_clock_unavailable {
            tracing::error!(
                "aptX Adaptive: this Bluetooth adapter does not report the piconet clock, which a source-timed \
                 stream needs: turn Source-timed off on the codec's card"
            );
            return None;
        }
        if reading.is_some() || Instant::now() >= deadline {
            if reading.is_none() {
                tracing::error!(
                    "aptX Adaptive: no piconet clock reading within {} ms, which a source-timed stream needs",
                    PICONET_CLOCK_WAIT.as_millis()
                );
            }
            return reading;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The rate a `kind` stream to `remote` runs at for the `preferred` one
fn picked_rate(remote: &RemoteCaps, kind: CodecKind, preferred: u32, quality: codec::Quality) -> u32 {
    match kind {
        CodecKind::Aptx | CodecKind::AptxHd | CodecKind::AptxLl => remote.pick_aptx_sample_rate(kind, preferred),
        CodecKind::LhdcV5 => remote.pick_lhdcv5_sample_rate(preferred),
        CodecKind::Ldac => remote.pick_ldac_sample_rate(preferred),
        CodecKind::FastStream => remote.pick_faststream_sample_rate(preferred),
        CodecKind::AptxAdaptive => remote.pick_aptxad_sample_rate(preferred, quality.for_codec(kind)),
        CodecKind::Opus | CodecKind::Opus05 => 48000,
        CodecKind::Ssc => remote.pick_ssc_sample_rate(preferred),
        CodecKind::Aac => remote.pick_aac_sample_rate(preferred),
        CodecKind::Sbc | CodecKind::SbcXq => {
            let listed = remote.listed_sample_rates(kind);
            if preferred == 44100 && (listed.is_empty() || listed.contains(&44100)) {
                44100
            } else if listed.is_empty() || listed.contains(&48000) {
                48000
            } else if listed.contains(&44100) {
                44100
            } else {
                48000
            }
        }
    }
}

/// A further headphone's stream (more headphones, developer mode,
/// [`crate::multi_out`]): the codec chosen for it where it lists that one,
/// else Auto's for several headphones ([`crate::multi_out::auto_codec`]:
/// a modest one, capped to the budget), at the stream's capture rate where
/// the codec has it. `req` is the stream's; its codec choices and settings
/// are its own headphones' and not used. ABR is on where the codec has it.
/// Returns the configuration, the encoder setup without its media payload
/// size, and the budget Auto kept to (None: the codec chosen).
pub(crate) fn extra_codec(
    host: &BtHost,
    req: &StreamRequest,
    remote: &RemoteCaps,
    capture_rate: u32,
    channels: u32,
    pick: crate::multi_out::ExtraPick,
) -> Result<(Configuration, EncoderConfig, Option<crate::multi_out::Budget>), String> {
    let mut req = req.clone();
    req.codec = None;
    req.codec_forced = false;
    req.codec_values.clear();
    req.sample_rate = None;
    req.bit_depth = None;
    req.aptxad_source_timed = false;
    req.lhdcv5_low_latency = false;
    req.quality = Quality::High;
    req.sbc = Default::default();
    req.set_bitpools(Bitpools { sbc: 0, sbcxq: 0, sbc_min: 0, sbcxq_min: 0 });
    let (remote, _) = without_developer_codecs(&req, remote.clone());
    let chosen = pick.choice.filter(|&k| k.available() && remote.has(k));
    if let Some(k) = pick.choice.filter(|_| chosen.is_none()) {
        tracing::info!("more headphones: {} chosen but not offered by the headphones, Auto instead", k.name());
    }
    let (kind, budget) = match chosen {
        Some(k) => (k, None),
        None => match crate::multi_out::auto_codec(&remote, pick.primary, pick.budget) {
            Some(k) => (k, Some(pick.budget)),
            None => (remote.best_in(&req.auto_order).ok_or("no codec both sides have")?, None),
        },
    };
    // Auto's budget: 48 kHz at most (96 kHz doubles aptX Adaptive's rate)
    let top = if budget.is_some() { kind.max_sample_rate().min(48000) } else { kind.max_sample_rate() };
    let rate = picked_rate(&remote, kind, capture_rate.min(top), req.quality);
    let bits: u8 = match kind {
        CodecKind::AptxAdaptive | CodecKind::Ldac | CodecKind::AptxHd => 24,
        CodecKind::Ssc => remote.ssc_bits(rate, false),
        CodecKind::LhdcV5 if remote.lhdcv5_24bit() => 24,
        _ => 16,
    };
    let asks = asks(&req, kind, &remote);
    let config =
        remote.configuration_with(kind, rate, channels, bits, asks, req.sbc_params(kind)).map_err(|e| e.to_string())?;
    let mut encoder = EncoderConfig {
        sample_rate: rate,
        channels,
        quality: req.quality.for_codec(kind),
        mtu: 0,
        bits_per_sample: bits,
        // One radio carries every stream: where the codec can step down when
        // its queue backs up, it does, whatever the stream's profile says
        abr: matches!(kind, CodecKind::Ldac | CodecKind::LhdcV5 | CodecKind::AptxAdaptive | CodecKind::Ssc),
        peer: peer_params(host, &remote, kind, channels, &req),
    };
    if let Some(b) = budget {
        match kind {
            CodecKind::Aac => {
                let sink = encoder.peer.aac_max_bitrate;
                encoder.peer.aac_max_bitrate = if sink == 0 { b.aac_bitrate() } else { sink.min(b.aac_bitrate()) };
            }
            CodecKind::Sbc => encoder.peer.sbc_bitpool = b.sbc_bitpool(),
            // Starts at its middle level and steps down from there under ABR
            CodecKind::AptxAdaptive => encoder.quality = Quality::Standard,
            _ => {}
        }
    }
    tracing::info!(
        "more headphones: {} ({})",
        kind.name(),
        match budget {
            Some(b) => format!("Auto, {b:?} budget"),
            None if chosen.is_some() => "chosen".into(),
            None => "Auto, no codec within the budget".into(),
        }
    );
    Ok((config, encoder, budget))
}

fn peer_params(host: &BtHost, remote: &RemoteCaps, kind: CodecKind, channels: u32, req: &StreamRequest) -> PeerParams {
    let (opus_frame_ms, opus_channels, opus_max_bitrate) = remote.opus_params(kind, channels);
    // The SET_CONFIGURATION took the same (configuration_with)
    let sbc = match kind {
        CodecKind::Sbc | CodecKind::SbcXq => {
            let (sbc, notes) = remote.sbc_params(kind, req.sbc_params(kind));
            for n in notes {
                tracing::warn!("{n}");
            }
            sbc
        }
        _ => Default::default(),
    };
    tracing::debug!(
        "peer: {} sbc bitpool {}..{} (wanted {}/{} xq), aac max {} bps, opus {opus_frame_ms} ms {opus_channels} ch max {opus_max_bitrate}, lhdc v5 limits {:?}",
        kind.name(),
        remote.sbc_min_bitpool(),
        remote.sbc_max_bitpool(),
        req.sbc_bitpool,
        req.sbcxq_bitpool,
        remote.aac_max_bitrate(),
        remote.lhdcv5_bitrate_limits()
    );
    // Developer mode: the encoder goes by the quality, not the sink's
    // maximum (LHDC V5's P7[5:4], AAC's bit rate, Opus 05's, the SBC
    // bitpool); the SET_CONFIGURATION still echoes the sink's (issue #237)
    let ignore_max = codec::dev::overrides().ignore_sink_max;
    let mut lhdcv5_bitrate_limits = remote.lhdcv5_bitrate_limits();
    let mut sbc_max_bitpool = remote.sbc_max_bitpool();
    let mut aac_max_bitrate = if kind == CodecKind::Aac { remote.aac_max_bitrate() } else { 0 };
    let mut opus_max_bitrate = opus_max_bitrate;
    if ignore_max {
        let listed = match kind {
            CodecKind::LhdcV5 => lhdcv5_bitrate_limits & 0x30 != 0,
            CodecKind::Sbc | CodecKind::SbcXq => sbc_max_bitpool >= 2,
            CodecKind::Aac => aac_max_bitrate != 0,
            CodecKind::Opus05 => opus_max_bitrate != 0,
            _ => false,
        };
        if listed {
            tracing::warn!("{}: ignoring the sink's maximum bit rate (developer mode)", kind.name());
        }
        lhdcv5_bitrate_limits &= !0x30;
        // Above every codec cap; the sink's minimum still applies
        if sbc_max_bitpool >= 2 {
            sbc_max_bitpool = u8::MAX;
        }
        aac_max_bitrate = 0;
        opus_max_bitrate = 0;
    }
    // As the SET_CONFIGURATION asked for it (configuration_with)
    let aptxad_source_timed = kind == CodecKind::AptxAdaptive && asks(req, kind, remote).aptxad_source_timed;
    let aptxad_link_clock = if aptxad_source_timed { piconet_clock(host) } else { None };
    PeerParams {
        lhdcv5_bitrate_limits,
        sbc_min_bitpool: remote.sbc_min_bitpool(),
        sbc_max_bitpool,
        sbc_bitpool: match kind {
            CodecKind::Sbc => req.sbc_bitpool,
            CodecKind::SbcXq => req.sbcxq_bitpool,
            _ => 0,
        },
        sbc,
        sbc_unlisted: remote.sbc_unlisted,
        opus_frame_ms,
        opus_channels,
        opus_max_bitrate,
        aac_max_bitrate,
        aptxad_source_timed,
        aptxad_link_clock,
        aptxad_r2: kind == CodecKind::AptxAdaptive && remote.aptxad_r2(),
        // As the SET_CONFIGURATION asked for it (configuration_with)
        lhdcv5_low_latency: kind == CodecKind::LhdcV5 && remote.lhdcv5_low_latency(asks(req, kind, remote)),
        // As the SET_CONFIGURATION has it (configuration_with)
        ssc_unlimited: kind == CodecKind::Ssc && remote.ssc_unlimited(),
    }
}

#[derive(Debug)]
enum ConfigFailure {
    /// No configuration of the codec for this capture
    Build(ConfigError),
    /// BTstack or the device refused it, or no answer
    Host(ConfigureError),
}

/// SET_CONFIGURATION of a `kind` stream; the media payload size
#[allow(clippy::too_many_arguments)]
fn configure_stream(
    host: &BtHost,
    remote: &RemoteCaps,
    kind: CodecKind,
    sample_rate: u32,
    channels: u32,
    bits: u8,
    asks: caps::Asks,
    sbc: codec::sbc::SbcParams,
) -> Result<(Configuration, u16), ConfigFailure> {
    let config =
        remote.configuration_with(kind, sample_rate, channels, bits, asks, sbc).map_err(ConfigFailure::Build)?;
    let mtu = host.configure(&config).map_err(ConfigFailure::Host)?;
    Ok((config, mtu))
}

/// SBC XQ refused by the device (one that lists dual channel but does not
/// take it): worth one more try with plain SBC when the codec was Auto or
/// codec fallback is on
fn sbc_xq_fallback(kind: CodecKind, failure: &ConfigFailure, requested: Option<CodecKind>, fallback: bool) -> bool {
    kind == CodecKind::SbcXq
        && matches!(failure, ConfigFailure::Host(ConfigureError::Refused | ConfigureError::NoAnswer))
        && (requested.is_none() || fallback)
}

/// aptX Adaptive configured source-timed and refused: the Bose QC Ultra
/// refuses it now and then (AVDTP error 0x81) and takes the same
/// configuration on the next connection; worth one more connection
fn source_timed_retry(kind: CodecKind, failure: &ConfigFailure, asks: caps::Asks) -> bool {
    kind == CodecKind::AptxAdaptive
        && matches!(failure, ConfigFailure::Host(ConfigureError::Refused))
        && asks.aptxad_source_timed
}

/// `remote` as the profile asks for it: `forced` usable, the codec chosen
/// on its card though the device does not offer it, and `unlisted`'s
/// settings not held to what the device lists (its card's "Show only
/// supported options" off; issue #86)
/// Outside developer mode (`req.developer_codecs` off) its codecs
/// ([`CodecKind::developer_only`], issue #86) are left out of the device's,
/// as if it did not offer them. Also the one of them requested, if any.
fn without_developer_codecs(req: &StreamRequest, remote: RemoteCaps) -> (RemoteCaps, Option<CodecKind>) {
    if req.developer_codecs {
        return (remote, None);
    }
    (remote.without_developer_codecs(), req.codec.filter(|k| k.developer_only()))
}

/// The choice with the reason for a codec of developer mode left out
/// (`blocked`): developer mode, not the device
fn developer_reason(
    chosen: Result<caps::Choice, Option<(CodecKind, Unavailable)>>,
    blocked: Option<CodecKind>,
) -> Result<caps::Choice, Option<(CodecKind, Unavailable)>> {
    let why = |r: Option<(CodecKind, Unavailable)>| match r {
        Some((k, _)) if Some(k) == blocked => Some((k, Unavailable::DeveloperMode)),
        r => r,
    };
    match chosen {
        Ok(c) => Ok(caps::Choice { replaced: why(c.replaced), ..c }),
        Err(e) => Err(why(e)),
    }
}

fn as_asked(remote: RemoteCaps, forced: Option<CodecKind>, unlisted: Option<CodecKind>) -> RemoteCaps {
    let remote = match forced.map(|k| (k, remote.forcing(k))) {
        Some((kind, Some(caps))) => {
            tracing::warn!("codec: forcing {}, which the device does not list", kind.name());
            caps
        }
        _ => remote,
    };
    match unlisted {
        Some(kind) => remote.unlisted(kind),
        None => remote,
    }
}

/// What the profile asks of the configuration of a `kind` stream
/// (configuration_with; peer_params takes the same)
fn asks(req: &StreamRequest, kind: CodecKind, remote: &RemoteCaps) -> caps::Asks {
    caps::Asks {
        // AAC with variable bit rate: enabled whenever ABR/VBR is requested and
        // the sink lists VBR (e.g., EAH-AZ80 / WH-1000XM4), including fallback.
        vbr: req.abr && kind == CodecKind::Aac && remote.aac_vbr(),
        // Issue #543: LHDC V5's card setting (P9[6] where the sink lists it)
        lhdcv5_low_latency: req.lhdcv5_low_latency && kind == CodecKind::LhdcV5,
        // aptX Adaptive's card setting: source-timed (the Bose QC Ultra).
        // Developer mode's: off, what the profile keeps is not used
        aptxad_source_timed: req.aptxad_source_timed && req.developer_codecs && kind == CodecKind::AptxAdaptive,
    }
}

/// SBC / SBC XQ adaptive bitpool: active when the profile asks for that codec
/// itself with ABR on, OR when smart fallback lands on `SBC-XQ` with an
/// explicitly configured anti-chop bitpool floor (`sbcxq_min_bitpool > 0`, e.g.
/// `33..38` / `432..492 kbps` for SBC-only speakers whose profile prefers `LDAC`).
/// Plain `SBC` fallback and unconfigured `sbcxq_min_bitpool == 0` profiles keep
/// their fixed bitpool.
fn sbc_abr(req: &StreamRequest, kind: CodecKind) -> bool {
    if kind == CodecKind::SbcXq && req.sbcxq_min_bitpool > 0 {
        return true;
    }
    req.abr && matches!(kind, CodecKind::Sbc | CodecKind::SbcXq) && req.codec == Some(kind)
}

/// The format Windows plays `source` in (the render device's), for matching
/// it (`DevOverrides::match_source`); None for the test tone or when it
/// cannot be read
fn source_mix(source: &SourceRequest) -> Option<audio_capture::MixFormat> {
    match source {
        SourceRequest::SystemLoopback | SourceRequest::Application { .. } => session_host::devices::mix_format(None),
        SourceRequest::VirtualDevice { id, .. }
        | SourceRequest::OutputDevice { id, .. }
        | SourceRequest::InputDevice { id, .. }
            if !id.is_empty() =>
        {
            session_host::devices::mix_format(Some(id))
        }
        _ => None,
    }
}

/// Clears what the TWS mixer shows of a classic stream's capture when the
/// stream ends ([`start_pipeline`] sets it)
struct TwsLive;

impl Drop for TwsLive {
    fn drop(&mut self) {
        crate::matrix_mix::set_live(crate::matrix_mix::Target::Tws, None);
    }
}

/// Starts the encode thread; ABR as the encoder runs it (and the TWS
/// matrix mixer when it is on)
#[allow(clippy::too_many_arguments)]
fn start_pipeline(
    encoder: Box<dyn Encoder>,
    format: Format,
    mask: u32,
    channels: u32,
    mtu: u16,
    sink: MediaSink,
    host: &BtHost,
    software_gain: Arc<std::sync::atomic::AtomicU32>,
) -> (Pipeline, CaptureInput) {
    // The queue guard takes the queue depth as ABR does
    let abr = encoder.abr_active() || encoder.queue_guard_active();
    let hold = codec::dev::overrides().encode_at_send;
    if hold {
        tracing::info!("encode at send time: audio waits unencoded while the send queue is backed up (developer mode)");
    }
    // The TWS matrix mixer (developer mode), when turned on: with two
    // outputs, for the source's channels as their count has them
    let mix = crate::matrix_mix::tws_for_stream(&crate::paths::config_dir());
    crate::matrix_mix::set_live(
        crate::matrix_mix::Target::Tws,
        mix.as_ref().map(|_| crate::matrix_mix::Live {
            channels: usize::from(format.channels),
            mask,
            rear: false,
            sub: ipc::AuracastSub::None,
        }),
    );
    Pipeline::start(
        PipelineConfig {
            encoder,
            input: input_format(format),
            channels,
            mtu,
            abr,
            buffer: BufferPreset::LowLatency,
            hold,
            // Volume 0, Windows' mute key under output mute, or user mute on an
            // independent virtual playback endpoint
            mute: Some(Box::new({
                let zero = host.volume_is_zero();
                move || zero() || crate::mute_output::key_silenced() || endpoint_muted_flag().load(Ordering::Acquire)
            })),
            media_eq: Some(crate::media_eq::handle()),
            crossfeed: Some(crate::crossfeed::handle()),
            // The profile's Swap L/R, as on LE Audio (one stream at a time)
            swap: Some(crate::le_channels::handle()),
            mix,
            channel_mask: mask,
            software_gain: Some(software_gain),
        },
        sink,
        host.stats().clone(),
    )
}

/// Flag set when the user mutes an independent virtual playback endpoint via
/// Windows taskbar / `VK_VOLUME_MUTE` (where `OutputMute` is off).
fn endpoint_muted_flag() -> &'static AtomicBool {
    static FLAG: AtomicBool = AtomicBool::new(false);
    &FLAG
}

/// The A2DP side of headset mode ([`crate::voice::A2dp`]): what the session
/// stops and starts around the voice link
struct A2dpSide<'a> {
    inner: &'a Inner,
    host: &'a BtHost,
    pipeline: &'a mut Option<Pipeline>,
    active: &'a mut ActiveSource,
    input: &'a SharedInput,
    input_format: &'a mut Format,
    input_mask: &'a mut u32,
    info: &'a mut StreamInfo,
    source: &'a SourceRequest,
    kind: CodecKind,
    encoder_config: &'a EncoderConfig,
    channels: u32,
    rate: u32,
}

impl crate::voice::A2dp for A2dpSide<'_> {
    fn suspend(&mut self) {
        self.active.stop();
        if let Some(p) = self.pipeline.take()
            && let Some(s) = p.stop()
        {
            self.host.return_media_sink(s);
        }
        self.host.stop_stream();
        tracing::debug!("voice: A2DP suspended");
    }

    fn resume(&mut self) -> Result<(), Msg> {
        if !self.host.start_stream() {
            tracing::warn!("voice: A2DP did not start again");
            return Err(Msg::new("error.stream_start"));
        }
        let opened = open_source(self.source, self.rate)?;
        let format = source_format(&opened, self.rate);
        let mask = source_mask(&opened);
        let Some(sink) = self.host.take_media_sink() else { return Err(Msg::new("error.encode_thread")) };
        let encoder = match codec::create(self.kind, self.encoder_config) {
            Ok(e) => e,
            Err(e) => {
                tracing::error!("encoder: {e}");
                self.host.return_media_sink(sink);
                return Err(Msg::new("error.encoder_init"));
            }
        };
        self.info.bitrate_kbps = encoder.bitrate_kbps();
        let (p, new_input) = start_pipeline(
            encoder,
            format,
            mask,
            self.channels,
            self.encoder_config.mtu,
            sink,
            self.host,
            self.inner.software_gain_handle(),
        );
        if let Ok(mut i) = self.input.input.lock() {
            *i = new_input;
        }
        *self.pipeline = Some(p);
        *self.input_mask = mask;
        if format != *self.input_format {
            tracing::debug!("voice: capture format {:?} -> {format:?}", *self.input_format);
            *self.input_format = format;
            self.info.source_channels = format.channels as u32;
            self.info.source_bits = (format.sample_format.bytes_per_sample() * 8) as u32;
        }
        let Some(active) = start_source(opened, self.source, self.rate, self.input) else {
            return Err(Msg::new("error.audio_capture_start"));
        };
        *self.active = active;
        self.info.source.waiting = self.active.waiting();
        self.inner.stream_info(self.info.clone());
        tracing::info!("voice: A2DP resumed ({} {} kbps)", self.kind.name(), self.info.bitrate_kbps);
        Ok(())
    }
}

/// Marks the stack as having carried a stream to the device when the
/// session ends (after any restart during it)
struct StreamedMark<'a>(&'a Inner, [u8; 6]);

/// Ends the AirPods control channel with the session
struct AppleMark<'a>(&'a Inner);

/// Resets active session volume & software gain when the session ends
struct VolumeSessionMark<'a>(&'a Inner);

impl Drop for VolumeSessionMark<'_> {
    fn drop(&mut self) {
        self.0.clear_stream_volume();
    }
}

impl Drop for AppleMark<'_> {
    fn drop(&mut self) {
        self.0.stop_apple();
    }
}

impl Drop for StreamedMark<'_> {
    fn drop(&mut self) {
        self.0.mark_streamed(self.1);
    }
}

/// The session thread. Returns when stopped or on an error (state reported).
/// A device that refused a codec it does not list but was taken as listed
/// ([`KnownCodecs::assumed`]) loses the mark and is connected again with
/// the codecs it lists: each round clears one mark, so this ends.
pub(crate) fn run(inner: &Arc<Inner>, req: StreamRequest) {
    let again = std::cell::Cell::new(false);
    loop {
        session(inner, req.clone(), &again);
        if !again.take() {
            break;
        }
        if inner.stop_requested() {
            inner.notify(StreamState::Idle, Msg::new("status.ready"));
            break;
        }
    }
}

/// How long a codec taken though not listed streams before it counts as one
/// the device plays ([`KnownCodecs::assumed`]). A sink may accept the
/// configuration and START yet play nothing: the user stops such a stream
/// soon, so a stop without an error does not count by itself.
const ASSUMED_AFTER: Duration = Duration::from_secs(30);

/// A codec asked for though not listed ([`KnownCodecs::assumed`]) that
/// waits to be recorded: once it has streamed [`ASSUMED_AFTER`] without a
/// break (a lost connection starts the count again)
#[derive(Debug)]
struct AssumedOnce {
    kind: Option<CodecKind>,
    since: Option<Instant>,
}

impl AssumedOnce {
    fn new(kind: Option<CodecKind>, now: Instant) -> Self {
        AssumedOnce { kind, since: Some(now) }
    }

    /// The codec to record, once
    fn tick(&mut self, streaming: bool, now: Instant) -> Option<CodecKind> {
        if !streaming {
            self.since = None;
            return None;
        }
        let since = *self.since.get_or_insert(now);
        if now.duration_since(since) < ASSUMED_AFTER {
            return None;
        }
        self.kind.take()
    }
}

/// Whether a failed configuration says the device does not take a codec
/// that was taken as listed (`taken`): only its refusal does. No answer in
/// time or a link that went down keeps the mark for the next connection.
fn assumed_refused(taken: bool, failure: &ConfigFailure) -> bool {
    taken && matches!(failure, ConfigFailure::Host(ConfigureError::Refused))
}

/// How long a new connection is tried after a maker's setting was written
/// ([`vendor::CodecSwitch`]): headphones may restart for it, and take a few
/// seconds before they accept one
const SWITCH_RECONNECT: Duration = Duration::from_secs(15);

/// The hint when `wanted` falls back on headphones whose maker's app may
/// hide it ([`vendor::app_hint`]): by the Device ID record only
fn app_hint_text(listed: Option<&[SdpRecord]>, wanted: CodecKind) -> Option<Msg> {
    let d = listed.and_then(bt_host::device_id)?;
    let app = vendor::app_hint(d, wanted)?;
    tracing::info!("codec fallback: {app}'s app may have {} turned off", wanted.name());
    Some(Msg::with("status.connected_fallback_app", &[&wanted.name(), &app]))
}

/// One connection of [`run`]; `again` set: connect anew
fn session(inner: &Arc<Inner>, req: StreamRequest, again: &std::cell::Cell<bool>) {
    let addr = bt_host::addr_str(&req.device);
    tracing::info!(
        "stream: device {addr} codec {} quality {:?} bit depth {} rate {} source {}",
        req.codec.map_or("auto", |c| c.name()),
        req.quality,
        req.bit_depth.map_or("auto".into(), |b| format!("{b}-bit")),
        req.sample_rate.map_or("device's".into(), |r| format!("{r} Hz")),
        req.source
    );
    tracing::debug!("stream: request {:?}", req.redacted());
    let stopped = || inner.stop_requested();
    let session_start = Instant::now();

    inner.notify(StreamState::Connecting, Msg::new("status.initializing_btstack"));
    let mut host = match inner.host_for_stream(req.device) {
        Ok(h) => h,
        Err(m) => {
            tracing::debug!("stream: no stack after {} ms: {}", session_start.elapsed().as_millis(), m.english());
            return inner.notify(StreamState::Error, m);
        }
    };
    tracing::debug!(
        "stream: stack ready in {} ms, media payload limit {}",
        session_start.elapsed().as_millis(),
        req.max_media_payload
    );
    host.set_media_payload_limit(req.max_media_payload);
    if stopped() {
        return inner.notify(StreamState::Idle, Msg::new("status.ready"));
    }

    // Media keys now, the device's remembered volume below
    host.set_media_keys(inner.media_keys());

    // Remembered headphone volume (or clean 76% default for newly seen / muted
    // devices), set as soon as AVRCP connects so headphones never stay stuck low.
    let saved_vol = inner.saved_volume(&addr).filter(|&v| v > 0);
    let initial_vol = saved_vol.unwrap_or(crate::service::DEFAULT_INITIAL_VOLUME);
    inner.begin_stream_volume(&addr, initial_vol);
    let _vol_guard = VolumeSessionMark(inner);
    let restore = Some(initial_vol);
    tracing::info!(
        "stream: initial AVRCP volume {initial_vol}/127 ({}%, {})",
        win_sys::volume_keys::level_to_percent(initial_vol),
        if saved_vol.is_some() { "remembered" } else { "default" }
    );
    host.set_restore_volume(restore);

    // ---- connect ----
    inner.notify(StreamState::Connecting, Msg::new("status.connecting_device"));
    let connect = |h: &BtHost| {
        let t = Instant::now();
        let r = h.connect_retrying(req.device, &stopped, &mut |attempt, attempts| {
            tracing::debug!("connect: retry {attempt}/{attempts} after {} ms", t.elapsed().as_millis());
            inner.notify(StreamState::Connecting, Msg::with("status.connecting_retry", &[&attempt, &attempts]));
        });
        match &r {
            Ok(_) => tracing::debug!("connect: {addr} connected in {} ms", t.elapsed().as_millis()),
            Err(f) => tracing::debug!(
                "connect: {addr} failed after {} ms: {f:?} (last failure {:?})",
                t.elapsed().as_millis(),
                h.last_connect_failure()
            ),
        }
        r
    };
    let mut result = connect(&host);
    if result.is_err() && !stopped() && host.last_connect_failure() == Some(ConnectFailure::Stalled) {
        tracing::debug!("connect: the stack stalled, restarting it and connecting again");
        // Not the device: the stack it went through stopped working
        inner.notify(StreamState::Connecting, Msg::new("status.initializing_btstack"));
        host = match inner.restart_host("the Bluetooth adapter stopped working", req.max_media_payload) {
            Ok(h) => h,
            Err(m) => return inner.notify(StreamState::Error, m),
        };
        if stopped() {
            return inner.notify(StreamState::Idle, Msg::new("status.ready"));
        }
        inner.notify(StreamState::Connecting, Msg::new("status.connecting_device"));
        result = connect(&host);
    }
    let mut remote = match result {
        Ok(caps) => caps,
        Err(_) if stopped() => return inner.notify(StreamState::Idle, Msg::new("status.ready")),
        Err(f) => return inner.notify(StreamState::Error, rom_or(&host, connect_error(Some(f)))),
    };
    // However the session ends, the next one starts on a new stack
    let _streamed = StreamedMark(inner, req.device);
    let connect_again = || {
        host.disconnect();
        for _ in 0..10 {
            if !stopped() {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        inner.notify(StreamState::Connecting, Msg::new("status.connecting_device"));
        connect(&host)
    };
    // Huawei earbuds that do not list LDAC: asked for, not for Auto, as the
    // mode stays set on them and trades connection stability for it. No LDAC
    // from it: earbuds that had it off get it back, and a connection after it.
    let mut records = Records::NotAsked;
    // Earbuds another vendor's protocol took are not AirPods
    let mut other_vendor = false;
    if req.codec == Some(CodecKind::Ldac)
        && !remote.has(CodecKind::Ldac)
        && remote.audio_sinks_in_use == 0
        && !stopped()
        && vendor_made(&host, &req, &mut records, vendor::HUAWEI)
    {
        other_vendor = true;
        inner.notify(StreamState::Connecting, Msg::with("status.asking_codec", &[&CodecKind::Ldac.name()]));
        if let Some(before) = vendor::huawei::ask_for_ldac(&host, req.device) {
            let mut result = connect_again();
            if before == 0
                && result.as_ref().is_ok_and(|caps| !caps.has(CodecKind::Ldac))
                && !stopped()
                && vendor::huawei::set_connection_first(&host, req.device)
            {
                result = connect_again();
            }
            remote = match result {
                Ok(caps) => caps,
                Err(_) if stopped() => return inner.notify(StreamState::Idle, Msg::new("status.ready")),
                Err(f) => return inner.notify(StreamState::Error, rom_or(&host, connect_error(Some(f)))),
            };
        }
    }
    // OPPO earbuds that cap LHDC V5: asked for Hi-Res when LHDC V5 streams,
    // chosen or by Auto, above the 400 kbps they may give anyway. They list
    // what it brought only on a new connection: one is made for it. Once per
    // earbuds, kept with what they offered: the next connections go by what
    // they list, until that record is cleared (issue #237).
    let mut hi_res_set = false;
    let lhdc_streams = match req.codec {
        Some(k) => k == CodecKind::LhdcV5,
        None => remote.best_in(&req.auto_order) == Some(CodecKind::LhdcV5),
    };
    let oppo_blocked = if !lhdc_streams {
        Some("LHDC V5 does not stream")
    } else if req.quality == Quality::Mobile {
        Some("quality is Low")
    } else if req.abr {
        Some("ABR is on")
    } else if remote.listed_max_bitrate(CodecKind::LhdcV5) == 0 {
        Some("they list no peak bit rate")
    } else if remote.audio_sinks_in_use > 0 {
        Some("another device streams to them")
    } else {
        None
    };
    let ask_again = vendor::option(vendor::OPPO, vendor::OPPO_EVERY_CONNECTION);
    let oppo_candidate = remote.has(CodecKind::LhdcV5) && (ask_again || !inner.hi_res_asked(&addr)) && !stopped();
    if oppo_candidate
        && let Some(why) = oppo_blocked
        && vendor_made(&host, &req, &mut records, vendor::OPPO)
    {
        other_vendor = true;
        tracing::info!("OPPO: Hi-Res not asked for: {why}");
    }
    if oppo_candidate && oppo_blocked.is_none() && vendor_made(&host, &req, &mut records, vendor::OPPO) {
        other_vendor = true;
        inner.notify(StreamState::Connecting, Msg::new("status.oppo_hi_res"));
        // Whether they kept the link or not, a new connection follows
        if let Some((before, _)) = vendor::oppo::ask_for_hi_res(&host, req.device) {
            inner.set_hi_res_asked(&addr);
            let listed = remote.listed_max_bitrate(CodecKind::LhdcV5);
            tracing::info!("OPPO: connecting again for Hi-Res");
            remote = match connect_again() {
                Ok(caps) => caps,
                Err(_) if stopped() => return inner.notify(StreamState::Idle, Msg::new("status.ready")),
                Err(f) => return inner.notify(StreamState::Error, rom_or(&host, connect_error(Some(f)))),
            };
            let now = remote.listed_max_bitrate(CodecKind::LhdcV5);
            if now != listed {
                tracing::info!("OPPO: LHDC V5's maximum went from {listed} to {now} bps with Hi-Res");
                hi_res_set = true;
            } else if before == 0 && !stopped() {
                // Nothing gained: earbuds that had it off get it back (a new
                // connection only when they end the link for it)
                tracing::info!("OPPO: Hi-Res changed nothing, setting it back off");
                if vendor::oppo::set_hi_res_off(&host, req.device) == Some(vendor::oppo::Taken::LinkClosed) {
                    remote = match connect_again() {
                        Ok(caps) => caps,
                        Err(_) if stopped() => return inner.notify(StreamState::Idle, Msg::new("status.ready")),
                        Err(f) => return inner.notify(StreamState::Error, rom_or(&host, connect_error(Some(f)))),
                    };
                }
            } else {
                tracing::info!("OPPO: Hi-Res changed nothing, it stays on as it was");
            }
        }
    }
    // vivo earbuds that advertise no LE Audio: game mode turned on, then
    // looked whether LE Audio shows (issue #814). Only with an adapter that
    // can stream LE Audio, and once per device: kept with its record, also
    // for a device found not to be vivo's (its SDP records, asked before the
    // stream for this, are not waited for again).
    let vivo_again = vendor::option(vendor::VIVO, vendor::VIVO_EVERY_CONNECTION);
    let vivo_candidate = host.le_ready()
        && host.le_iso_buffers().1 > 0
        && remote.audio_sinks_in_use == 0
        && (vivo_again || !inner.le_audio_asked(&addr))
        && !stopped();
    if vivo_candidate && !vendor_made(&host, &req, &mut records, vendor::VIVO) {
        if records.known() {
            inner.set_le_audio_asked(&addr);
        }
    } else if vivo_candidate {
        other_vendor = true;
        inner.notify(StreamState::Connecting, Msg::new("status.vivo_le_audio"));
        // Earbuds that do not answer are not asked again either
        inner.set_le_audio_asked(&addr);
        if let Some(looked) = vendor::vivo::look_for_le_audio(&host, req.device) {
            // Game mode set back off on the new connection, when the earbuds
            // ended the link before that: one more connection when they end
            // it for that write too
            let mut reconnect = looked.link_closed;
            let mut set_back = looked.set_back;
            while reconnect && !stopped() {
                tracing::info!("vivo: connecting again");
                remote = match connect_again() {
                    Ok(caps) => caps,
                    Err(_) if stopped() => return inner.notify(StreamState::Idle, Msg::new("status.ready")),
                    Err(f) => return inner.notify(StreamState::Error, rom_or(&host, connect_error(Some(f)))),
                };
                reconnect =
                    std::mem::take(&mut set_back) && vendor::vivo::set_game_off(&host, req.device).unwrap_or(false);
            }
        }
    }
    // A maker's setting that makes the headphones offer the codec asked for
    // (vendor::CodecSwitch), not for Auto: read, written when it is not as
    // wanted, then a new connection, tried for a while as headphones may
    // restart for the write. Still not offered: the setting goes back. A
    // codec it did not bring is not asked for again (switch_asked).
    let reconnect_after_switch = || {
        let until = Instant::now() + SWITCH_RECONNECT;
        loop {
            let r = connect_again();
            if r.is_ok() || stopped() || Instant::now() >= until {
                return r;
            }
            tracing::info!("vendor: no connection yet after the setting changed, trying again");
            for _ in 0..10 {
                if !stopped() {
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    };
    if let Some(wanted) = req.codec.filter(|&k| !remote.has(k))
        && remote.audio_sinks_in_use == 0
        && !stopped()
        && !inner.switch_asked(&addr, wanted)
        && !inner.assumed_codecs(&addr).contains(&wanted)
    {
        for v in vendor::VENDORS.iter() {
            let Some(switch) = v.switch.as_ref().filter(|s| s.codecs.contains(&wanted)) else { continue };
            if v.untested && !inner.developer() {
                tracing::info!(
                    "{}: its protocol is used only in developer mode (not tried with real headphones)",
                    v.name
                );
                continue;
            }
            if stopped() || !vendor_made(&host, &req, &mut records, v.id) {
                continue;
            }
            other_vendor = true;
            inner.notify(StreamState::Connecting, Msg::with("status.asking_codec", &[&wanted.name()]));
            match (switch.ask)(&host, req.device, wanted) {
                vendor::Asked::Written(before) => {
                    tracing::info!("{}: connecting again for {}", v.name, wanted.name());
                    let mut result = reconnect_after_switch();
                    if result.as_ref().is_ok_and(|caps| !caps.has(wanted)) && !stopped() {
                        tracing::info!("{}: {} still not offered, setting the headphones back", v.name, wanted.name());
                        inner.set_switch_asked(&addr, wanted);
                        if (switch.set_back)(&host, req.device, before) {
                            result = reconnect_after_switch();
                        }
                    }
                    remote = match result {
                        Ok(caps) => caps,
                        Err(_) if stopped() => return inner.notify(StreamState::Idle, Msg::new("status.ready")),
                        Err(f) => return inner.notify(StreamState::Error, rom_or(&host, connect_error(Some(f)))),
                    };
                }
                vendor::Asked::AlreadySet => {
                    tracing::info!("{}: the setting is as wanted already, {} still not offered", v.name, wanted.name());
                    inner.set_switch_asked(&addr, wanted);
                }
                vendor::Asked::Nothing => {}
            }
            break;
        }
    }
    inner.record_codecs(&addr, KnownCodecs::of(&remote));
    records = Records::Asking(inner.learn_services(host.clone(), req.device, records.take_known()));
    tracing::info!("device connected, choosing the codec");
    tracing::debug!(
        "codec: device offers [{}], best {:?}, audio sinks {} ({} in use), aptX Adaptive {}",
        codec_keys(&remote).join(", "),
        remote.best().map(CodecKind::name),
        remote.audio_sinks,
        remote.audio_sinks_in_use,
        remote.aptx_adaptive
    );
    tracing::trace!("codec: device capabilities {remote:?}");
    // What it streamed with before though it does not list it: logged
    // apart from what it lists (with_assumed)
    let assumed: Vec<CodecKind> = inner.assumed_codecs(&addr).into_iter().filter(|&k| !remote.has(k)).collect();
    remote = with_assumed(remote, &assumed);
    if stopped() {
        host.disconnect();
        return inner.notify(StreamState::Idle, Msg::new("status.ready"));
    }

    // ---- codec ----
    // A codec chosen on its card that the device did not offer: asked for
    // anyway, and no fallback (issue #86: without Auto-select the choice is
    // the user's; it stops with an error if the device refuses it)
    // Outside developer mode its codecs are neither asked for nor used: one
    // chosen falls back, under Auto-select or not (its card is not shown)
    let blocked;
    (remote, blocked) = without_developer_codecs(&req, remote);
    if let Some(k) = blocked {
        tracing::info!("codec: {} is used only in developer mode", k.name());
    }
    let forced = req.codec.filter(|&k| blocked.is_none() && req.codec_forced && k.available() && !remote.has(k));
    let fallback = req.codec_fallback && (!req.codec_forced || blocked.is_some());
    remote = as_asked(remote, forced, None);
    if !req.auto_order.is_default() {
        tracing::info!("codec: the device's order set by the user: {}", req.auto_order.names());
    }
    let chosen = caps::choose_in(&remote, req.codec, fallback, &req.auto_order);
    let choice = match developer_reason(chosen, blocked) {
        Ok(c) => c,
        Err(why) => {
            tracing::debug!(
                "codec: no codec for request {:?} (fallback {}): {why:?}",
                req.codec.map(CodecKind::name),
                fallback
            );
            host.disconnect();
            let msg = match why {
                None => Msg::new("error.no_compatible_codec"),
                Some((codec, Unavailable::SepInUse { .. })) => {
                    Msg::codec_stop("error.codec_sep_in_use", codec, CodecStopKind::InUse)
                }
                Some((codec, Unavailable::AdaptiveOnly)) => {
                    Msg::codec_stop("error.codec_adaptive_only", codec, CodecStopKind::Unsupported)
                }
                Some((codec, Unavailable::NotSupported)) => {
                    Msg::codec_stop("error.codec_not_supported", codec, CodecStopKind::Unsupported)
                }
                Some((codec, Unavailable::DeveloperMode)) => Msg::with("error.codec_developer_only", &[&codec.name()]),
            };
            return inner.notify(StreamState::Error, msg);
        }
    };
    let mut kind = choice.kind;
    let mut replaced = choice.replaced;
    if let Some((wanted, why)) = &replaced {
        tracing::warn!("codec fallback: {} not available ({why:?}), using {}", wanted.name(), kind.name());
    }
    tracing::info!("codec selected: {}", kind.name());
    // The codec chosen with its card's "Show only supported options" off:
    // its settings go by what BlueCaster has, not by what the device lists
    // (never under Auto-select, which keeps to what streams)
    let mut unlisted = (req.unlisted_options && req.codec == Some(kind)).then_some(kind);
    // What the device lists, to tell later whether the switch matters
    // ([`Inner::unlisted_keeps`])
    let mut listed_remote = remote.clone();
    if unlisted.is_some() {
        tracing::warn!("codec: {} settings beyond what the device lists (the user's choice)", kind.name());
        remote = as_asked(remote, None, unlisted);
    }
    // Developer mode: Auto-select with the picked codec's own settings
    let own = req.codec_values.iter().find(|(k, _)| *k == kind).map(|(_, v)| v.clone());
    let req = match own.filter(|_| req.codec.is_none() && codec::dev::overrides().auto_codec_settings) {
        Some(v) => {
            tracing::info!("codec: {} with its own settings under Auto-select (developer mode): {v:?}", kind.name());
            // A copy: the connect closure keeps the request borrowed
            let mut r = req.clone();
            v.apply_to(&mut r);
            r
        }
        None => req.clone(),
    };
    tracing::debug!(
        "codec: requested {:?} (fallback {}), chose {} ({})",
        req.codec.map(CodecKind::name),
        fallback,
        kind.name(),
        if req.codec.is_none() {
            "auto: best the device offers"
        } else if replaced.is_some() {
            "fallback"
        } else {
            "as requested"
        }
    );

    // ---- audio source ----
    inner.notify(StreamState::Connecting, Msg::new("status.initializing_audio"));
    // The rate on Auto (the profile's 0, Auto-select too): 48 kHz, each
    // codec's picker below going to the best the device lists without it
    // (44.1 kHz, say). Not the highest it lists nor the Windows mix rate
    // (issue #86: 96 kHz brought latency and trouble with no audible gain,
    // and Windows mixes at 48 kHz); 96 kHz when chosen. WASAPI resamples.
    // Developer mode: Auto follows the captured output's format instead, as
    // near as the rates the device lists for the codec go
    let mix = (codec::dev::overrides().match_source && (req.sample_rate.is_none() || req.bit_depth.is_none()))
        .then(|| source_mix(&req.source))
        .flatten();
    let matched = mix.map(|m| remote.match_sample_rate(kind, m.rate));
    if let (Some(m), Some(r)) = (mix, matched) {
        tracing::info!(
            "codec: matching the source (developer mode): {} Hz, {}-bit; {r} Hz of {:?} listed",
            m.rate,
            m.bits,
            remote.listed_sample_rates(kind)
        );
    }
    let mut preferred = req.sample_rate.or(matched).unwrap_or(AUTO_SAMPLE_RATE);
    tracing::debug!(
        "capture rate: {preferred} Hz preferred ({})",
        if req.sample_rate.is_some() {
            "profile"
        } else if mix.is_some() {
            "the source's"
        } else {
            "Auto"
        }
    );
    if preferred > kind.max_sample_rate() {
        tracing::info!(
            "limiting the capture rate from {preferred} to {} Hz for {}",
            kind.max_sample_rate(),
            kind.name()
        );
        preferred = kind.max_sample_rate();
    }
    // aptX family, AAC: 44.1 / 48 kHz as the sink lists them; LHDC V5, LDAC:
    // their rates;
    // Opus, Opus 05: 48 kHz only; aptX Adaptive: 48 kHz, 96 kHz when the
    // profile asks for it (HQ, an R2 sink that lists it); SSC: 44.1 / 48 /
    // 96 kHz as the sink lists its modes. WASAPI resamples to the requested
    // rate.
    let picked = picked_rate(&remote, kind, preferred, req.quality);
    if picked != preferred {
        tracing::info!("{}: capturing at {picked} Hz instead of {preferred} Hz (supported rate)", kind.name());
        preferred = picked;
    }

    // Pause currently playing media ONCE cleanly *before* switching Windows'
    // default playback endpoint to `<Headphone> (BlueCaster Hi-Fi)` or starting
    // WASAPI loopback capture, so zero live PCM ever enters the headphone audio
    // path on connect. Skipped on intentional in-session codec switches (same
    // headphone MAC) and in dry-run / emulator tests.
    let mut connect_auto_paused = false;
    let should_connect_auto_pause = inner.connect_auto_pause_enabled() && !inner.same_device_handover();
    if should_connect_auto_pause {
        let pause_res = win_sys::media_keys::pause_if_playing_and_wait(Duration::from_millis(400));
        connect_auto_paused = pause_res.paused_active();
        inner.record_connect_pause_outcome(connect_auto_paused);
        tracing::info!("stream: pre-route connect auto-pause -> {pause_res:?}");
    }

    let mut default_guard = DefaultDeviceGuard::none();
    // Restored while the headphones are off: switched again when they are back
    let mut switch_default_again = false;
    default_guard.follow_for_headphone(&req.source, Some(&req.device_name));
    // A virtual device that cannot be opened (another app may hold it), or
    // an output device that is gone: this session sends what Windows plays,
    // the profile stays as it is; the source line shows it, the status
    // stays a plain Connected (issue #86)
    let mut source = req.source.clone();
    let opened = match open_source(&source, preferred) {
        Ok(o) => o,
        Err(m) => {
            let stand_in = loopback_may_replace(&source).then(|| {
                tracing::warn!("audio source: {source} cannot be opened, capturing System Loopback instead");
                default_guard.follow(&SourceRequest::SystemLoopback);
                open_source(&SourceRequest::SystemLoopback, preferred).ok()
            });
            let Some(o) = stand_in.flatten() else {
                host.disconnect();
                return inner.notify(StreamState::Error, m);
            };
            source = SourceRequest::SystemLoopback;
            o
        }
    };
    let format = source_format(&opened, preferred);
    let mask = source_mask(&opened);
    let channels = (format.channels as u32).min(2);
    tracing::info!(
        "capture: {} Hz, {} channel(s), {:?} -> {channels} channel(s)",
        format.sample_rate,
        format.channels,
        format.sample_format
    );

    // LDAC, aptX HD and LHDC V5 carry 24-bit unless the profile says 16
    // (LHDC V5 only when the sink has 24-bit); aptX Adaptive always; SSC by
    // its mode (96 kHz 24-bit, 44.1 kHz 16-bit, 48 kHz either)
    let source_16bit = req.bit_depth.is_none() && mix.is_some_and(|m| m.bits <= 16);
    let bits: u8 = match (kind, req.bit_depth) {
        (CodecKind::AptxAdaptive, _) => 24,
        (CodecKind::Ssc, depth) => remote.ssc_bits(format.sample_rate, depth == Some(16) || source_16bit),
        (_, Some(16)) => 16,
        // Matching a 16-bit source (developer mode)
        _ if source_16bit => 16,
        (CodecKind::Ldac | CodecKind::AptxHd, _) => 24,
        (CodecKind::LhdcV5, _) if remote.lhdcv5_24bit() => 24,
        _ => 16,
    };

    let asks = asks(&req, kind, &remote);
    let vbr = asks.vbr;
    tracing::debug!(
        "codec: {bits}-bit (profile {:?}), aac vbr {vbr} (abr {}, device vbr {})",
        req.bit_depth,
        req.abr,
        remote.aac_vbr()
    );

    // ---- stream configuration ----
    let t = Instant::now();
    let mut configured =
        configure_stream(&host, &remote, kind, format.sample_rate, channels, bits, asks, req.sbc_params(kind));
    if let Err(failure) = &configured {
        tracing::debug!("configure: {} failed after {} ms: {failure:?}", kind.name(), t.elapsed().as_millis());
    }
    if let Err(failure) = &configured
        && !stopped()
        && forced.is_none()
        && sbc_xq_fallback(kind, failure, req.codec, fallback)
    {
        // The sink lists dual channel but refuses it. BTstack's A2DP setup
        // of this connection ends with the refusal: connect again and take
        // plain SBC (SBC XQ is a dual-channel SBC: same rates, channels and
        // bits)
        tracing::warn!("SBC XQ: the device refused its configuration ({failure:?}), connecting again for SBC");
        host.disconnect();
        inner.notify(StreamState::Connecting, Msg::new("status.connecting_device"));
        remote = match connect(&host) {
            Ok(caps) => caps,
            Err(_) if stopped() => return inner.notify(StreamState::Idle, Msg::new("status.ready")),
            Err(f) => return inner.notify(StreamState::Error, rom_or(&host, connect_error(Some(f)))),
        };
        listed_remote = remote.clone();
        kind = CodecKind::Sbc;
        unlisted = None;
        if req.codec.is_some() && replaced.is_none() {
            replaced = Some((CodecKind::SbcXq, Unavailable::NotSupported));
        }
        configured =
            configure_stream(&host, &remote, kind, format.sample_rate, channels, bits, asks, req.sbc_params(kind));
        if let Err(failure) = &configured {
            tracing::debug!("configure: SBC after SBC XQ failed: {failure:?}");
        }
    }
    if let Err(failure) = &configured
        && !stopped()
        && source_timed_retry(kind, failure, asks)
    {
        // As above, the refusal ends BTstack's A2DP setup of this
        // connection: connect again for the same configuration
        tracing::warn!("aptX Adaptive: the device refused the source-timed configuration, connecting again");
        host.disconnect();
        inner.notify(StreamState::Connecting, Msg::new("status.connecting_device"));
        let caps = match connect(&host) {
            Ok(caps) => caps,
            Err(_) if stopped() => return inner.notify(StreamState::Idle, Msg::new("status.ready")),
            Err(f) => return inner.notify(StreamState::Error, rom_or(&host, connect_error(Some(f)))),
        };
        let caps = with_assumed(caps, &assumed);
        listed_remote = as_asked(caps.clone(), forced, None);
        remote = as_asked(caps, forced, unlisted);
        configured =
            configure_stream(&host, &remote, kind, format.sample_rate, channels, bits, asks, req.sbc_params(kind));
        if let Err(failure) = &configured {
            tracing::debug!("configure: aptX Adaptive after the refusal failed: {failure:?}");
        }
    }
    let (mut config, mtu) = match configured {
        Ok(c) => {
            tracing::debug!("configure: {:?} in {} ms, media payload {}", c.0, t.elapsed().as_millis(), c.1);
            c
        }
        Err(e) => {
            if let ConfigFailure::Build(e) = &e {
                tracing::error!("{e}");
            }
            host.disconnect();
            // A codec it does not list, taken as listed, that it refused: it
            // is no longer, and the next connection goes by what the device
            // lists. No answer or a lost link says nothing of the codec.
            let taken = assumed.contains(&kind);
            if assumed_refused(taken, &e) && !stopped() && inner.set_assumed(&addr, kind, false) {
                tracing::warn!(
                    "codec: the device refused {}, which it does not list; connecting again with the codecs it lists",
                    kind.name()
                );
                again.set(true);
                return inner.notify(StreamState::Connecting, Msg::new("status.connecting_device"));
            }
            // What the user chose beyond what the device lists: say so, and
            // how to get sound back (issue #86)
            let msg = if forced.is_some() || taken {
                Msg::codec_stop("error.codec_unsupported_refused", kind, CodecStopKind::Unsupported)
            } else if unlisted.is_some() {
                Msg::codec_stop("error.codec_unlisted_refused", kind, CodecStopKind::SettingsUnsupported)
            } else if matches!(e, ConfigFailure::Host(ConfigureError::Refused)) {
                // The device (or BTstack) refused a codec it lists
                Msg::codec_stop("error.codec_configure", kind, CodecStopKind::Refused)
            } else {
                Msg::new("error.codec_configure")
            };
            return if stopped() {
                inner.notify(StreamState::Idle, Msg::new("status.ready"))
            } else {
                inner.notify(StreamState::Error, rom_or(&host, msg))
            };
        }
    };
    let kind = kind;
    // Whether "Show only options it supports" on or off sets up this very
    // stream: then turning it gives no reconnect (issue #86)
    let keeps = |on: bool| {
        let u = (on && req.codec == Some(kind)).then_some(kind);
        as_asked(listed_remote.clone(), None, u)
            .configuration_with(kind, format.sample_rate, channels, bits, asks, req.sbc_params(kind))
            .is_ok_and(|c| c == config)
    };
    inner.set_unlisted_keeps([keeps(false), keeps(true)]);
    // Not offered by headphones whose maker's app may hide it: where to turn
    // it on, in place of the plain reason
    let app_hint = match &replaced {
        Some((wanted, Unavailable::NotSupported)) if !stopped() => {
            app_hint_text(records.get(&host, req.device), *wanted)
        }
        _ => None,
    };
    let fallback_text = replaced.as_ref().map(|(wanted, why)| {
        let key = match why {
            Unavailable::SepInUse { .. } => "status.connected_fallback_in_use",
            Unavailable::DeveloperMode => "status.connected_fallback_developer",
            _ => "status.connected_fallback",
        };
        app_hint.clone().unwrap_or_else(|| Msg::with(key, &[&wanted.name(), &kind.name()]))
    });
    // The qualities each codec offers (issue #86): one it does not (a
    // profile saved before) is High, the codec's highest bit rate
    let quality = req.quality.for_codec(kind);
    if quality != req.quality {
        tracing::info!("{}: quality {:?} is not one of its own, using {quality:?}", kind.name(), req.quality);
    }
    let hid_coex = inner.hid_links_up() || inner.settings.lock().unwrap_or_else(|e| e.into_inner()).hid_host();
    let link_2dh5_only = host.stats().link().remote_features.is_some_and(|f| !f.edr_3m());
    let mtu = effective_media_mtu(kind, mtu, link_2dh5_only);
    let coex_2dh5_abr = kind == CodecKind::Ldac && req.abr && hid_coex && link_2dh5_only;
    host.stats().coex_2dh5_hid.store(coex_2dh5_abr, std::sync::atomic::Ordering::Release);
    if kind == CodecKind::Ldac && hid_coex && link_2dh5_only {
        if req.abr {
            tracing::info!(
                "coexistence: 2-DH5 sink + BLE HID active — LDAC smart ABR + instant HID 660k headroom enabled"
            );
        } else {
            tracing::info!(
                "coexistence: 2-DH5 sink + BLE HID active — fixed LDAC {:?} requested (LE 2M PHY + {} ms queue budget active)",
                quality,
                COEX_QUEUE_MAX_WAIT_MS
            );
        }
    }
    let mut encoder_config = EncoderConfig {
        sample_rate: format.sample_rate,
        channels,
        quality,
        mtu,
        bits_per_sample: bits,
        // For AAC: variable bit rate, where the sink lists it
        abr: req.abr
            && (matches!(kind, CodecKind::Ldac | CodecKind::LhdcV5 | CodecKind::AptxAdaptive | CodecKind::Ssc)
                || (kind == CodecKind::Aac && vbr))
            || sbc_abr(&req, kind),
        peer: peer_params(&host, &remote, kind, channels, &req),
    };
    // What the encoder goes by: `req` with the bitpools chosen during the stream
    let mut encoder_req = req.clone();
    tracing::debug!("encoder config: {encoder_config:?}");
    let encoder = match codec::create(kind, &encoder_config) {
        Ok(e) => e,
        Err(e) => {
            tracing::error!("encoder: {e}");
            host.disconnect();
            return inner.notify(StreamState::Error, Msg::new("error.encoder_init"));
        }
    };
    let bitrate = encoder.bitrate_kbps();
    let bitrate_capped = encoder.bitrate_capped();
    // ABR as the encoder runs it (LDAC keeps a fixed quality when its ABR
    // module fails to start)
    let abr = encoder.abr_active() || vbr;
    tracing::info!("encoder ready: {} {bitrate} kbps, mtu {mtu}, {bits}-bit, ABR {abr}", kind.name());

    if !host.start_stream() {
        tracing::debug!("stream: start failed (stop requested {})", stopped());
        host.disconnect();
        return if stopped() {
            inner.notify(StreamState::Idle, Msg::new("status.ready"))
        } else {
            inner.notify(StreamState::Error, rom_or(&host, Msg::new("error.stream_start")))
        };
    }

    // Final pre-streaming safety check right before notifying Streaming and
    // opening WASAPI capture: if a player started or resumed mid-handshake,
    // pause it cleanly once before any PCM frame can reach the encoder.
    if should_connect_auto_pause && !connect_auto_paused && win_sys::media_keys::any_session_playing() == Some(true) {
        let pause_res = win_sys::media_keys::pause_if_playing_and_wait(Duration::from_millis(250));
        if pause_res.paused_active() {
            connect_auto_paused = true;
            inner.record_connect_pause_outcome(true);
            tracing::info!("stream: pre-capture safety auto-pause -> {pause_res:?}");
        }
    }

    tracing::debug!("stream: started {} ms after the request", session_start.elapsed().as_millis());
    // Asked for though not listed: taken as listed from now on (Home's list,
    // Auto) once it has played for a while, not on START
    let mut assumed_once = AssumedOnce::new(forced.filter(|&k| k == kind), Instant::now());
    inner.notify(StreamState::Streaming, fallback_text.clone().unwrap_or_else(|| Msg::new("status.connected")));
    let mut info = StreamInfo {
        codec: kind.name().into(),
        bitrate_kbps: bitrate,
        sample_rate: format.sample_rate,
        channels,
        bits: bits as u32,
        source_sample_rate: format.sample_rate,
        source_channels: format.channels as u32,
        source_bits: (format.sample_format.bytes_per_sample() * 8) as u32,
        requested_codec: replaced.as_ref().map(|(w, _)| w.name().to_string()),
        requested_in_use: matches!(replaced, Some((_, Unavailable::SepInUse { .. }))),
        abr,
        bitrate_capped,
        hi_res_set,
        low_latency: encoder_config.peer.lhdcv5_low_latency,
        source: source.info(),
        details: Some(Box::new(codec_details(kind, &config, &remote, &*encoder, mtu, format.sample_rate))),
    };
    inner.save_device(&addr, &req.device_name);

    // ---- pipeline and capture ----
    let Some(sink) = host.take_media_sink() else {
        host.disconnect();
        return inner.notify(StreamState::Error, Msg::new("error.encode_thread"));
    };
    // The TWS mixer in developer mode only; what it shows of the capture
    // goes when the stream does
    crate::matrix_mix::set_developer(inner.developer());
    let _tws_live = TwsLive;
    let (pipeline, input) =
        start_pipeline(encoder, format, mask, channels, mtu, sink, &host, inner.software_gain_handle());
    // When active media was auto-paused for this fresh headphone connect, gate
    // the first 350 ms of loopback capture to exact digital silence so any
    // residual Windows Audio Engine / VB-CABLE mixer tail cannot produce an
    // audible blip on the newly connected headphones.
    let post_pause_silence_until = connect_auto_paused.then(|| Instant::now() + Duration::from_millis(350));
    let input = SharedInput::new(input, post_pause_silence_until);
    let Some(mut active) = start_source(opened, &source, preferred, &input) else {
        if let Some(s) = pipeline.stop() {
            host.return_media_sink(s);
        }
        host.disconnect();
        return inner.notify(StreamState::Error, Msg::new("error.audio_capture_start"));
    };
    info.source.waiting = active.waiting();
    inner.stream_info(info.clone());

    // AirPods: each bud's battery and noise control over their own channel,
    // for as long as the session streams (after a reconnect anew). Developer
    // mode only until it was tried with real AirPods (issue #595).
    // AirPods list only SBC and AAC. Other earbuds are not checked for it,
    // unless developer mode says always.
    let maybe_airpods = !other_vendor && !lists_codec_airpods_lack(&remote);
    let airpods = !stopped()
        && inner.developer()
        && (maybe_airpods || vendor::mode(vendor::APPLE) == vendor::Mode::Always)
        && vendor_made(&host, &req, &mut records, vendor::APPLE);
    let _airpods = airpods.then(|| {
        inner.start_apple(host.clone(), req.device);
        AppleMark(inner)
    });

    endpoint_muted_flag().store(false, Ordering::Release);
    inner.set_virtual_endpoint_mode(matches!(source, SourceRequest::VirtualDevice { auto_switch: true, .. }));
    let vol_wake = {
        let weak = Arc::downgrade(inner);
        Arc::new(move || {
            if let Some(i) = weak.upgrade() {
                i.wake_tick();
            }
        })
    };
    let mut volume_choice = crate::volume_sync::EndpointChoice::for_stream(&req.volume_sync, &source);
    let mut volume =
        volume_choice.clone().map(|c| crate::volume_sync::VolumeSyncer::new_with_wake(c, vol_wake.clone()));
    let mut output_mute = OutputMute::new_with_wake(vol_wake.clone());
    output_mute.tick(req.mutes_output(&source));
    let mut last_key_silenced = crate::mute_output::key_silenced();
    // Transparent -0.265 dBFS pre-mixer shared-mode headroom on our virtual
    // headphone endpoint only (prevents Windows CAudioLimiter peak distortion;
    // bypassed automatically during WASAPI Exclusive Mode; restored on drop).
    let mut limiter_guard = SharedLimiterGuard::new(&source);
    let mut limiter_ticks = 0u32;
    limiter_guard.tick(matches!(&active, ActiveSource::Capture(dev) if dev.on_recording_side));
    if let SourceRequest::VirtualDevice { id, .. } = &source
        && !id.is_empty()
    {
        let h = audio_capture::audio_hygiene_audit(Some(id));
        tracing::info!(
            "audio hygiene: 24b/48k_stereo={:?}, exclusive_allow={:?}, exclusive_prio={:?}, sysfx_off={:?}, ducking_off={}, mono_off={}, vb_sr={:?}, vb_lat={:?}",
            h.virtual_24bit_48khz_stereo,
            h.virtual_exclusive_allowed,
            h.virtual_exclusive_priority,
            h.virtual_sysfx_disabled,
            h.communications_ducking_disabled,
            h.mono_audio_disabled,
            h.vb_cable_sr,
            h.vb_cable_latency_samples
        );
    }

    // A reconnect builds the configuration anew from what the device lists
    // then (v1 read its capabilities again)
    let rebuild = |r: &RemoteCaps| match as_asked(with_assumed(r.clone(), &assumed), forced, unlisted)
        .configuration_with(kind, format.sample_rate, channels, bits, asks, req.sbc_params(kind))
    {
        Ok(c) => Some(c),
        Err(e) => {
            tracing::warn!("reconnect: {e}");
            None
        }
    };

    // ---- streaming ----
    // Hold an execution power request while streaming so Windows idle/USB power
    // management cannot throttle high-bitrate LDAC/AAC transfers; released on stop.
    let _streaming_power = win_sys::qos::StreamingPowerGuard::acquire("BlueCaster Hi-Fi high-bitrate audio streaming");
    let mut pipeline = Some(pipeline);
    // What the session captures: the request's until another source is chosen
    let mut current_source = source;
    let mut app_ticks = 0u32;
    // What the capture delivers now: a device opened again may come back
    // with other channels or samples (the rate is the stream's, converted
    // by Windows)
    let mut input_format = format;
    let mut input_mask = mask;
    let mut reopen_ticks = 0u32;
    let mut side_ticks = 0u32;
    let mut lost_for_good = false;
    let mut discontinuities = DiscontinuityLog::default();
    set_queue_max_wait_coex(host.stats(), &encoder_config.peer, hid_coex);
    let mut health = StreamHealth::start(host.stats().clone(), format.sample_rate, active.health());
    let mut resync = crate::loss_resync::LossResync::from_env();
    if resync.pct() > 0 {
        tracing::info!(
            "stream: restarts after losing {}% of the audio over 10 s, once the link is clean",
            resync.pct()
        );
    } else {
        tracing::info!("stream: restart after heavy loss off (BLUECASTER_RESYNC_LOSS_PCT=0)");
    }
    // Headset mode (developer mode): the voice link instead of A2DP
    let mut headset = crate::voice::HeadsetMode::new(req.headset_mic, req.mic_output.clone(), req.voice_codec)
        .with_waker({
            let inner = Arc::downgrade(inner);
            crate::voice::Waker::new(move || {
                if let Some(i) = inner.upgrade() {
                    i.wake_tick();
                }
            })
        });
    headset.offer_codecs(&host);
    // A hearing aid for the other ear (bimodal, a proof of concept): it
    // joins on its own thread and hears this stream's capture
    let beside = match req.asha {
        Some(AshaRequest::Beside { aid, delay_ms, volume }) => {
            Some(crate::asha::Beside::start(host.clone(), aid, delay_ms, volume, inner.asha_wanted()))
        }
        _ => None,
    };
    // More headphones (developer mode): those added play beside this stream,
    // each on its own connection, fed from this capture. Not set up unless
    // its tool is on in developer mode or one was added (the command line).
    let _more_headphones = (inner.multi_output() || inner.multi_out.allowed())
        .then(|| inner.multi_out.attach(host.clone(), &req, kind, format, inner.event_sender()));
    // What the status says of the hearing aid (None: to be said), and
    // until when another status of this stream stays before it
    let mut shown_beside = None;
    let mut beside_after = Instant::now();
    while !stopped() {
        let tick_wait = volume
            .as_ref()
            .and_then(|v| v.next_tick_in(Instant::now()))
            .unwrap_or(Duration::from_millis(200))
            .min(Duration::from_millis(200));
        inner.wait_tick(tick_wait);
        if stopped() {
            break;
        }
        // The status tells whether the hearing aid plays too. Only while
        // this stream itself plays: a lost connection has its own status,
        // and "Reconnected" stays for a moment before it is said again.
        if let Some(b) = &beside
            && inner.state() == StreamState::Streaming
            && Instant::now() >= beside_after
        {
            let now = b.state();
            if shown_beside != Some(now) {
                shown_beside = Some(now);
                inner.notify(StreamState::Streaming, Msg::new(now.status_key()));
            }
        }
        let mutes_out = req.mutes_output(&current_source);
        if let Some(v) = volume.as_mut() {
            if let Some(app_mute) = inner.take_endpoint_mute_push() {
                let _ = v.set_endpoint_muted(app_mute);
            }
            if let Some(app_lvl) = inner.take_app_volume_push() {
                v.push_from_app(app_lvl, &*host);
            } else {
                v.tick(true, &*host);
            }
            let ep_muted = v.muted_by_user(mutes_out);
            endpoint_muted_flag().store(ep_muted, Ordering::Release);
            if inner.set_endpoint_muted_state(ep_muted) {
                let lvl =
                    if ep_muted { 0 } else { host.remote_volume().unwrap_or(crate::service::DEFAULT_INITIAL_VOLUME) };
                inner.send_event(crate::ServiceEvent::Volume(lvl));
            }
        }
        if let Some(k) = assumed_once.tick(inner.state() == StreamState::Streaming, Instant::now()) {
            inner.set_assumed(&addr, k, true);
        }
        output_mute.tick(mutes_out);
        limiter_ticks = limiter_ticks.wrapping_add(1);
        if limiter_ticks.is_multiple_of(5) {
            let exclusive_side = matches!(&active, ActiveSource::Capture(dev) if dev.on_recording_side);
            limiter_guard.tick(exclusive_side);
        }
        inner.sync_remote_volume(&addr, host.remote_volume());
        let silenced = crate::mute_output::key_silenced();
        if silenced != last_key_silenced {
            last_key_silenced = silenced;
            let lvl = if silenced { 0 } else { host.remote_volume().unwrap_or(crate::service::DEFAULT_INITIAL_VOLUME) };
            inner.send_event(crate::ServiceEvent::Volume(lvl));
        }

        // Another source chosen: only the capture changes, the encoder (at
        // the same rate) and the link go on. A source that cannot start ends
        // the session as it would at its start.
        if headset.active()
            && let Some(next) = inner.take_source_change()
        {
            // The voice link's uplink captures it; A2DP takes it on resuming
            tracing::info!("audio source: {current_source} -> {next} (headset mode)");
            default_guard.follow(&next);
            headset.change_source(&next);
            let choice = crate::volume_sync::EndpointChoice::for_stream(&req.volume_sync, &next);
            if choice != volume_choice {
                if let Some(mut v) = volume.take() {
                    v.stop();
                }
                volume = choice.clone().map(|c| crate::volume_sync::VolumeSyncer::new_with_wake(c, vol_wake.clone()));
                volume_choice = choice;
            }
            info.source = next.info();
            inner.stream_info(info.clone());
            current_source = next;
        } else if let Some(next) = inner.take_source_change() {
            tracing::info!("audio source: {current_source} -> {next}");
            // Stopped first: a driver's endpoints may not capture side by side
            active.stop();
            default_guard.follow(&next);
            limiter_guard.follow(&next);
            let opened = match open_source(&next, format.sample_rate) {
                Ok(o) => o,
                Err(m) => {
                    inner.notify(StreamState::Error, m);
                    lost_for_good = true;
                    break;
                }
            };
            let new_format = source_format(&opened, format.sample_rate);
            let new_mask = source_mask(&opened);
            if source_changed((input_format, input_mask), (new_format, new_mask)) {
                tracing::debug!(
                    "audio source: format {input_format:?} (mask 0x{input_mask:x}) -> {new_format:?} (mask 0x{new_mask:x}), starting the pipeline anew"
                );
                input_format = new_format;
                input_mask = new_mask;
                info.source_channels = new_format.channels as u32;
                info.source_bits = (new_format.sample_format.bytes_per_sample() * 8) as u32;
                let renewed = restart_pipeline(
                    &mut pipeline,
                    kind,
                    &encoder_config,
                    (input_format, input_mask),
                    channels,
                    &input,
                    &host,
                    inner.software_gain_handle(),
                );
                if let Err(m) = renewed {
                    inner.notify(StreamState::Error, m);
                    lost_for_good = true;
                    break;
                }
            }
            let Some(started) = start_source(opened, &next, format.sample_rate, &input) else {
                inner.notify(StreamState::Error, Msg::new("error.audio_capture_start"));
                lost_for_good = true;
                break;
            };
            active = started;
            reopen_ticks = 0;
            let choice = crate::volume_sync::EndpointChoice::for_stream(&req.volume_sync, &next);
            if choice != volume_choice {
                if let Some(mut v) = volume.take() {
                    v.stop();
                }
                volume = choice.clone().map(|c| crate::volume_sync::VolumeSyncer::new_with_wake(c, vol_wake.clone()));
                volume_choice = choice;
            }
            info.source = next.info();
            info.source.waiting = active.waiting();
            inner.stream_info(info.clone());
            current_source = next;
        }

        // Other bitpools chosen: the link allows the whole range, so only
        // the encoder changes (issue #86: the slider is heard as it moves)
        if headset.active()
            && let Some(b) = inner.take_bitpool_change()
        {
            // Taken by the encoder A2DP resumes with
            encoder_req.set_bitpools(b);
            encoder_config.peer = peer_params(&host, &remote, kind, channels, &encoder_req);
        } else if let Some(b) = inner.take_bitpool_change() {
            encoder_req.set_bitpools(b);
            encoder_config.peer = peer_params(&host, &remote, kind, channels, &encoder_req);
            let sink = pipeline.take().and_then(Pipeline::stop);
            let Some(sink) = sink else {
                inner.notify(StreamState::Error, Msg::new("error.encode_thread"));
                lost_for_good = true;
                break;
            };
            let encoder = match codec::create(kind, &encoder_config) {
                Ok(e) => e,
                Err(e) => {
                    tracing::error!("encoder: {e}");
                    host.return_media_sink(sink);
                    inner.notify(StreamState::Error, Msg::new("error.encoder_init"));
                    lost_for_good = true;
                    break;
                }
            };
            tracing::info!("{}: bitpool changed, now {} kbps", kind.name(), encoder.bitrate_kbps());
            info.bitrate_kbps = encoder.bitrate_kbps();
            info.details = Some(Box::new(codec_details(
                kind,
                &config,
                &remote,
                &*encoder,
                encoder_config.mtu,
                format.sample_rate,
            )));
            let (p, new_input) = start_pipeline(
                encoder,
                input_format,
                input_mask,
                channels,
                encoder_config.mtu,
                sink,
                &host,
                inner.software_gain_handle(),
            );
            if let Ok(mut i) = input.input.lock() {
                *i = new_input;
            }
            pipeline = Some(p);
            inner.stream_info(info.clone());
        }

        // Application capture follows the app: it may quit and start again
        // (A2DP's capture: stopped while the voice link runs)
        if let ActiveSource::App(app) = &mut active
            && !headset.active()
        {
            if app.exited() {
                tracing::info!("{} exited, waiting for it to start again", app.exe);
                app.detach();
            }
            app_ticks += 1;
            if app.running.is_none() && app_ticks.is_multiple_of(5) {
                app.attach(&input);
            }
        }
        // Device capture that Windows ended (device removed, disabled, its
        // format changed or taken in exclusive mode) is opened again: at
        // once, every second for ten tries, then every ten seconds (every
        // second while another app holds it exclusively). While a cable's
        // recording side stands in for a device held exclusively, the device
        // itself is tried every second.
        if let ActiveSource::Capture(dev) = &mut active
            && !headset.active()
        {
            if dev.ended() {
                let why = dev.running.as_ref().and_then(Running::end_reason);
                tracing::warn!("audio capture ended ({why:?}), opening the device again");
                dev.detach();
                reopen_ticks = 0;
            }
            let mut next = None;
            if dev.running.is_none() {
                reopen_ticks += 1;
                // Held exclusively: back within a second of the app letting go
                let every = if reopen_ticks <= 50 || dev.held { 5 } else { 50 };
                if reopen_ticks % every == 1 {
                    next = dev.reopen();
                }
            } else if dev.on_recording_side {
                side_ticks += 1;
                if side_ticks.is_multiple_of(5) {
                    next = dev.device_free();
                }
            }
            if let Some(capture) = next {
                // The recording side stops before the device starts again
                dev.detach();
                let new_format = capture.format();
                let new_mask = capture.channel_mask();
                if source_changed((input_format, input_mask), (new_format, new_mask)) {
                    tracing::info!(
                        "audio capture: format {} Hz {} ch {:?} (mask 0x{input_mask:x}) -> {} Hz {} ch {:?} (mask 0x{new_mask:x}), starting the pipeline anew",
                        input_format.sample_rate,
                        input_format.channels,
                        input_format.sample_format,
                        new_format.sample_rate,
                        new_format.channels,
                        new_format.sample_format
                    );
                    input_format = new_format;
                    input_mask = new_mask;
                    info.source_channels = new_format.channels as u32;
                    info.source_bits = (new_format.sample_format.bytes_per_sample() * 8) as u32;
                    let renewed = restart_pipeline(
                        &mut pipeline,
                        kind,
                        &encoder_config,
                        (input_format, input_mask),
                        channels,
                        &input,
                        &host,
                        inner.software_gain_handle(),
                    );
                    if let Err(m) = renewed {
                        inner.notify(StreamState::Error, m);
                        lost_for_good = true;
                        break;
                    }
                    inner.stream_info(info.clone());
                }
                dev.start(capture, &input);
            }
        }
        if active.waiting() != info.source.waiting {
            info.source.waiting = active.waiting();
            inner.stream_info(info.clone());
        }
        discontinuities.tick(active.running().map_or(0, Running::discontinuities));
        health.tick(|| active.health());

        // Sleep, or an adapter that stopped working, leaves a stack that
        // reports no disconnect: it is started anew and the device connected
        // again on it
        let lost = host.check_disconnected();
        let check = check_link(lost, host.stalled(), inner.power.stale(), inner.power.suspending());
        if check == LinkCheck::Fine {
            let mut side = A2dpSide {
                inner,
                host: &host,
                pipeline: &mut pipeline,
                active: &mut active,
                input: &input,
                input_format: &mut input_format,
                input_mask: &mut input_mask,
                info: &mut info,
                source: &current_source,
                kind,
                encoder_config: &encoder_config,
                channels,
                rate: format.sample_rate,
            };
            if let Err(m) = headset.tick(inner, &host, &current_source, &mut side) {
                inner.notify(StreamState::Error, m);
                lost_for_good = true;
                break;
            }
            if !headset.active() {
                let stats = host.stats();
                let drops = stats.queue_drops.load(std::sync::atomic::Ordering::Relaxed);
                let lost = drops + stats.controller_flushes.load(std::sync::atomic::Ordering::Relaxed);
                let made = drops + stats.packets_sent.load(std::sync::atomic::Ordering::Relaxed);
                if inner.take_resync_request() {
                    resync_stream(&host, "asked for by hand");
                } else if let Some(share) = resync.tick(Instant::now(), lost, made) {
                    resync_stream(&host, &format!("the link is clean again after losing {share}% of the audio"));
                }
            }
        } else if headset.link_lost(inner) {
            // A2DP's capture again, for the pipeline the reconnect starts
            match open_source(&current_source, format.sample_rate) {
                Ok(opened) => {
                    input_format = source_format(&opened, format.sample_rate);
                    input_mask = source_mask(&opened);
                    if let Some(a) = start_source(opened, &current_source, format.sample_rate, &input) {
                        active = a;
                    }
                }
                Err(m) => tracing::warn!("voice: the capture does not open again: {}", m.english()),
            }
        }
        if needs_auto_reconnect(check) && !inner.auto_reconnect() {
            tracing::info!("link check {check:?}: reconnecting is off, the session ends");
            if check == LinkCheck::SleepThrough {
                if let Some(p) = pipeline.take() {
                    let _ = p.stop();
                }
                inner.shutdown_host_for_sleep();
            }
            // Not connected again by a Bluetooth restart either
            inner.waiting_for_device();
            inner.done_waiting_for_device(false);
            inner.notify(StreamState::Idle, Msg::new("status.device_off"));
            lost_for_good = true;
            break;
        }
        // Headphones turned back on: connecting to them is no failure
        let mut back_on = false;
        let mut restart_why = match check {
            LinkCheck::Fine => continue,
            LinkCheck::Reconnect if device_turned_off(inner, &host) => {
                // As Windows and Android: the headphones went off, nothing
                // to retry; when they are back on they connect to the PC
                // and the stream resumes
                if !wait_after_device_off(
                    inner,
                    &host,
                    req.device,
                    &mut pipeline,
                    &mut active,
                    &mut volume,
                    &mut default_guard,
                    &mut switch_default_again,
                    &mut output_mute,
                ) {
                    lost_for_good = true;
                    break;
                }
                back_on = true;
                None
            }
            LinkCheck::Reconnect => {
                tracing::warn!("connection lost, reconnecting");
                None
            }
            LinkCheck::Restart(RESUMED) => {
                tracing::info!("{RESUMED}, reconnecting");
                Some(RESUMED)
            }
            LinkCheck::Restart(why) => {
                tracing::warn!("{why}, reconnecting");
                Some(why)
            }
            LinkCheck::SleepThrough => {
                inner.notify(StreamState::Reconnecting, Msg::new("status.connection_lost"));
                let Some(why) = sleep_through(inner, &mut pipeline) else { break };
                tracing::info!("{why}, reconnecting");
                Some(why)
            }
        };
        tracing::debug!("reconnect: link check {check:?}, restart reason {restart_why:?}");
        let (mut lost_state, lost_msg) = if back_on {
            (StreamState::Connecting, "status.device_back")
        } else {
            (StreamState::Reconnecting, "status.connection_lost")
        };
        inner.notify(lost_state, Msg::new(lost_msg));
        let reconnect_start = Instant::now();

        let mut reconnected = None;
        let mut codec_gone = false;
        let mut fresh_stack = false;
        let mut attempt = 0u32;
        let mut restarted = false;
        loop {
            if stopped() {
                break;
            }
            // Sleep that comes while reconnecting: no attempt is spent on it
            if inner.power.suspending() {
                let Some(why) = sleep_through(inner, &mut pipeline) else { break };
                tracing::info!("{why}, reconnecting");
                restart_why = Some(why);
            }
            restarted |= restart_why.is_some();
            let attempts = reconnect_attempts(restarted, back_on);
            if attempt >= attempts {
                break;
            }
            attempt += 1;
            inner.notify(lost_state, Msg::with("status.reconnect_attempt", &[&attempt, &attempts]));
            let wait = reconnect_wait(attempt, restarted, back_on);
            tracing::debug!("reconnect: attempt {attempt}/{attempts} in {} ms", wait.as_millis());
            // Out of range for a while: nothing is captured or encoded
            // meanwhile, and Windows plays through its own device
            let away = wait > RECONNECT_WAIT;
            if away {
                if let Some(p) = pipeline.take() {
                    tracing::info!("the headphones do not answer: trying again for a while, less often");
                    if let Some(s) = p.stop() {
                        host.return_media_sink(s);
                    }
                }
                play_through_windows(
                    &mut active,
                    &mut volume,
                    &mut default_guard,
                    &mut switch_default_again,
                    &mut output_mute,
                );
                // Only a link that comes up from here on counts
                host.link_came_up();
            }
            // React to a stop (or a late device-off HCI disconnect) within the wait
            let until = Instant::now() + wait;
            while Instant::now() < until && !stopped() {
                if should_wait_for_late_device_off(back_on, restart_why, host.lost_to_the_device()) {
                    break;
                }
                if away {
                    if !inner.auto_reconnect() || inner.power.suspending() {
                        break;
                    }
                    match host.link_came_up() {
                        // Back in range and connected by themselves
                        Some(a) if a == req.device => break,
                        Some(a) if is_saved(inner, a) => inner.other_device_back(a),
                        _ => {}
                    }
                }
                inner.wait_tick(Duration::from_millis(100));
            }
            if stopped() {
                break;
            }
            if away && !inner.auto_reconnect() {
                tracing::info!("reconnecting was turned off: the headphones are not tried again");
                break;
            }
            if should_wait_for_late_device_off(back_on, restart_why, host.lost_to_the_device()) {
                if !wait_after_device_off(
                    inner,
                    &host,
                    req.device,
                    &mut pipeline,
                    &mut active,
                    &mut volume,
                    &mut default_guard,
                    &mut switch_default_again,
                    &mut output_mute,
                ) {
                    lost_for_good = true;
                    break;
                }
                back_on = true;
                lost_state = StreamState::Connecting;
                inner.notify(lost_state, Msg::new("status.device_back"));
                attempt = 0;
                continue;
            }
            if inner.power.suspending() {
                tracing::debug!("reconnect: going to sleep during the wait, attempt {attempt} not counted");
                // Went to sleep in the wait: the next round sleeps through
                attempt -= 1;
                continue;
            }
            if restart_why.is_none() {
                if inner.power.stale() {
                    restart_why = Some(RESUMED);
                } else if host.stalled() {
                    restart_why = Some(ADAPTER_STOPPED);
                }
            }
            if let Some(why) = restart_why.take() {
                tracing::debug!("reconnect: attempt {attempt} restarts the stack: {why}");
                // The pipeline's media sink belongs to the old stack
                if let Some(p) = pipeline.take() {
                    let _ = p.stop();
                }
                let t = Instant::now();
                match inner.restart_host(why, req.max_media_payload) {
                    Ok(h) => {
                        tracing::debug!("reconnect: new stack in {} ms", t.elapsed().as_millis());
                        host = h;
                        fresh_stack = true;
                    }
                    Err(_) if inner.power.suspending() => {
                        tracing::debug!(
                            "reconnect: stack restart failed going to sleep, attempt {attempt} not counted"
                        );
                        // The adapter went away for sleep meanwhile
                        attempt -= 1;
                        continue;
                    }
                    Err(m) => {
                        tracing::debug!(
                            "reconnect: stack restart failed after {} ms: {}",
                            t.elapsed().as_millis(),
                            m.english()
                        );
                        tracing::warn!("reconnect attempt {attempt} failed (no Bluetooth adapter)");
                        restart_why = Some("the last restart failed");
                        continue;
                    }
                }
                host.set_restore_volume(inner.saved_volume(&addr));
                host.set_media_keys(inner.media_keys());
                if stopped() {
                    break;
                }
            }
            // A new stack knows neither the device nor the stream: connect
            // and configure in full
            let t = Instant::now();
            let result = if fresh_stack {
                match host.connect(req.device) {
                    Ok(caps) => host.configure_and_start(caps, &config, &rebuild),
                    Err(f) => {
                        tracing::debug!("reconnect: connect on the new stack failed: {f:?}");
                        Err(ReconnectError::Failed)
                    }
                }
            } else {
                host.reconnect(&rebuild)
            };
            tracing::debug!(
                "reconnect: attempt {attempt} ({}) took {} ms: {:?}",
                if fresh_stack { "new stack" } else { "same stack" },
                t.elapsed().as_millis(),
                result.as_ref().map(|r| r.mtu)
            );
            match result {
                Ok(r) => {
                    tracing::info!("reconnected on attempt {attempt}");
                    tracing::debug!(
                        "reconnect: back after {} ms, config {:?}",
                        reconnect_start.elapsed().as_millis(),
                        r.config
                    );
                    reconnected = Some(r);
                    break;
                }
                Err(ReconnectError::CodecGone) => {
                    tracing::debug!("reconnect: the device no longer offers {}", kind.name());
                    codec_gone = true;
                    break;
                }
                Err(ReconnectError::Failed) => {}
            }
            if inner.power.suspending() {
                tracing::info!("reconnect attempt {attempt} ended by sleep, not counted");
                attempt -= 1;
                continue;
            }
            tracing::warn!("reconnect attempt {attempt} failed");
        }
        let Some(mut r) = reconnected else {
            tracing::debug!(
                "reconnect: gave up after {attempt} attempt(s), {} ms (stopped {}, codec gone {codec_gone}, restart pending {restart_why:?})",
                reconnect_start.elapsed().as_millis(),
                stopped()
            );
            if !stopped() {
                if codec_gone {
                    inner.notify(
                        StreamState::Error,
                        Msg::codec_stop("error.codec_not_supported", kind, CodecStopKind::Unsupported),
                    );
                } else if restart_why.is_none() {
                    // The adapter works, the headphones never answered: off
                    // or out of range, not an error of BlueCaster
                    inner.notify(StreamState::Idle, Msg::new("status.device_unreachable"));
                } else {
                    inner.notify(StreamState::Error, Msg::new("error.reconnect_failed"));
                }
                lost_for_good = true;
            }
            break;
        };
        r.remote = as_asked(with_assumed(r.remote, &assumed), forced, unlisted);
        let reconnect_2dh5_only = host.stats().link().remote_features.is_some_and(|f| !f.edr_3m());
        let reconnect_mtu = effective_media_mtu(kind, r.mtu, reconnect_2dh5_only);
        // The encoder follows the new stream: its MTU and the device's
        // settings (e.g. its SBC bitpool range) may have changed
        let new_config = EncoderConfig {
            mtu: reconnect_mtu,
            peer: peer_params(&host, &r.remote, kind, channels, &encoder_req),
            ..encoder_config
        };
        if reconnect_mtu != encoder_config.mtu {
            tracing::info!("reconnect: media payload size {} -> {}", encoder_config.mtu, reconnect_mtu);
        }
        // A source-timed stream starts anew in any case: its encoder takes
        // the new link's piconet clock reading
        let changed = new_config != encoder_config || new_config.peer.aptxad_source_timed;
        tracing::debug!(
            "reconnect: encoder config changed {changed}, pipeline {}",
            if pipeline.is_some() && !changed { "reset" } else { "started anew" }
        );
        encoder_config = new_config;
        if r.config != config {
            // Set up from what the device lists now: the switch restarts
            inner.set_unlisted_keeps([false; 2]);
        }
        config = r.config;
        // Resume with the same encoder when nothing changed; otherwise, and
        // on a new stack (its media sink is new), with a new pipeline
        if let Some(p) = pipeline.as_ref()
            && !changed
        {
            p.reset();
            // The Idle while the headphones were off cleared the stream
            // info (the UI's, the connected balloon's): the same again
            if back_on {
                inner.stream_info(info.clone());
            }
        } else {
            let sink = match pipeline.take() {
                Some(p) => p.stop(),
                None => host.take_media_sink(),
            };
            let Some(sink) = sink else {
                inner.notify(StreamState::Error, Msg::new("error.encode_thread"));
                lost_for_good = true;
                break;
            };
            let encoder = match codec::create(kind, &encoder_config) {
                Ok(e) => e,
                Err(e) => {
                    tracing::error!("encoder: {e}");
                    host.return_media_sink(sink);
                    inner.notify(StreamState::Error, Msg::new("error.encoder_init"));
                    lost_for_good = true;
                    break;
                }
            };
            if changed {
                tracing::info!(
                    "encoder set up again: {} {} kbps, mtu {}, ABR {}",
                    kind.name(),
                    encoder.bitrate_kbps(),
                    reconnect_mtu,
                    encoder.abr_active()
                );
            }
            info.bitrate_kbps = encoder.bitrate_kbps();
            info.bitrate_capped = encoder.bitrate_capped();
            info.abr = encoder.abr_active() || vbr;
            info.low_latency = encoder_config.peer.lhdcv5_low_latency;
            set_queue_max_wait_coex(host.stats(), &encoder_config.peer, hid_coex);
            info.details =
                Some(Box::new(codec_details(kind, &config, &r.remote, &*encoder, reconnect_mtu, format.sample_rate)));
            let (p, new_input) = start_pipeline(
                encoder,
                input_format,
                input_mask,
                channels,
                reconnect_mtu,
                sink,
                &host,
                inner.software_gain_handle(),
            );
            if let Ok(mut i) = input.input.lock() {
                *i = new_input;
            }
            pipeline = Some(p);
            inner.stream_info(info.clone());
        }
        if switch_default_again && let Some((id, name)) = current_source.default_switch_device() {
            default_guard = DefaultDeviceGuard::switch_to_for_headphone(id, name, Some(&req.device_name));
            switch_default_again = false;
        }
        headset.reconnected(inner);
        inner.notify(StreamState::Streaming, Msg::new("status.reconnected"));
        // The hearing aid's state after it
        shown_beside = None;
        beside_after = Instant::now() + BESIDE_STATUS_HOLD;
        // The control channel went with the connection
        if airpods {
            inner.start_apple(host.clone(), req.device);
        }
    }

    // ---- cleanup: producer first, then the encode thread, then the stream ----
    tracing::info!("streaming stopped, cleaning up");
    tracing::debug!(
        "stream: ended after {} s (stop requested {}, lost for good {lost_for_good})",
        session_start.elapsed().as_secs(),
        stopped()
    );
    if let Some(b) = beside {
        b.stop();
    }
    headset.end(inner, &host);
    health.finish(active.health());
    active.stop();
    if let Some(p) = pipeline.take()
        && let Some(s) = p.stop()
    {
        host.return_media_sink(s);
    }
    if let Some(mut v) = volume.take() {
        v.stop();
    }
    host.stop_stream();
    host.disconnect();
    host.set_restore_volume(None);
    drop(output_mute);
    drop(default_guard);
    if !lost_for_good {
        inner.notify(StreamState::Idle, Msg::new("status.ready"));
    } else if !inner.auto_reconnect() {
        // A stack left running would accept the headphones when they are
        // turned on, which they may mean for a phone
        inner.shutdown_host();
    } else {
        // Nothing follows on this link
        host.drop_acl_link(crate::service::LINK_RELEASE_WAIT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn airpods_only_for_sbc_and_aac_devices() {
        let sep = Some(codec::caps::RemoteSep { seid: 1 });
        let airpods = RemoteCaps { sbc: sep, aac: sep, ..Default::default() };
        assert!(!lists_codec_airpods_lack(&airpods));
        assert!(lists_codec_airpods_lack(&RemoteCaps { lhdcv5: sep, ..airpods.clone() }));
        assert!(lists_codec_airpods_lack(&RemoteCaps { ldac: sep, ..airpods.clone() }));
        assert!(lists_codec_airpods_lack(&RemoteCaps { aptx: sep, ..airpods }));
    }

    #[test]
    fn sbc_abr_only_for_a_profile_of_that_codec() {
        let req = |codec: &str, abr: bool| {
            crate::profiles::Profile {
                device_address: "AA:BB:CC:DD:EE:FF".into(),
                codec: codec.into(),
                abr,
                ..Default::default()
            }
            .to_request(1023)
            .unwrap()
        };
        assert!(sbc_abr(&req("sbc", true), CodecKind::Sbc));
        assert!(sbc_abr(&req("sbcxq", true), CodecKind::SbcXq));
        // ABR off, or another codec asked for (Auto, a fallback from LDAC)
        assert!(!sbc_abr(&req("sbc", false), CodecKind::Sbc));
        assert!(!sbc_abr(&req("auto", true), CodecKind::Sbc));
        assert!(!sbc_abr(&req("ldac", true), CodecKind::Sbc));
        assert!(!sbc_abr(&req("sbcxq", true), CodecKind::Sbc));
        assert!(!sbc_abr(&req("faststream", true), CodecKind::FastStream));
    }

    #[test]
    fn only_a_stopped_adapter_recovers_with_reconnecting_off() {
        assert!(needs_auto_reconnect(LinkCheck::Reconnect));
        assert!(needs_auto_reconnect(LinkCheck::SleepThrough));
        assert!(needs_auto_reconnect(LinkCheck::Restart(RESUMED)));
        assert!(!needs_auto_reconnect(LinkCheck::Restart(ADAPTER_STOPPED)));
        assert!(!needs_auto_reconnect(LinkCheck::Fine));
    }

    #[test]
    fn headphones_out_of_range_are_tried_again_less_often() {
        // A lost link: three pages 3 s apart, then the slow ones
        let attempts = reconnect_attempts(false, false);
        assert_eq!(attempts, 13);
        let waits: Vec<u64> = (1..=attempts).map(|a| reconnect_wait(a, false, false).as_secs()).collect();
        assert_eq!(waits, [3, 3, 3, 15, 30, 60, 60, 60, 60, 60, 60, 60, 60]);
        // Bounded: under ten minutes of waiting
        assert!(waits.iter().sum::<u64>() < 600);
        // Headphones turned back on, and a new stack: quick attempts only
        assert_eq!(reconnect_attempts(false, true), LINK_LOSS_ATTEMPTS);
        assert_eq!(reconnect_attempts(true, false), RESTART_ATTEMPTS);
        assert!((1..=20).all(|a| reconnect_wait(a, false, true) == RECONNECT_WAIT));
        assert!((1..=20).all(|a| reconnect_wait(a, true, false) == RECONNECT_WAIT));
    }

    #[test]
    fn late_device_off_only_transitions_before_back_on_or_restart() {
        assert!(should_wait_for_late_device_off(false, None, true));
        assert!(!should_wait_for_late_device_off(false, None, false));
        assert!(!should_wait_for_late_device_off(true, None, true));
        assert!(!should_wait_for_late_device_off(false, Some(RESUMED), true));
    }

    #[test]
    fn a_working_link_is_left_alone() {
        assert_eq!(check_link(false, false, false, false), LinkCheck::Fine);
    }

    #[test]
    fn failures_while_awake_reconnect_or_restart() {
        assert_eq!(check_link(true, false, false, false), LinkCheck::Reconnect);
        assert_eq!(check_link(false, true, false, false), LinkCheck::Restart(ADAPTER_STOPPED));
        assert_eq!(check_link(true, true, false, false), LinkCheck::Restart(ADAPTER_STOPPED));
    }

    #[test]
    fn after_resume_the_stack_is_restarted() {
        assert_eq!(check_link(false, false, true, false), LinkCheck::Restart(RESUMED));
        assert_eq!(check_link(true, true, true, false), LinkCheck::Restart(RESUMED));
    }

    #[test]
    fn going_to_sleep_sleeps_through_a_lost_adapter_or_link() {
        // The hardware log of 2026-10-17: transfers cancelled after the
        // going-to-sleep notification
        assert_eq!(check_link(false, true, false, true), LinkCheck::SleepThrough);
        assert_eq!(check_link(true, false, false, true), LinkCheck::SleepThrough);
        assert_eq!(check_link(true, true, false, true), LinkCheck::SleepThrough);
        // A stack still stale from an earlier sleep is not restarted now
        assert_eq!(check_link(false, true, true, true), LinkCheck::SleepThrough);
    }

    #[test]
    fn sources_as_the_ui_shows_them() {
        assert_eq!(SourceRequest::TestTone.info(), SourceInfo { kind: "tone", name: String::new(), waiting: false });
        let app = SourceRequest::Application { exe: "Spotify.exe".into() }.info();
        assert_eq!((app.kind, app.name.as_str()), ("app", "Spotify.exe"));
        let dev = SourceRequest::VirtualDevice { id: "{x}".into(), name: "CABLE".into(), auto_switch: true }.info();
        assert_eq!((dev.kind, dev.name.as_str()), ("virtual", "CABLE"));
        assert_eq!(SourceRequest::SystemLoopback.info().kind, "loopback");
    }

    #[test]
    fn codec_keys_of_a_device() {
        let mut remote = caps::RemoteCaps::default();
        assert!(codec_keys(&remote).is_empty());
        remote.add_sbc(1);
        remote.add_aac(2);
        let keys = codec_keys(&remote);
        assert!(keys.contains(&"sbc".to_string()) && keys.contains(&"aac".to_string()));
        assert_eq!(keys.len(), 2);
    }

    #[test]
    fn a_codec_streamed_with_before_is_taken_as_listed() {
        // Sony WF-1000XM6 in their LE Audio mode: SBC and AAC listed, LDAC
        // taken on the SBC endpoint
        let mut remote = caps::RemoteCaps::default();
        remote.add_sbc(1);
        remote.add_aac(2);
        assert!(!remote.has(CodecKind::Ldac));
        let taken = with_assumed(remote.clone(), &[CodecKind::Ldac]);
        assert!(taken.has(CodecKind::Ldac) && taken.has(CodecKind::Aac));
        // One it lists stays as listed
        assert_eq!(with_assumed(remote.clone(), &[CodecKind::Aac]), remote);
        assert_eq!(with_assumed(remote.clone(), &[]), remote);
    }

    #[test]
    fn only_a_refusal_clears_the_mark_of_a_codec_taken_as_listed() {
        let refused = ConfigFailure::Host(ConfigureError::Refused);
        assert!(assumed_refused(true, &refused));
        // A codec the device lists has no mark to clear
        assert!(!assumed_refused(false, &refused));
        // No answer, a link that went down: nothing learned about the codec
        assert!(!assumed_refused(true, &ConfigFailure::Host(ConfigureError::NoAnswer)));
        assert!(!assumed_refused(true, &ConfigFailure::Host(ConfigureError::NotConnected)));
    }

    #[test]
    fn only_an_unlisted_codec_of_a_known_device_is_marked() {
        // Never connected: nothing known, nothing marked
        let mut c = KnownCodecs::default();
        assert!(!c.set_assumed(CodecKind::Ldac, true));
        assert!(c.assumed.is_empty());
        c.keys = vec!["sbc".into(), "aac".into()];
        // SBC is every device's, AAC it lists
        assert!(!c.set_assumed(CodecKind::Sbc, true));
        assert!(!c.set_assumed(CodecKind::Aac, true));
        assert!(c.set_assumed(CodecKind::Ldac, true));
        assert!(!c.set_assumed(CodecKind::Ldac, true));
        assert_eq!(c.assumed, ["ldac"]);
        assert_eq!(c.assumed_unlisted(), ["ldac"]);
        // Listed again: the mark stays stored, not offered as one to switch
        c.keys.push("ldac".into());
        assert!(c.assumed_unlisted().is_empty());
        assert!(!c.set_assumed(CodecKind::Ldac, false));
        assert_eq!(c.assumed, ["ldac"]);
        c.keys.pop();
        assert!(c.set_assumed(CodecKind::Ldac, false));
        assert!(c.assumed.is_empty());
    }

    #[test]
    fn a_codec_is_taken_as_listed_once_it_has_played_for_a_while() {
        let t0 = Instant::now();
        let mut once = AssumedOnce::new(Some(CodecKind::Ldac), t0);
        assert_eq!(once.tick(true, t0 + Duration::from_secs(5)), None);
        // A lost connection starts the count again
        assert_eq!(once.tick(false, t0 + Duration::from_secs(20)), None);
        assert_eq!(once.tick(true, t0 + Duration::from_secs(25)), None);
        assert_eq!(once.tick(true, t0 + Duration::from_secs(40)), None);
        assert_eq!(once.tick(true, t0 + Duration::from_secs(55)), Some(CodecKind::Ldac));
        // Once
        assert_eq!(once.tick(true, t0 + Duration::from_secs(90)), None);
        // Nothing asked for beyond the list: nothing to record
        let mut none = AssumedOnce::new(None, t0);
        assert_eq!(none.tick(true, t0 + Duration::from_secs(90)), None);
    }

    #[test]
    fn going_to_sleep_keeps_a_working_stream() {
        assert_eq!(check_link(false, false, false, true), LinkCheck::Fine);
        assert_eq!(check_link(false, false, true, true), LinkCheck::Fine);
    }

    #[test]
    fn the_device_before_is_restored_unless_it_was_the_target() {
        assert_eq!(restore_target(Some("{a}".into()), "{b}"), Some("{a}".into()));
        assert_eq!(restore_target(Some("{b}".into()), "{b}"), None);
        assert_eq!(restore_target(None, "{b}"), None);
    }

    #[test]
    fn the_default_output_stays_switched_for_a_session_to_the_same_device() {
        // Settings changed: the next session switches to the same device
        let mut h = DefaultHandover { next: Some("{cable}".into()), restore: None, virtual_to_hide: None };
        assert_eq!(h.end(Some("{cable}"), Some("{speakers}".into()), Some("{cable}".into())), None);
        assert_eq!(h.restore.as_deref(), Some("{speakers}"));
        assert_eq!(h.virtual_to_hide.as_deref(), Some("{cable}"));
        // Not left to restore while the next session starts
        assert_eq!(h.unclaimed(), None);
        // It never switched (it failed before): restored & hidden when it ends
        h.next = None;
        assert_eq!(h.unclaimed(), Some((Some("{speakers}".into()), Some("{cable}".into()))));
        assert_eq!(h, DefaultHandover::default());
        // Another device next, or no session next: restored & hidden now
        let mut h = DefaultHandover { next: Some("{other}".into()), restore: None, virtual_to_hide: None };
        assert_eq!(
            h.end(Some("{cable}"), Some("{speakers}".into()), Some("{cable}".into())),
            Some((Some("{speakers}".into()), Some("{cable}".into())))
        );
        let mut h = DefaultHandover::default();
        assert_eq!(h.end(Some("{cable}"), Some("{speakers}".into()), None), Some((Some("{speakers}".into()), None)));
        assert_eq!(h, DefaultHandover::default());
    }

    #[test]
    fn loopback_stands_in_for_a_missing_output_device() {
        let out = |id: &str| SourceRequest::OutputDevice { id: id.into(), name: "Speakers".into(), auto_switch: true };
        assert!(loopback_may_replace(&out("{speakers}")));
        assert!(!loopback_may_replace(&out("")));
        let info = out("{speakers}").info();
        assert_eq!((info.kind, info.name.as_str()), ("output", "Speakers"));
    }

    #[test]
    fn loopback_stands_in_for_a_chosen_virtual_device_only() {
        let virt = |id: &str| SourceRequest::VirtualDevice { id: id.into(), name: "CABLE".into(), auto_switch: true };
        assert!(loopback_may_replace(&virt("{x}")));
        assert!(!loopback_may_replace(&virt("")));
        assert!(!loopback_may_replace(&SourceRequest::SystemLoopback));
        assert!(!loopback_may_replace(&SourceRequest::TestTone));
        assert!(!loopback_may_replace(&SourceRequest::Application { exe: "x.exe".into() }));
    }

    #[test]
    fn only_an_auto_switched_virtual_or_output_device_is_made_the_default() {
        let virt =
            |id: &str, auto_switch| SourceRequest::VirtualDevice { id: id.into(), name: "CABLE".into(), auto_switch };
        assert_eq!(virt("{x}", true).default_switch(), Some("{x}"));
        assert_eq!(virt("{x}", false).default_switch(), None);
        assert_eq!(virt("", true).default_switch(), None);
        // A physical output device too (issue #86)
        let out =
            |id: &str, auto_switch| SourceRequest::OutputDevice { id: id.into(), name: "Speakers".into(), auto_switch };
        assert_eq!(out("{spk}", true).default_switch_device(), Some(("{spk}", "Speakers")));
        assert_eq!(out("{spk}", false).default_switch(), None);
        assert_eq!(out("", true).default_switch(), None);
        assert_eq!(SourceRequest::SystemLoopback.default_switch(), None);
    }

    #[test]
    fn discontinuities_are_logged_as_they_increase_at_most_every_2_s() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut log = DiscontinuityLog::default();
        assert_eq!(log.check(0, at(0)), None);
        assert_eq!(log.check(1, at(200)), Some((1, 1)));
        // More within 2 s: held back, reported together after
        assert_eq!(log.check(3, at(400)), None);
        assert_eq!(log.check(4, at(2000)), None);
        assert_eq!(log.check(4, at(2200)), Some((4, 3)));
        // No change: nothing to say, however long
        assert_eq!(log.check(4, at(9000)), None);
        assert_eq!(log.check(5, at(9200)), Some((5, 1)));
        // A new capture counts from 0 again
        assert_eq!(log.check(2, at(12000)), Some((2, 2)));
    }

    #[test]
    fn a_refused_sbc_xq_falls_back_to_sbc_when_allowed() {
        let refused = ConfigFailure::Host(ConfigureError::Refused);
        let no_answer = ConfigFailure::Host(ConfigureError::NoAnswer);
        let xq = CodecKind::SbcXq;
        assert!(sbc_xq_fallback(xq, &refused, None, false));
        assert!(sbc_xq_fallback(xq, &no_answer, None, false));
        assert!(sbc_xq_fallback(xq, &refused, Some(xq), true));
        // Asked for SBC XQ without codec fallback: an error, as before
        assert!(!sbc_xq_fallback(xq, &refused, Some(xq), false));
        // Not connected any more, or no configuration of it: no retry
        assert!(!sbc_xq_fallback(xq, &ConfigFailure::Host(ConfigureError::NotConnected), None, false));
        assert!(!sbc_xq_fallback(xq, &ConfigFailure::Build(ConfigError::NotOffered(xq)), None, false));
        // Other codecs are not retried
        assert!(!sbc_xq_fallback(CodecKind::Ldac, &refused, None, true));
    }

    #[test]
    fn a_refused_source_timed_aptx_adaptive_connects_again() {
        let refused = ConfigFailure::Host(ConfigureError::Refused);
        let ad = CodecKind::AptxAdaptive;
        let source = caps::Asks { aptxad_source_timed: true, ..caps::Asks::default() };
        assert!(source_timed_retry(ad, &refused, source));
        // No answer, or no configuration: no retry
        assert!(!source_timed_retry(ad, &ConfigFailure::Host(ConfigureError::NoAnswer), source));
        assert!(!source_timed_retry(ad, &ConfigFailure::Build(ConfigError::NotOffered(ad)), source));
        // Host-timed, or another codec: an error, as before
        assert!(!source_timed_retry(ad, &refused, caps::Asks::default()));
        assert!(!source_timed_retry(CodecKind::Aac, &refused, source));
    }

    #[test]
    fn source_timing_is_asked_for_only_in_developer_mode() {
        let remote = RemoteCaps::default();
        let request = |developer: bool| {
            let mut r = crate::profiles::Profile {
                device_address: "00:11:22:33:44:55".into(),
                codec: "aptxad".into(),
                aptxad_source_timed: true,
                ..Default::default()
            }
            .to_request(1000)
            .unwrap();
            r.developer_codecs = developer;
            r
        };
        let ad = CodecKind::AptxAdaptive;
        assert!(asks(&request(true), ad, &remote).aptxad_source_timed);
        // Off: what the profile keeps is not used
        assert!(!asks(&request(false), ad, &remote).aptxad_source_timed);
        // Its own: not another codec's
        assert!(!asks(&request(true), CodecKind::Aac, &remote).aptxad_source_timed);
    }

    #[test]
    fn vivo_earbuds_marked_by_beta_2_are_looked_at_again() {
        // 3.1.5-beta.2 marked the TWS 5 Pro as not vivo's (issue #814)
        let old: KnownCodecs = serde_json::from_str(r#"{"keys":["sbc"],"le_audio_asked":true}"#).unwrap();
        assert!(!old.le_audio_asked);
        let now = KnownCodecs { le_audio_asked: true, ..KnownCodecs::default() };
        let text = serde_json::to_string(&now).unwrap();
        assert!(text.contains(r#""vivo_checked":true"#), "{text}");
        assert!(serde_json::from_str::<KnownCodecs>(&text).unwrap().le_audio_asked);
    }

    #[test]
    fn opus05_only_in_developer_mode() {
        let Some(ep) = caps::local_endpoints().into_iter().find(|e| e.kind == CodecKind::Opus05) else {
            return;
        };
        // A PipeWire sink: SBC and Opus 05
        let mut pipewire = RemoteCaps::default();
        pipewire.add_sbc(1);
        pipewire.add_vendor(2, &ep.caps);
        assert!(pipewire.has(CodecKind::Opus05));
        let request = |codec: &str, developer: bool| {
            let mut r = crate::profiles::Profile {
                device_address: "00:11:22:33:44:55".into(),
                codec: codec.into(),
                ..Default::default()
            }
            .to_request(1000)
            .unwrap();
            r.developer_codecs = developer;
            r
        };
        let choose = |req: &StreamRequest| {
            let (remote, blocked) = without_developer_codecs(req, pipewire.clone());
            let chosen = caps::choose_in(&remote, req.codec, true, &req.auto_order);
            (remote.has(CodecKind::Opus05), developer_reason(chosen, blocked))
        };
        // Developer mode: offered and used as chosen
        let (offered, c) = choose(&request("opus05", true));
        assert!(offered);
        assert_eq!(c.unwrap(), caps::Choice { kind: CodecKind::Opus05, replaced: None });
        // Off: as if the device did not offer it; the one chosen falls back,
        // for developer mode's reason
        let (offered, c) = choose(&request("opus05", false));
        assert!(!offered);
        assert_eq!(
            c.unwrap(),
            caps::Choice { kind: CodecKind::Sbc, replaced: Some((CodecKind::Opus05, Unavailable::DeveloperMode)) }
        );
        // Another codec the device lacks keeps its own reason
        let (_, c) = choose(&request("ldac", false));
        assert_eq!(c.unwrap().replaced, Some((CodecKind::Ldac, Unavailable::NotSupported)));
        // Auto never took it anyway
        assert_eq!(choose(&request("auto", false)).1.unwrap().kind, CodecKind::Sbc);
        // Until the stream starts, a profile's request has it off
        assert!(!request("opus05", false).developer_codecs);
        assert!(
            !crate::profiles::Profile { device_address: "00:11:22:33:44:55".into(), ..Default::default() }
                .to_request(1000)
                .unwrap()
                .developer_codecs
        );
    }

    #[test]
    fn post_pause_silence_gate_only_blocks_before_deadline() {
        let t0 = Instant::now();
        let deadline = Some(t0 + Duration::from_millis(350));
        assert!(!is_silence_gate_active(None, t0));
        assert!(is_silence_gate_active(deadline, t0));
        assert!(is_silence_gate_active(deadline, t0 + Duration::from_millis(349)));
        assert!(!is_silence_gate_active(deadline, t0 + Duration::from_millis(350)));
        assert!(!is_silence_gate_active(deadline, t0 + Duration::from_millis(500)));
    }

    #[test]
    fn low_latency_send_queue_wait_limits() {
        let stats = bt_host::LinkStats::default();
        let peer = PeerParams::default();
        set_queue_max_wait_coex(&stats, &peer, false);
        assert_eq!(stats.queue_max_wait_ms.load(Ordering::Relaxed), FLUSH_QUEUE_MAX_WAIT_MS);
        assert_eq!(FLUSH_QUEUE_MAX_WAIT_MS, 200);
        set_queue_max_wait_coex(&stats, &peer, true);
        assert_eq!(stats.queue_max_wait_ms.load(Ordering::Relaxed), COEX_QUEUE_MAX_WAIT_MS);
        assert_eq!(COEX_QUEUE_MAX_WAIT_MS, 240);
        assert_eq!(bt_host::stats::MEDIA_FLUSH_MS, 200);
    }

    #[test]
    fn effective_media_mtu_prevents_2dh5_sbc_xq_fragmentation() {
        // 2-DH5-only sink (e.g. EAH-AZ80, negotiated 883) caps SBC-XQ to 663 B (3 x 184 B = 569 B ACL <= 679 B)
        assert_eq!(effective_media_mtu(CodecKind::SbcXq, 883, true), 663);
        // 3-DH5 sinks keep full negotiated MTU (Emberton II: 660 -> 3 frames, WH-1000XM4: 883 -> 4 frames)
        assert_eq!(effective_media_mtu(CodecKind::SbcXq, 660, false), 660);
        assert_eq!(effective_media_mtu(CodecKind::SbcXq, 883, false), 883);
        // LDAC and AAC remain completely untouched
        assert_eq!(effective_media_mtu(CodecKind::Ldac, 883, true), 883);
        assert_eq!(effective_media_mtu(CodecKind::Aac, 883, true), 883);
    }

    #[test]
    fn sbc_xq_fallback_from_ldac_honors_configured_bitpool_floor() {
        let mut p = crate::profiles::Profile {
            device_address: "00:11:22:33:44:55".into(),
            codec: "ldac".into(),
            abr: false,
            sbcxq_bitpool: 38,
            sbcxq_min_bitpool: 33,
            ..Default::default()
        };
        let req = p.to_request(1000).unwrap();
        assert!(sbc_abr(&req, CodecKind::SbcXq), "SBC-XQ fallback with explicit floor 33 must enable anti-chop ABR");
        assert!(!sbc_abr(&req, CodecKind::Sbc), "plain SBC fallback remains fixed");
        assert!(!sbc_abr(&req, CodecKind::Ldac), "LDAC remains fixed");

        // Unconfigured profile (sbcxq_min_bitpool == 0) keeps legacy behavior
        p.sbcxq_min_bitpool = 0;
        let legacy = p.to_request(1000).unwrap();
        assert!(!sbc_abr(&legacy, CodecKind::SbcXq));
    }
}
