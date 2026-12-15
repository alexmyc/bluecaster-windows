//! Stream planning (v1 plan_stream() / choose_streaming_contexts() /
//! codec_config_ltvs() in le_audio_presets.cpp).
//!
//! Per preset in the requested order, the first one every device of the
//! group supports wins: a device with Front Left + Right gets one 2-channel
//! ASE (when its PAC allows 2 channels, the SDU fits and
//! `prefer_two_channel_ase`) or two 1-channel ASEs, else one mono ASE (no
//! Audio_Channel_Allocation: it renders the downmix); a device with one
//! location gets one ASE with it; no location = mono. Left / right audio go
//! to FL / FR only when the group has both, otherwise every channel carries
//! the downmix. One CIG (id 1), CIS ids in plan order, at most [`MAX_CIS`].
//! Every SDU must fit one HCI ISO data packet (SDU + 4 <=
//! ISO_Data_Packet_Length) and every CIS needs an ISO buffer.
//!
//! Conversational configuration ([`StreamRequest::conversational`], the
//! headset microphone): the sink layout stays as above (sink preset for
//! C->P) and every device with a source ASE gets one mono source direction
//! (its first source ASE) on its first sink CIS; a device of the group with
//! source ASEs only gets a CIS of its own that carries P->C only. The source
//! preset is the first of [`StreamRequest::source_preset_order`] (those with
//! the sink preset's frame duration first) that every such device's Source
//! PAC records allow; with a high-reliability sink preset, the
//! high-reliability preset of the same rate, frame and octets stands in for
//! a low-latency one (one latency class per CIG). [`StreamRequest::source_rate`] (a rate the user
//! chose) takes the first of those at that rate instead, and the first at
//! any rate when none is. When none fits, or no device has a source ASE, the
//! plan has no source direction and says why in [`StreamPlan::source_note`]:
//! playback goes on without the microphone.
//! [`StreamRequest::duplex_sinks`] names sink presets that keep their own
//! contexts next to the microphone; they are planned first and dropped as a
//! whole unless the sinks take one and the microphone has their rate; a
//! different rate chosen for the microphone leaves them out.

use crate::defs::{
    CAP_CHANNEL_COUNTS, CAP_OCTETS_PER_FRAME, CAP_SAMPLING_FREQUENCIES, CFG_CHANNEL_ALLOCATION,
    CFG_FRAME_BLOCKS_PER_SDU, CFG_FRAME_DURATION, CFG_OCTETS_PER_FRAME, CFG_SAMPLING_FREQUENCY, CONTEXT_CONVERSATIONAL,
    CONTEXT_MEDIA, CONTEXT_UNSPECIFIED, FD_BIT_7500US, FD_BIT_10000US, LOCATION_FRONT_LEFT, LOCATION_FRONT_RIGHT,
    LOCATION_MONO, PHY_2M, TARGET_LATENCY_HIGH_RELIABILITY, sf_hz_to_cap_bit, sf_hz_to_code,
};
use crate::ltv;
use crate::pacs_ascs::{Ase, PacRecord};
use crate::presets::{DEFAULT_PRESET_ORDER, DEFAULT_SOURCE_PRESET_ORDER, PresetTable, StreamPreset};

/// CIS of one stream at most (BTstack MAX_NR_CIS)
pub const MAX_CIS: usize = 4;

/// `CisPlan::cis_handle` until the CIG is created (HCI_CON_HANDLE_INVALID)
const CIS_HANDLE_INVALID: u16 = 0xFFFF;

/// What the caller wants; modules may change it in
/// `LeGroupHooks::adjust_stream_request` (v1 le_audio::StreamRequest;
/// bt-host's `LeStreamRequest`)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamRequest {
    /// Preset names to try, best first
    pub preset_order: Vec<String>,
    /// Streaming Audio Contexts in Enable (CONTEXT_*)
    pub contexts: u16,
    /// PHY_*
    pub target_phy: u8,
    /// One ASE carrying both channels (one CIS) when a device can, rather
    /// than one ASE per channel
    pub prefer_two_channel_ase: bool,
    /// Conversational configuration: also a source direction (the headset
    /// microphone) on the devices with source ASEs
    pub conversational: bool,
    /// Presets of the source direction, best first (only with
    /// `conversational`)
    pub source_preset_order: Vec<String>,
    /// `source_preset_order` as given (Developer > Debug's microphone
    /// preset): no high-reliability twin, no GMAP order
    pub source_preset_exact: bool,
    /// Streaming Audio Contexts in the Enable of source ASEs (CONTEXT_*)
    pub source_contexts: u16,
    /// The microphone's sampling rate chosen (Hz): the first source preset
    /// at that rate; None, or none at that rate: the first one that fits
    pub source_rate: Option<u32>,
    /// With the microphone in the stream, the sink ASEs take the
    /// microphone's preset too (32_2_2 with the default order), as a phone
    /// in a call does: Qualcomm headsets play nothing and send empty
    /// microphone SDUs with a 48 kHz sink next to a 32 kHz microphone, and
    /// TWS earbuds leave the second sink ASE in Enabling (issue #641).
    /// False: the sink keeps `preset_order` (an explicit preset; GMAP low
    /// latency, whose presets are the user's choice).
    pub sinks_follow_microphone: bool,
    /// Sink presets that stay apart from the microphone, tried before
    /// everything above ([`DuplexSinks`]); None: none
    pub duplex_sinks: Option<DuplexSinks>,
    /// A stream planned with [`StreamRequest::duplex_sinks`] failed on
    /// these devices: they are left out, whoever sets them
    pub duplex_refused: bool,
    /// A stream with a device's two channels over two CIS failed: a device
    /// with a 2-channel ASE gets the first preset whose two channels fit
    /// one ISO packet, rather than one ASE per channel (two CIS to a
    /// WH-CH530 failed with 0x3E on a Realtek adapter, PR #809). Without
    /// such a preset the plan is the same as without this.
    pub one_cis_per_device: bool,
}

impl StreamRequest {
    /// `plan` (of this request) took one of the
    /// [`StreamRequest::duplex_sinks`] presets with their contexts
    pub fn planned_duplex(&self, plan: &StreamPlan) -> bool {
        self.duplex_sinks.as_ref().is_some_and(|d| {
            plan.requested_contexts == d.contexts
                && plan.source.as_ref().is_some_and(|s| s.requested_contexts != d.contexts)
                && d.presets.contains(&plan.preset.name)
        })
    }
}

/// Sinks at their own presets and contexts next to the microphone, only
/// where that is known to work: the plan takes one of `presets` when every
/// sink supports it, has `contexts` available, and the microphone is
/// planned at `source_rate`. Otherwise, or with another rate chosen
/// ([`StreamRequest::source_rate`]), the request is planned as if this
/// was not set, so the sinks follow the microphone again
/// ([`StreamRequest::sinks_follow_microphone`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplexSinks {
    /// Sink preset names to try, best first
    pub presets: Vec<String>,
    /// Streaming Audio Contexts of the sink ASEs (the source ASEs keep
    /// [`StreamRequest::source_contexts`])
    pub contexts: u16,
    /// The microphone's sampling rate (Hz) the presets are known to work
    /// with
    pub source_rate: u32,
    /// Exact microphone preset for manual duplex, if selected.
    pub source_preset: Option<String>,
    /// Only when every device gets its channels over one CIS (a 2-channel
    /// sink ASE). A headset with one channel per ASE needs two CIS next to
    /// the microphone: Create CIS failed with 0x0D on an Intel adapter
    /// (PR #809), and it plays both channels the usual way anyway.
    pub one_cis: bool,
}

impl Default for StreamRequest {
    /// v1's defaults: [`DEFAULT_PRESET_ORDER`], Media, 2M PHY, 2-channel
    /// ASEs; no source direction (when asked for: [`DEFAULT_SOURCE_PRESET_ORDER`],
    /// Conversational)
    fn default() -> Self {
        StreamRequest {
            preset_order: DEFAULT_PRESET_ORDER.iter().map(|s| s.to_string()).collect(),
            contexts: CONTEXT_MEDIA,
            target_phy: PHY_2M,
            prefer_two_channel_ase: true,
            conversational: false,
            source_preset_order: DEFAULT_SOURCE_PRESET_ORDER.iter().map(|s| s.to_string()).collect(),
            source_preset_exact: false,
            source_contexts: CONTEXT_CONVERSATIONAL,
            source_rate: None,
            sinks_follow_microphone: true,
            duplex_sinks: None,
            duplex_refused: false,
            one_cis_per_device: false,
        }
    }
}

/// Where an output channel's audio comes from
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChannelSource {
    /// The left side: of the stereo downmix, or the front speakers (with
    /// the centre) when the stream also carries the rear ones
    Left,
    Right,
    #[default]
    Mono,
    /// The rear left speaker of a multichannel source (back and side
    /// channels; the front left if the source has no rear)
    RearLeft,
    RearRight,
    /// The subwoofer's left / right of a 2.1 broadcast: the low end of the
    /// left / right (the broadcast mixer's third and fourth outputs, low
    /// passed by its crossover)
    SubLeft,
    SubRight,
    /// The subwoofer of a 2.1 or 3.1 broadcast as one mono channel: the
    /// low end of left and right together (the mixer's fourth output)
    SubMono,
    /// The centre speaker of a 3.1 broadcast (the mixer's third output)
    Center,
}

impl ChannelSource {
    /// A rear speaker: the stream takes the source's speakers one by one
    /// instead of the stereo downmix
    pub fn is_rear(self) -> bool {
        matches!(self, ChannelSource::RearLeft | ChannelSource::RearRight)
    }

    /// The subwoofer of a 2.1 broadcast
    pub fn is_sub(self) -> bool {
        matches!(self, ChannelSource::SubLeft | ChannelSource::SubRight | ChannelSource::SubMono)
    }

    /// Fed by the third or fourth lane (the rear's, the subwoofer's or the
    /// centre's): the stream mixes four lanes instead of the stereo downmix
    pub fn is_third_lane_on(self) -> bool {
        self.is_rear() || self.is_sub() || self == ChannelSource::Center
    }
}

/// One LC3 channel of a CIS
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ChannelPlan {
    /// Audio location bit, 0 = mono
    pub allocation: u32,
    pub source: ChannelSource,
}

/// The source direction (P->C, the microphone) of a CIS: one source ASE
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceDir {
    pub ase_id: u8,
    /// LC3 channels in the SDU (1: mono)
    pub channels: u8,
    /// Audio location bits of the channels, 0 = mono (no
    /// Audio_Channel_Allocation)
    pub allocation: u32,
    /// Per codec frame and channel (the source preset's)
    pub octets: u16,
}

impl SourceDir {
    /// SDU length: `octets` per channel
    pub fn sdu_len(&self) -> u16 {
        self.octets * u16::from(self.channels)
    }
}

/// One CIS of the plan: a sink ASE (C->P) and / or a source ASE (P->C)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CisPlan {
    /// bt-host's LeDeviceId value
    pub device_id: u32,
    /// The sink ASE; meaningless (0) on a source-only CIS (no `channels`)
    pub ase_id: u8,
    pub cis_id: u8,
    /// ACL handle of the device
    pub acl: u16,
    /// From GAP_SUBEVENT_CIG_CREATED (0xFFFF until then)
    pub cis_handle: u16,
    /// In SDU order (ascending location bit); empty: no sink direction
    pub channels: Vec<ChannelPlan>,
    /// The microphone direction on this CIS
    pub source_ase: Option<SourceDir>,
    /// Its own codec configuration (a broadcast whose front and rear run
    /// at different rates, same frame duration); None: the plan's
    pub preset: Option<StreamPreset>,
}

impl CisPlan {
    /// All audio location bits of the channels
    pub fn allocation(&self) -> u32 {
        self.channels.iter().fold(0, |a, c| a | c.allocation)
    }

    /// SDU length: `octets` per channel
    pub fn sdu_len(&self, octets: u16) -> u16 {
        octets * self.channels.len() as u16
    }

    /// Has a sink ASE: the encode thread fills an SDU for it and the sender
    /// sends on it
    pub fn has_sink(&self) -> bool {
        !self.channels.is_empty()
    }
}

/// One planned ASE (sink or source) of a [`StreamPlan`]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlannedAse {
    pub device_id: u32,
    pub ase_id: u8,
    /// Index into [`StreamPlan::cis`]
    pub cis: usize,
    pub sink: bool,
}

/// The source direction of a [`StreamPlan`]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourcePlan {
    pub preset: StreamPreset,
    /// StreamRequest::source_contexts
    pub requested_contexts: u16,
    /// Streaming Audio Contexts in the source ASEs' Enable (0: none
    /// available yet)
    pub contexts: u16,
    /// Finalized after Config Codec (clamped into every source ASE's range)
    pub presentation_delay_us: u32,
    /// The sampling rates (Hz) of the source presets every device allows,
    /// in the order they are tried (the first is the one taken without a
    /// [`StreamRequest::source_rate`]): what may be chosen
    pub rates: Vec<u32>,
}

/// The configuration of a unicast stream (v1 struct StreamPlan)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamPlan {
    pub preset: StreamPreset,
    pub cig_id: u8,
    pub phy: u8,
    /// StreamRequest::contexts
    pub requested_contexts: u16,
    /// Streaming Audio Contexts sent in Enable ([`choose_streaming_contexts`];
    /// 0 = none available yet, the BAP procedure waits for one before Enable)
    pub contexts: u16,
    /// Finalized after Config Codec (clamped into every ASE's range)
    pub presentation_delay_us: u32,
    pub cis: Vec<CisPlan>,
    /// The microphone direction (conversational configuration)
    pub source: Option<SourcePlan>,
    /// Why a requested source direction is missing (empty otherwise)
    pub source_note: String,
}

impl StreamPlan {
    /// The highest LC3 rate of the CIS with a sink direction (the encode
    /// thread works at it; a CIS of a lower rate gets its audio decimated)
    pub fn top_sampling_hz(&self) -> u32 {
        self.sink_cis().map(|c| self.preset_of(c).sampling_hz).max().unwrap_or(self.preset.sampling_hz)
    }

    /// The largest LC3 frame of the CIS (octets per channel)
    pub fn max_octets(&self) -> u16 {
        self.cis.iter().map(|c| self.preset_of(c).octets).max().unwrap_or(self.preset.octets)
    }

    /// The codec configuration of `cis`: its own, else the plan's
    pub fn preset_of<'a>(&'a self, cis: &'a CisPlan) -> &'a StreamPreset {
        cis.preset.as_ref().unwrap_or(&self.preset)
    }

    /// Audio channels of all CIS: one per LC3 channel (mono included); a
    /// frame that carries both sides (Game Mode's joint stereo) counts
    /// each of its locations
    pub fn channel_count(&self) -> usize {
        self.cis.iter().flat_map(|c| &c.channels).map(|c| (c.allocation.count_ones() as usize).max(1)).sum()
    }

    /// The sink bit rate of all CIS (kbps): each channel's frames, a
    /// frame that carries both sides (Game Mode's joint stereo) once
    pub fn sink_kbps(&self) -> u32 {
        self.sink_cis()
            .map(|c| {
                let p = self.preset_of(c);
                let joint = p.vendor.is_some_and(|v| v.joint_stereo);
                c.channels.iter().map(|ch| if joint { 1 } else { ch.allocation.count_ones().max(1) }).sum::<u32>()
                    * p.kbps_per_channel()
            })
            .sum()
    }

    /// The CIS with a sink direction, in plan order: the encode thread's
    /// SDU set has one SDU for each, the ISO sender sends on them
    pub fn sink_cis(&self) -> impl Iterator<Item = &CisPlan> {
        self.cis.iter().filter(|c| c.has_sink())
    }

    /// A device gets its channels over more than one CIS
    pub fn splits_a_device(&self) -> bool {
        self.sink_cis().any(|a| self.sink_cis().any(|b| b.device_id == a.device_id && b.cis_id != a.cis_id))
    }

    /// The CIS with a source direction, in plan order
    pub fn source_cis(&self) -> impl Iterator<Item = &CisPlan> {
        self.cis.iter().filter(|c| c.source_ase.is_some())
    }

    /// Every planned ASE: per CIS its sink ASE, then its source ASE
    pub fn ases(&self) -> Vec<PlannedAse> {
        let mut v = Vec::with_capacity(self.cis.len() * 2);
        for (i, c) in self.cis.iter().enumerate() {
            if c.has_sink() {
                v.push(PlannedAse { device_id: c.device_id, ase_id: c.ase_id, cis: i, sink: true });
            }
            if let Some(s) = c.source_ase {
                v.push(PlannedAse { device_id: c.device_id, ase_id: s.ase_id, cis: i, sink: false });
            }
        }
        v
    }

    /// Is this ASE of this device in the plan?
    pub fn has_ase(&self, device_id: u32, ase_id: u8) -> bool {
        self.ases().iter().any(|a| a.device_id == device_id && a.ase_id == ase_id)
    }

    /// The source direction for the log and the UI, e.g. "microphone: LC3 32
    /// kHz 10 ms 80 octets (64 kbps), 1 ch over 1 CIS, 32_2_1"; None without
    /// one
    pub fn describe_source(&self) -> Option<String> {
        let s = self.source.as_ref()?;
        let p = &s.preset;
        let channels: usize = self.source_cis().map(|c| c.source_ase.map_or(0, |d| usize::from(d.channels))).sum();
        Some(format!(
            "microphone: {} {} kHz {} ms {} octets ({} kbps), {} ch over {} CIS, {}",
            p.codec_name(),
            p.sampling_hz / 1000,
            p.frame_ms(),
            p.octets,
            p.kbps_per_channel(),
            channels,
            self.source_cis().count(),
            p.name
        ))
    }

    /// One line for the log and the UI, e.g. "LC3 48 kHz 10 ms 155 octets
    /// (124 kbps/ch), 2 ch over 1 CIS, 48_6_2" (v1 StreamPlan::describe;
    /// the emulator tests read it after "Streaming LE Audio:")
    pub fn describe(&self) -> String {
        let p = &self.preset;
        format!(
            "{} {} kHz {} ms {} octets ({}), {} ch over {} CIS, {}",
            p.codec_name(),
            p.sampling_hz / 1000,
            p.frame_ms(),
            p.octets,
            if p.vendor.is_some_and(|v| v.joint_stereo) {
                format!("{} kbps for both ch", p.kbps_per_channel())
            } else {
                format!("{} kbps/ch", p.kbps_per_channel())
            },
            self.channel_count(),
            self.cis.len(),
            p.name
        )
    }
}

/// What planning needs of one connected, ready device (a copy of v1
/// LeAudioDevice's PACS / ASCS part)
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlanDevice {
    /// bt-host's LeDeviceId value
    pub id: u32,
    /// For the error text: the device name, or its address when it has
    /// none (v1 used `name.empty() ? addr.str() : name`)
    pub name: String,
    pub acl: u16,
    pub sink_pacs: Vec<PacRecord>,
    pub sink_locations: u32,
    pub available_sink_contexts: u16,
    pub source_pacs: Vec<PacRecord>,
    pub source_locations: u32,
    pub available_source_contexts: u16,
    /// All ASEs (sink and source; source ASEs only in a conversational plan)
    pub ases: Vec<Ase>,
}

/// The controller's ISO buffers (LE Read Buffer Size v2)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct IsoLimits {
    /// ISO_Data_Packet_Length
    pub packet_length: u16,
    /// Total_Num_ISO_Data_Packets
    pub packet_count: u8,
}

/// Picks the preset and the ASE / channel allocation for the devices (v1
/// plan_stream). Err with the reason (for the log / error text) when no
/// common configuration exists.
pub fn plan_stream(
    devices: &[PlanDevice],
    request: &StreamRequest,
    presets: &PresetTable,
    iso: IsoLimits,
) -> Result<StreamPlan, String> {
    if request.one_cis_per_device {
        match plan_duplex(devices, request, presets, iso) {
            Ok(p) => return Ok(p),
            Err(why) => tracing::info!("LE Audio plan: not with one CIS per device ({why}): the usual plan"),
        }
    }
    plan_duplex(devices, &StreamRequest { one_cis_per_device: false, ..request.clone() }, presets, iso)
}

/// [`plan_stream`] with [`StreamRequest::one_cis_per_device`] as given
fn plan_duplex(
    devices: &[PlanDevice],
    request: &StreamRequest,
    presets: &PresetTable,
    iso: IsoLimits,
) -> Result<StreamPlan, String> {
    let usual = StreamRequest { duplex_sinks: None, ..request.clone() };
    // Not with another rate chosen for the microphone, nor after a stream
    // with them failed
    let wanted = |d: &&DuplexSinks| {
        request.conversational
            && !request.duplex_refused
            && request.source_rate.unwrap_or(d.source_rate) == d.source_rate
    };
    let Some(duplex) = request.duplex_sinks.as_ref().filter(wanted) else {
        return plan_request(devices, &usual, presets, iso, false);
    };
    // The duplex presets alone first: kept only as a whole (one of them on
    // every sink, their contexts available, the microphone at their rate).
    // Anything else is the usual plan, where the sinks follow the
    // microphone.
    let mut apart = StreamRequest {
        preset_order: duplex.presets.clone(),
        contexts: duplex.contexts,
        source_rate: Some(duplex.source_rate),
        sinks_follow_microphone: false,
        ..usual.clone()
    };
    if let Some(mic) = &duplex.source_preset {
        apart.source_preset_order = vec![mic.clone()];
        apart.source_preset_exact = true;
    }
    let why = match plan_request(devices, &apart, presets, iso, true) {
        Ok(p) if p.requested_contexts != duplex.contexts => "a sink does not have their contexts available".into(),
        Ok(p)
            if duplex.one_cis
                && p.sink_cis().any(|a| p.sink_cis().any(|b| b.device_id == a.device_id && b.cis_id != a.cis_id)) =>
        {
            "a device needs more than one CIS for its channels".into()
        }
        Ok(p) => match &p.source {
            Some(s)
                if s.preset.sampling_hz == duplex.source_rate
                    && duplex.source_preset.as_ref().is_none_or(|name| name == &s.preset.name) =>
            {
                return Ok(p);
            }
            Some(s) => format!("the microphone is at {} Hz", s.preset.sampling_hz),
            None => "no microphone".into(),
        },
        Err(why) => why,
    };
    tracing::info!("LE Audio plan: duplex sink presets {:?} not used: {why}", duplex.presets);
    plan_request(devices, &usual, presets, iso, false)
}

/// [`plan_stream`] for one request. `sinks_apart`: the sink ASEs keep the
/// request's contexts next to the microphone ([`DuplexSinks`]).
fn plan_request(
    devices: &[PlanDevice],
    request: &StreamRequest,
    presets: &PresetTable,
    iso: IsoLimits,
    sinks_apart: bool,
) -> Result<StreamPlan, String> {
    if devices.is_empty() {
        return Err("no device".into());
    }

    // The controller's ISO buffers: every SDU must fit one HCI ISO data
    // packet (BTstack would fragment a longer one, and its per-CIS flow
    // control counts SDUs, not packets), and every CIS needs at least one
    let iso_len = iso.packet_length as u32;
    if iso_len == 0 || iso.packet_count == 0 {
        return Err("the Bluetooth adapter reports no ISO data buffers (no LE Audio / CIS support)".into());
    }
    let max_cis = MAX_CIS.min(iso.packet_count as usize);
    tracing::debug!(
        "LE Audio plan: {} device(s), ISO packets {} x {iso_len} bytes (max {max_cis} CIS), preset order {:?}, prefer 2-channel ASE {}",
        devices.len(),
        iso.packet_count,
        request.preset_order,
        request.prefer_two_channel_ase
    );
    let fits = |sdu_len: u32| sdu_len + 4 <= iso_len;

    let mut sink_ases: Vec<Vec<u8>> = Vec::with_capacity(devices.len());
    for d in devices {
        let mut ids: Vec<u8> = d.ases.iter().filter(|a| a.sink).map(|a| a.id).collect();
        ids.sort_unstable();
        // A set member with a microphone only (conversational): a
        // source-only CIS later
        let source_only = request.conversational && d.ases.iter().any(|a| !a.sink);
        if ids.is_empty() && !source_only {
            return Err(format!("{}: no sink ASE (not an LE Audio sink?)", d.name));
        }
        tracing::debug!(
            "LE Audio plan: {} sink ASEs {ids:?}, sink locations 0x{:08X}, available sink contexts 0x{:04X}, {} sink PAC record(s)",
            d.name,
            d.sink_locations,
            d.available_sink_contexts,
            d.sink_pacs.len()
        );
        sink_ases.push(ids);
    }
    if sink_ases.iter().all(|ids| ids.is_empty()) {
        return Err("no device of the group has a sink ASE".into());
    }

    // ASEs and channels of every device for preset p, by audio location;
    // None if a device cannot take p
    let mut too_long = false;
    let mut layout = |p: &StreamPreset| -> Option<Vec<CisPlan>> {
        let mut cis = Vec::new();
        for (d, ids) in devices.iter().zip(&sink_ases) {
            if ids.is_empty() {
                continue;
            }
            let add = |cis: &mut Vec<CisPlan>, ase_id: u8, locs: &[u32]| {
                cis.push(CisPlan {
                    device_id: d.id,
                    ase_id,
                    cis_id: 0,
                    acl: d.acl,
                    cis_handle: CIS_HANDLE_INVALID,
                    channels: locs
                        .iter()
                        .map(|&l| ChannelPlan { allocation: l, source: ChannelSource::Mono })
                        .collect(),
                    source_ase: None,
                    preset: None,
                });
            };
            let one = device_supports(d, p, 1);
            let one_fits = fits(p.octets as u32);
            too_long |= one && !one_fits;
            let lr = d.sink_locations & (LOCATION_FRONT_LEFT | LOCATION_FRONT_RIGHT);
            if p.vendor.is_some_and(|v| v.joint_stereo) {
                // A frame that carries both channels: one ASE, both
                // locations, one frame per SDU; never one per earbud
                // (Game Mode has its own one-channel form for those)
                if lr.count_ones() != 2 || !device_supports(d, p, 2) {
                    return None;
                }
                too_long |= !one_fits;
                if !one_fits {
                    return None;
                }
                add(&mut cis, ids[0], &[LOCATION_FRONT_LEFT | LOCATION_FRONT_RIGHT]);
            } else if lr.count_ones() == 2 {
                let two_ok = device_supports(d, p, 2);
                let two = two_ok && fits(2 * p.octets as u32);
                let split = one && one_fits && ids.len() >= 2;
                too_long |= two_ok && !two;
                // Its 2-channel ASE or nothing: a preset that fits follows
                if request.one_cis_per_device && two_ok && !two {
                    return None;
                }
                if two && (request.prefer_two_channel_ase || !split) {
                    add(&mut cis, ids[0], &[LOCATION_FRONT_LEFT, LOCATION_FRONT_RIGHT]);
                } else if split {
                    add(&mut cis, ids[0], &[LOCATION_FRONT_LEFT]);
                    add(&mut cis, ids[1], &[LOCATION_FRONT_RIGHT]);
                } else if one && one_fits {
                    // A stereo device that takes one channel only: mono (no
                    // Audio_Channel_Allocation), so that it renders the
                    // downmix rather than playing it on the left only
                    add(&mut cis, ids[0], &[LOCATION_MONO]);
                } else {
                    return None;
                }
            } else if one && one_fits {
                add(&mut cis, ids[0], &[if lr.count_ones() == 1 { lr } else { LOCATION_MONO }]);
            } else {
                return None;
            }
        }
        Some(cis)
    };

    // First preset in the requested order every device supports. With the
    // microphone, the microphone's presets first (sinks_follow_microphone),
    // then the requested ones should the sinks take none of them.
    let follow = if request.conversational && request.sinks_follow_microphone {
        microphone_sink_order(devices, request, presets)
    } else {
        Vec::new()
    };
    let mut chosen = None;
    let mut too_many = false;
    let mut followed = false;
    'orders: for (order, following) in [(&follow, true), (&request.preset_order, false)] {
        // Game Mode: its joint-stereo form, else its one-channel form
        let names = order.iter().flat_map(|n| {
            let tws = (n == crate::presets::GAME).then_some(crate::presets::GAME_TWS);
            std::iter::once(n.as_str()).chain(tws)
        });
        for name in names {
            let Some(p) = presets.find(name) else {
                tracing::debug!("LE Audio plan: preset {name} unknown, skipped");
                continue;
            };
            let Some(cis) = layout(p) else {
                tracing::debug!("LE Audio plan: preset {name} not supported by every device");
                continue;
            };
            if cis.len() > max_cis {
                tracing::debug!("LE Audio plan: preset {name} needs {} CIS (max {max_cis})", cis.len());
                too_many = true;
                continue;
            }
            chosen = Some((p, cis));
            followed = following;
            break 'orders;
        }
        if following && !order.is_empty() {
            tracing::info!("LE Audio plan: the sinks take none of the microphone's presets: the usual ones");
        }
    }
    let Some((preset, mut cis)) = chosen else {
        return Err(if too_many {
            format!("the group needs more CIS than the adapter can take ({max_cis})")
        } else if too_long {
            format!("no LC3 configuration of the devices fits the adapter's ISO packets ({iso_len} bytes)")
        } else {
            "no LC3 configuration supported by all devices (sink PAC records)".into()
        });
    };

    // Channel sources: left / right only when the group has both
    let has = |loc: u32| cis.iter().any(|c| c.channels.iter().any(|ch| ch.allocation == loc));
    let stereo = has(LOCATION_FRONT_LEFT) && has(LOCATION_FRONT_RIGHT);
    tracing::debug!("LE Audio plan: preset {}, {} CIS, stereo {stereo}", preset.name, cis.len());
    for c in cis.iter_mut() {
        for ch in &mut c.channels {
            ch.source = match ch.allocation {
                LOCATION_FRONT_LEFT if stereo => ChannelSource::Left,
                LOCATION_FRONT_RIGHT if stereo => ChannelSource::Right,
                _ => ChannelSource::Mono,
            };
        }
    }

    // The microphone (conversational configuration)
    let mut source = None;
    let mut source_note = String::new();
    if request.conversational && preset.vendor.is_some() {
        // Game Mode is playback only so far: its CIG (LE Set CIG Parameters
        // Test, the sink's 5 or 6.25 ms ISO interval) has no room for the
        // microphone's 7.5 or 10 ms SDUs
        source_note = format!("{} has no microphone yet", preset.codec_name());
        tracing::warn!("LE Audio plan: no microphone: {source_note}");
    } else if request.conversational {
        match plan_source(devices, request, presets, preset, followed, iso_len, max_cis, &mut cis) {
            Ok(s) => {
                if followed {
                    tracing::info!("LE Audio plan: sinks follow the microphone: {}", preset.name);
                }
                source = Some(s);
            }
            // No microphone after all: the sinks have nothing to follow,
            // planned again with the usual presets
            Err(why) if followed => {
                tracing::debug!("LE Audio plan: no microphone ({why}): the sinks keep the usual presets");
                let usual = StreamRequest { sinks_follow_microphone: false, ..request.clone() };
                return plan_request(devices, &usual, presets, iso, sinks_apart);
            }
            Err(why) => {
                tracing::warn!("LE Audio plan: no microphone: {why}");
                source_note = why;
            }
        }
    }
    // A vendor stream takes CIS IDs from 0x40, as the reference dongle
    // does (developer replay: matching it while the headsets restart)
    let first_cis_id = if preset.vendor.is_some() { 0x40 } else { 0 };
    for (i, c) in cis.iter_mut().enumerate() {
        c.cis_id = first_cis_id + i as u8;
    }

    // Streaming context: checked again right before Enable (BAP), as the
    // available contexts may change until then. A conversational stream
    // names the microphone's contexts for the sink ASEs too, alone, as a
    // phone in a call does: EarFun earbuds reject Media | Conversational
    // ("Rejected Metadata", issue #86). Only where every sink has them:
    // otherwise the usual contexts, so playback still starts.
    let available: Vec<u16> = devices
        .iter()
        .zip(&sink_ases)
        .filter(|(_, ids)| !ids.is_empty())
        .map(|(d, _)| d.available_sink_contexts)
        .collect();
    let mic_contexts_everywhere = available.iter().fold(request.source_contexts, |c, a| c & a) != 0;
    // Duplex sinks keep their own contexts where every sink has them
    let apart = sinks_apart && available.iter().all(|a| a & request.contexts != 0);
    let requested = if preset.vendor.is_some() {
        // The game codec as the reference dongle enables it: Game; MR268 rejects
        // its game codec ASE with Media or Unspecified ("Rejected Metadata")
        crate::defs::CONTEXT_GAME
    } else if source.is_some() && mic_contexts_everywhere && !apart {
        request.source_contexts
    } else {
        request.contexts
    };
    Ok(StreamPlan {
        preset: preset.clone(),
        cig_id: 1,
        phy: request.target_phy,
        requested_contexts: requested,
        contexts: choose_streaming_contexts(&available, requested),
        presentation_delay_us: preset.presentation_delay_us,
        cis,
        source,
        source_note,
    })
}

/// The high-reliability preset with the same rate, frame and octets (p
/// itself if none)
fn high_reliability_twin<'a>(presets: &'a PresetTable, p: &'a StreamPreset) -> &'a StreamPreset {
    presets
        .presets()
        .iter()
        .find(|q| {
            q.target_latency == TARGET_LATENCY_HIGH_RELIABILITY
                && (q.sampling_hz, q.frame_us, q.octets) == (p.sampling_hz, p.frame_us, p.octets)
        })
        .unwrap_or(p)
}

/// The sink presets of [`StreamRequest::sinks_follow_microphone`]: the
/// microphone's ones (high reliability, as the media sink, unless given
/// exactly), at the chosen microphone rate first, that every device with a
/// source ASE takes. Empty: no device has one.
fn microphone_sink_order(devices: &[PlanDevice], request: &StreamRequest, presets: &PresetTable) -> Vec<String> {
    let mics: Vec<&PlanDevice> = devices.iter().filter(|d| d.ases.iter().any(|a| !a.sink)).collect();
    if mics.is_empty() {
        return Vec::new();
    }
    let mut order: Vec<&StreamPreset> = request
        .source_preset_order
        .iter()
        .filter_map(|n| presets.find(n))
        .map(|p| if request.source_preset_exact { p } else { high_reliability_twin(presets, p) })
        .filter(|p| mics.iter().all(|d| pacs_support(&d.source_pacs, p, 1)))
        .collect();
    if let Some(hz) = request.source_rate {
        order.sort_by_key(|p| p.sampling_hz != hz);
    }
    let mut names: Vec<String> = Vec::new();
    for p in order {
        if !names.contains(&p.name) {
            names.push(p.name.clone());
        }
    }
    names
}

/// The source direction of a conversational plan: preset, and one source
/// ASE per device with one on its first sink CIS (or a source-only CIS).
/// Err(why) when there is none.
#[allow(clippy::too_many_arguments)]
fn plan_source(
    devices: &[PlanDevice],
    request: &StreamRequest,
    presets: &PresetTable,
    sink: &StreamPreset,
    sink_follows: bool,
    iso_len: u32,
    max_cis: usize,
    cis: &mut Vec<CisPlan>,
) -> Result<SourcePlan, String> {
    // The first source ASE of every device that has one
    let mics: Vec<(&PlanDevice, u8)> = devices
        .iter()
        .filter_map(|d| d.ases.iter().filter(|a| !a.sink).map(|a| a.id).min().map(|id| (d, id)))
        .collect();
    if mics.is_empty() {
        return Err("no device of the group has a source ASE".into());
    }
    // The order asked for, those with the sink's frame duration first (one
    // ISO interval for both directions)
    let mut candidates: Vec<&StreamPreset> =
        request.source_preset_order.iter().filter_map(|n| presets.find(n)).collect();
    // One latency class per CIG: next to a high-reliability sink, a
    // low-latency microphone preset becomes its high-reliability twin (same
    // rate, frame and octets). Its 10 ms max transport latency would make
    // the controller pick a 10 ms ISO interval for every CIS of the CIG,
    // and EarFun earbuds refused the second CIS then (0x1E, issue #86).
    if sink.target_latency == TARGET_LATENCY_HIGH_RELIABILITY && !request.source_preset_exact {
        for p in candidates.iter_mut() {
            *p = high_reliability_twin(presets, p);
        }
    }
    candidates.sort_by_key(|p| p.frame_us != sink.frame_us);
    let mut fitting: Vec<&StreamPreset> = candidates
        .into_iter()
        .filter(|p| u32::from(p.octets) + 4 <= iso_len && mics.iter().all(|(d, _)| pacs_support(&d.source_pacs, p, 1)))
        .collect();
    let mut rates: Vec<u32> = Vec::new();
    for p in &fitting {
        if !rates.contains(&p.sampling_hz) {
            rates.push(p.sampling_hz);
        }
    }
    // Sinks on the microphone's preset: that one first (after the rates,
    // which keep the order asked for)
    if sink_follows {
        fitting
            .sort_by_key(|p| (p.sampling_hz, p.frame_us, p.octets) != (sink.sampling_hz, sink.frame_us, sink.octets));
    }
    let chosen = request.source_rate.and_then(|hz| fitting.iter().find(|p| p.sampling_hz == hz));
    if let Some(hz) = request.source_rate.filter(|_| chosen.is_none()) {
        tracing::info!("LE Audio plan: no microphone configuration at {hz} Hz (allowed: {rates:?}), taking the first");
    }
    let preset = *chosen
        .or(fitting.first())
        .ok_or_else(|| "no microphone configuration supported by every device (source PAC records)".to_string())?;
    // The rate chosen for the microphone that the sinks do not take: the
    // two directions differ then, said here for whoever reads the log
    if sink_follows && preset.sampling_hz != sink.sampling_hz {
        tracing::info!(
            "LE Audio plan: the sinks play {} next to the {} microphone: no sink preset at {} Hz",
            sink.name,
            preset.name,
            preset.sampling_hz
        );
    }

    let mut extra = 0;
    for (d, ase_id) in &mics {
        // One source location: that one. Several: the one the microphone's
        // CIS carries (Front Left first), as the ASE shares that CIS; a
        // device with 0x3 got no Channel Allocation before (issue #641)
        let shared = cis.iter().find(|c| c.device_id == d.id).map_or(0, |c| c.allocation()) & d.source_locations;
        let allocation = if d.source_locations.count_ones() == 1 {
            d.source_locations
        } else if shared & LOCATION_FRONT_LEFT != 0 {
            LOCATION_FRONT_LEFT
        } else if shared.count_ones() == 1 {
            shared
        } else {
            LOCATION_MONO
        };
        let dir = SourceDir { ase_id: *ase_id, channels: 1, allocation, octets: preset.octets };
        match cis.iter_mut().find(|c| c.device_id == d.id) {
            Some(c) => c.source_ase = Some(dir),
            None => {
                extra += 1;
                cis.push(CisPlan {
                    device_id: d.id,
                    ase_id: 0,
                    cis_id: 0,
                    acl: d.acl,
                    cis_handle: CIS_HANDLE_INVALID,
                    channels: Vec::new(),
                    source_ase: Some(dir),
                    preset: None,
                })
            }
        }
    }
    if cis.len() > max_cis {
        cis.retain(|c| c.has_sink());
        for c in cis.iter_mut() {
            c.source_ase = None;
        }
        return Err(format!("{extra} more CIS for the microphone than the adapter can take ({max_cis})"));
    }
    let available: Vec<u16> = mics.iter().map(|(d, _)| d.available_source_contexts).collect();
    tracing::debug!(
        "LE Audio plan: microphone preset {}, source ASEs {:?}",
        preset.name,
        mics.iter().map(|(d, a)| (d.id, *a)).collect::<Vec<_>>()
    );
    Ok(SourcePlan {
        preset: preset.clone(),
        requested_contexts: request.source_contexts,
        contexts: choose_streaming_contexts(&available, request.source_contexts),
        presentation_delay_us: preset.presentation_delay_us,
        rates,
    })
}

/// Does one of the device's LC3 sink PAC records allow this preset with the
/// given number of channels per ASE? Audio_Channel_Counts says how many
/// channels an ASE may carry. Supported_Max_Codec_Frames_Per_SDU (default 1
/// when absent) counts codec frames per channel in one SDU, i.e. it limits
/// Codec_Frame_Blocks_Per_SDU (always 1 here), not the channel count.
/// The presets the devices' PAC records allow, by name in table order:
/// the sinks' (every device with sink records takes it; the GMAP
/// microphone presets left out) and the microphone's (every device with
/// source records; the low-latency and GMAP microphone presets)
pub fn supported_presets(devices: &[PlanDevice], presets: &PresetTable) -> (Vec<String>, Vec<String>) {
    let all = |pacs: fn(&PlanDevice) -> &[PacRecord], keep: fn(&str) -> bool| -> Vec<String> {
        let with: Vec<&[PacRecord]> = devices.iter().map(pacs).filter(|r| !r.is_empty()).collect();
        if with.is_empty() {
            return Vec::new();
        }
        presets
            .presets()
            .iter()
            // A vendor preset only with an encoder: Game Mode (experimental)
            .filter(|p| p.vendor.is_none_or(|v| v == crate::presets::GAME_CODEC))
            .filter(|p| {
                // A joint-stereo frame goes to one ASE of two channels: a
                // record that lists only that count takes it as well
                let joint = p.vendor.is_some_and(|v| v.joint_stereo);
                keep(&p.name) && with.iter().all(|r| pacs_support(r, p, 1) || (joint && pacs_support(r, p, 2)))
            })
            .map(|p| p.name.clone())
            .collect()
    };
    (
        all(|d| &d.sink_pacs, |n| !n.ends_with("_gs")),
        all(|d| &d.source_pacs, |n| n.ends_with("_1") || n.ends_with("_gs")),
    )
}

fn device_supports(d: &PlanDevice, p: &StreamPreset, channels_per_ase: u32) -> bool {
    pacs_support(&d.sink_pacs, p, channels_per_ase)
}

/// As [`device_supports`] for any PAC records (sink or source)
fn pacs_support(pacs: &[PacRecord], p: &StreamPreset, channels_per_ase: u32) -> bool {
    let sf_bit = sf_hz_to_cap_bit(p.sampling_hz);
    if let Some(v) = p.vendor {
        return pacs
            .iter()
            .any(|r| r.codec_id == v.codec_id && vendor_caps_allow(&r.capabilities, p, sf_bit, channels_per_ase));
    }
    let fd_bit = if p.frame_us == 7500 { FD_BIT_7500US } else { FD_BIT_10000US };
    pacs.iter().any(|r| {
        r.lc3
            && r.caps.sampling_frequencies & sf_bit != 0
            && r.caps.frame_durations & fd_bit != 0
            && (r.caps.max_octets == 0 || (r.caps.min_octets..=r.caps.max_octets).contains(&p.octets))
            && (r.caps.channel_counts as u32) & (1 << (channels_per_ase - 1)) != 0
    })
}

/// A vendor PAC record's capabilities against a preset: vendor
/// records use the standard LTV types for sampling frequencies (bit mask),
/// channel counts and octets per frame (e.g. the game codec: 48 kHz, 1 channel,
/// 20-500 octets); a type the record leaves out does not limit
fn vendor_caps_allow(caps: &[u8], p: &StreamPreset, sf_bit: u16, channels_per_ase: u32) -> bool {
    let rates = ltv::find(caps, CAP_SAMPLING_FREQUENCIES).filter(|v| v.len() >= 2);
    let counts = ltv::find(caps, CAP_CHANNEL_COUNTS).filter(|v| !v.is_empty());
    let octets = ltv::find(caps, CAP_OCTETS_PER_FRAME).filter(|v| v.len() >= 4);
    rates.is_none_or(|v| u16::from_le_bytes([v[0], v[1]]) & sf_bit != 0)
        && counts.map_or(channels_per_ase == 1, |v| u32::from(v[0]) & (1 << (channels_per_ase - 1)) != 0)
        && octets
            .is_none_or(|v| (u16::from_le_bytes([v[0], v[1]])..=u16::from_le_bytes([v[2], v[3]])).contains(&p.octets))
}

/// Streaming Audio Contexts for Enable from each device's Available Sink
/// Contexts: the requested contexts available on every device, else
/// Unspecified if that is available on every device, else 0 (none: Enable
/// must wait)
pub fn choose_streaming_contexts(available: &[u16], requested: u16) -> u16 {
    // BAP 1.0.1 5.6.3 / PACS: Enable may only name contexts that are
    // available on the server; Unspecified when the requested ones are not
    // (if Unspecified is available itself)
    let mut common = requested;
    let mut unspecified = CONTEXT_UNSPECIFIED;
    for &a in available {
        common &= a;
        unspecified &= a;
    }
    let chosen = if common != 0 { common } else { unspecified };
    tracing::debug!("LE Audio contexts: requested 0x{requested:04X}, available {available:04X?} -> 0x{chosen:04X}");
    chosen
}

/// Codec Specific Configuration LTVs of an ASE for the plan (sampling
/// frequency, frame duration, channel allocation unless mono, octets per
/// frame, one frame block per SDU)
pub fn codec_config_ltvs(plan: &StreamPlan, cis: &CisPlan) -> Vec<u8> {
    let p = &plan.preset;
    let mut out = Vec::new();
    if let Some(v) = p.vendor {
        // As the reference dongle configures the game codec: vendor sampling frequency and
        // channel allocation, standard octets, no frame duration
        ltv::put(&mut out, v.sampling_ltv, &[sf_hz_to_code(p.sampling_hz)]);
        ltv::put(&mut out, v.allocation_ltv, &cis.allocation().to_le_bytes());
        ltv::put(&mut out, CFG_OCTETS_PER_FRAME, &p.octets.to_le_bytes());
        return out;
    }
    ltv::put(&mut out, CFG_SAMPLING_FREQUENCY, &[sf_hz_to_code(p.sampling_hz)]);
    ltv::put(&mut out, CFG_FRAME_DURATION, &[if p.frame_us == 7500 { 0x00 } else { 0x01 }]);
    let alloc = cis.allocation();
    if alloc != 0 {
        ltv::put(&mut out, CFG_CHANNEL_ALLOCATION, &alloc.to_le_bytes());
    }
    ltv::put(&mut out, CFG_OCTETS_PER_FRAME, &p.octets.to_le_bytes());
    ltv::put(&mut out, CFG_FRAME_BLOCKS_PER_SDU, &[1]);
    out
}

/// Codec Specific Configuration LTVs of a source ASE (as
/// [`codec_config_ltvs`], with the source preset); empty without a source
/// plan
pub fn source_codec_config_ltvs(plan: &StreamPlan, dir: &SourceDir) -> Vec<u8> {
    let Some(s) = &plan.source else { return Vec::new() };
    let p = &s.preset;
    let mut out = Vec::new();
    ltv::put(&mut out, CFG_SAMPLING_FREQUENCY, &[sf_hz_to_code(p.sampling_hz)]);
    ltv::put(&mut out, CFG_FRAME_DURATION, &[if p.frame_us == 7500 { 0x00 } else { 0x01 }]);
    if dir.allocation != 0 {
        ltv::put(&mut out, CFG_CHANNEL_ALLOCATION, &dir.allocation.to_le_bytes());
    }
    ltv::put(&mut out, CFG_OCTETS_PER_FRAME, &dir.octets.to_le_bytes());
    ltv::put(&mut out, CFG_FRAME_BLOCKS_PER_SDU, &[1]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::defs::*;
    use crate::pacs_ascs::{ConfigQos, cp_config_qos, parse_pac_records};

    /// The emulator's sink PAC record (tools/emu/le_audio/bap.py): LC3
    /// 16/24/32/48 kHz, 7.5 + 10 ms, 26-155 octets, `channels` (bit n =
    /// n+1 channels)
    fn emu_pacs(channels: u8) -> Vec<PacRecord> {
        let mut caps = Vec::new();
        ltv::put(&mut caps, CAP_SAMPLING_FREQUENCIES, &0x00B4u16.to_le_bytes());
        ltv::put(&mut caps, CAP_FRAME_DURATIONS, &[0x03]);
        ltv::put(&mut caps, CAP_CHANNEL_COUNTS, &[channels]);
        ltv::put(&mut caps, CAP_OCTETS_PER_FRAME, &[26, 0, 155, 0]);
        ltv::put(&mut caps, CAP_MAX_FRAMES_PER_SDU, &[1]);
        let mut v = vec![1, CODING_FORMAT_LC3, 0, 0, 0, 0, caps.len() as u8];
        v.extend_from_slice(&caps);
        v.push(0);
        parse_pac_records(&v).unwrap()
    }

    const CONTEXTS: u16 = CONTEXT_MEDIA | CONTEXT_UNSPECIFIED | CONTEXT_CONVERSATIONAL | CONTEXT_GAME;

    /// A sink of emu_le_audio_sink.py's LAYOUTS: (locations, sink ASEs,
    /// channel counts)
    fn sink(id: u32, locations: u32, ases: u8, channels: u8) -> PlanDevice {
        PlanDevice {
            id,
            name: format!("sink {id}"),
            acl: 0x40 + id as u16,
            sink_pacs: emu_pacs(channels),
            sink_locations: locations,
            available_sink_contexts: CONTEXTS,
            ases: (1..=ases).map(|i| Ase { id: i, ..Ase::default() }).collect(),
            ..PlanDevice::default()
        }
    }

    /// The emulator's microphone (emu_le_audio_sink.py --mic): Source PAC
    /// LC3 16 + 32 kHz, 10 ms, 1 channel, 40-80 octets; source ASE 3;
    /// Conversational available
    fn with_mic(mut d: PlanDevice, location: u32) -> PlanDevice {
        let mut pacs = emu_pacs(0x01);
        pacs[0].caps.sampling_frequencies = SF_BIT_16000 | SF_BIT_32000;
        pacs[0].caps.frame_durations = FD_BIT_10000US;
        pacs[0].caps.min_octets = 40;
        pacs[0].caps.max_octets = 80;
        d.source_pacs = pacs;
        d.source_locations = location;
        d.available_source_contexts = CONTEXT_CONVERSATIONAL | CONTEXT_UNSPECIFIED;
        d.ases.push(Ase { id: 3, sink: false, ..Ase::default() });
        d
    }

    fn conversational() -> StreamRequest {
        StreamRequest { conversational: true, ..StreamRequest::default() }
    }

    #[test]
    fn lists_the_presets_every_devices_pac_records_allow() {
        let table = PresetTable::new();
        let mut left = with_mic(sink(1, LOCATION_FRONT_LEFT, 1, 0x01), LOCATION_FRONT_LEFT);
        let right = sink(2, LOCATION_FRONT_RIGHT, 1, 0x01);
        let (sinks, mics) = supported_presets(&[left.clone(), right.clone()], &table);
        assert!(sinks.contains(&"48_6_2".to_owned()) && sinks.contains(&"48_3_gr".to_owned()));
        assert!(!sinks.iter().any(|n| n.ends_with("_gs")));
        // 16 + 32 kHz, 10 ms, 40-80 octets
        assert_eq!(mics, ["16_2_1", "32_2_1", "32_2_gs"]);
        // A device that takes less narrows the list for the group
        left.sink_pacs[0].caps.sampling_frequencies = SF_BIT_16000 | SF_BIT_32000;
        let (sinks, _) = supported_presets(&[left, right], &table);
        assert!(sinks.iter().all(|n| n.starts_with("16_") || n.starts_with("32_")), "{sinks:?}");
        assert!(supported_presets(&[], &table).0.is_empty());
    }

    /// Sink PAC records of a gaming headset: LC3 as the emulator's, the
    /// vendor marker (codec 0xFFFF, no capabilities) and the game codec (48
    /// kHz, `channels`, 20-500 octets, Game), as BNC500 / Ace 3 list them
    fn vendor_pacs(channels: u8) -> Vec<PacRecord> {
        let mut pacs = emu_pacs(0x03);
        pacs.extend(parse_pac_records(&[1, 0xFF, 0x0A, 0x00, 0xFF, 0xFF, 0, 0]).unwrap());
        let game = [
            1, 0xFF, 0x0A, 0x00, 0x02, 0x00, 0x0D, 0x03, 0x01, 0x80, 0x00, 0x02, 0x03, channels, 0x05, 0x04, 0x14,
            0x00, 0xF4, 0x01, 0x04, 0x03, 0x01, 0x08, 0x00,
        ];
        pacs.extend(parse_pac_records(&game).unwrap());
        pacs
    }

    fn with_game_codec() -> PresetTable {
        let mut t = PresetTable::new();
        for p in crate::presets::game_presets() {
            t.add(p);
        }
        t
    }

    #[test]
    fn game_mode_is_planned_by_name_only_and_configured_as_the_reference_dongle_does() {
        let table = with_game_codec();
        let mut headphones = sink(1, LOCATION_FRONT_LEFT | LOCATION_FRONT_RIGHT, 2, 0x03);
        headphones.sink_pacs = vendor_pacs(0x03);
        // Listed among the device's presets (to choose it), never planned
        // on its own
        assert!(supported_presets(std::slice::from_ref(&headphones), &table).0.iter().any(|n| n == "game_48"));
        let auto = plan_stream(std::slice::from_ref(&headphones), &StreamRequest::default(), &table, EMU_ISO);
        assert!(!auto.is_ok_and(|p| p.preset.vendor.is_some()));
        let request = StreamRequest {
            preset_order: vec!["game_48".into()],
            prefer_two_channel_ase: false,
            // Media asked (the usual): Game Mode streams with Game anyway
            contexts: CONTEXT_MEDIA,
            ..StreamRequest::default()
        };
        let p = plan_stream(std::slice::from_ref(&headphones), &request, &table, EMU_ISO).unwrap();
        assert_eq!(p.preset.name, "game_48");
        assert_eq!(p.preset.codec_id(), [0xFF, 0x0A, 0x00, 0x02, 0x00]);
        assert_eq!(p.preset.sdu_interval_us(), 5000);
        assert_eq!(p.contexts, CONTEXT_GAME);
        // The reference dongle's Config Codec: one ASE, both locations, one 205-octet
        // frame per SDU, CIS 0x40
        assert_eq!(p.cis.len(), 1);
        assert_eq!(p.cis[0].cis_id, 0x40);
        // Both sides in its one frame: 2 channels
        assert_eq!(p.describe(), "Game Mode 48 kHz 5 ms 205 octets (328 kbps for both ch), 2 ch over 1 CIS, game_48");
        assert_eq!(p.sink_kbps(), 328);
        assert_eq!(p.cis[0].sdu_len(p.preset.octets), 205);
        assert_eq!(
            codec_config_ltvs(&p, &p.cis[0]),
            [0x02, 0x81, 0x08, 0x05, 0x83, 3, 0, 0, 0, 0x03, 0x04, 0xCD, 0x00]
        );
        // A device without the game codec record: no plan
        let lc3_only = sink(1, LOCATION_FRONT_LEFT | LOCATION_FRONT_RIGHT, 2, 0x03);
        assert!(plan_stream(&[lc3_only], &request, &table, EMU_ISO).is_err());
        // Earbuds of one channel each (Ace 3)
        let mut left = sink(1, LOCATION_FRONT_LEFT, 1, 0x01);
        left.sink_pacs = vendor_pacs(0x01);
        let mut right = sink(2, LOCATION_FRONT_RIGHT, 1, 0x01);
        right.sink_pacs = vendor_pacs(0x01);
        let p = plan_stream(&[left, right], &request, &table, EMU_ISO).unwrap();
        assert_eq!(
            layout(&p),
            vec![
                (1, 1, 0x40, vec![(LOCATION_FRONT_LEFT, ChannelSource::Left)]),
                (2, 1, 0x41, vec![(LOCATION_FRONT_RIGHT, ChannelSource::Right)])
            ]
        );
        // ... get the one-channel form, as the reference dongle sends it to them: 108
        // octets per 6.25 ms and earbud, presentation delay 13 ms
        assert_eq!(p.preset.name, crate::presets::GAME_TWS);
        assert_eq!((p.preset.sdu_interval_us(), p.preset.octets, p.presentation_delay_us), (6250, 108, 13000));
        assert_eq!(p.describe(), "Game Mode 48 kHz 6.25 ms 108 octets (138 kbps/ch), 2 ch over 2 CIS, game_48_tws");
        assert_eq!(p.sink_kbps(), 276);
        assert_eq!(p.contexts, CONTEXT_GAME);
        assert_eq!(
            codec_config_ltvs(&p, &p.cis[1]),
            [0x02, 0x81, 0x08, 0x05, 0x83, 2, 0, 0, 0, 0x03, 0x04, 0x6C, 0x00]
        );
        // One device with both locations whose record takes one channel per
        // ASE (Ace 3 as one LE device): two ASEs of the one-channel form
        let mut ace = sink(1, LOCATION_FRONT_LEFT | LOCATION_FRONT_RIGHT, 2, 0x01);
        ace.sink_pacs = vendor_pacs(0x01);
        let p = plan_stream(&[ace], &request, &table, EMU_ISO).unwrap();
        assert_eq!(p.preset.name, crate::presets::GAME_TWS);
        assert_eq!(
            layout(&p),
            vec![
                (1, 1, 0x40, vec![(LOCATION_FRONT_LEFT, ChannelSource::Left)]),
                (1, 2, 0x41, vec![(LOCATION_FRONT_RIGHT, ChannelSource::Right)])
            ]
        );
        // A record of two channels per ASE only: listed and planned
        let mut two = sink(1, LOCATION_FRONT_LEFT | LOCATION_FRONT_RIGHT, 2, 0x03);
        two.sink_pacs = vendor_pacs(0x02);
        assert!(supported_presets(std::slice::from_ref(&two), &table).0.iter().any(|n| n == "game_48"));
        assert_eq!(plan_stream(&[two], &request, &table, EMU_ISO).unwrap().preset.name, "game_48");
        // Listed once, by Game Mode's name
        let listed = supported_presets(std::slice::from_ref(&headphones), &table).0;
        assert!(!listed.iter().any(|n| n == crate::presets::GAME_TWS));
    }

    #[test]
    fn game_mode_is_playback_only_and_the_plan_says_so() {
        let table = with_game_codec();
        let mut headset = with_mic(sink(1, LOCATION_FRONT_LEFT | LOCATION_FRONT_RIGHT, 2, 0x03), LOCATION_FRONT_LEFT);
        headset.sink_pacs = vendor_pacs(0x03);
        let request = StreamRequest {
            preset_order: vec!["game_48".into()],
            sinks_follow_microphone: false,
            conversational: true,
            ..StreamRequest::default()
        };
        let p = plan_stream(&[headset], &request, &table, EMU_ISO).unwrap();
        assert_eq!(p.preset.name, "game_48");
        // No source ASE and no source-only CIS: the CIG has the sink's 5 ms
        // interval only
        assert!(p.source.is_none() && p.cis.len() == 1 && p.cis[0].source_ase.is_none());
        assert_eq!(p.source_note, "Game Mode has no microphone yet");
    }

    const FL: u32 = LOCATION_FRONT_LEFT;
    const FR: u32 = LOCATION_FRONT_RIGHT;
    /// Bumble's virtual controller (LE Read Buffer Size v2)
    const EMU_ISO: IsoLimits = IsoLimits { packet_length: 960, packet_count: 64 };

    fn plan(devices: &[PlanDevice], request: &StreamRequest, iso: IsoLimits) -> Result<StreamPlan, String> {
        plan_stream(devices, request, &PresetTable::new(), iso)
    }

    /// (device, ASE, CIS id, [(allocation, source)]) of every CIS
    type Layout = Vec<(u32, u8, u8, Vec<(u32, ChannelSource)>)>;

    fn layout(p: &StreamPlan) -> Layout {
        p.cis
            .iter()
            .map(|c| {
                (c.device_id, c.ase_id, c.cis_id, c.channels.iter().map(|ch| (ch.allocation, ch.source)).collect())
            })
            .collect()
    }

    use ChannelSource::{Left, Mono, Right};

    #[test]
    fn stereo_one_two_channel_ase() {
        // 'stereo': FL + FR, 2 sink ASEs, 1 or 2 channels per ASE
        let p = plan(&[sink(1, FL | FR, 2, 0x03)], &StreamRequest::default(), EMU_ISO).unwrap();
        assert_eq!(p.preset.name, "48_6_2");
        assert_eq!(layout(&p), vec![(1, 1, 0, vec![(FL, Left), (FR, Right)])]);
        assert_eq!((p.cig_id, p.phy, p.presentation_delay_us), (1, PHY_2M, 40000));
        assert_eq!((p.requested_contexts, p.contexts), (CONTEXT_MEDIA, CONTEXT_MEDIA));
        assert_eq!(p.cis[0].acl, 0x41);
        assert_eq!(p.cis[0].cis_handle, 0xFFFF);
        assert_eq!(p.cis[0].allocation(), 0x03);
        assert_eq!(p.cis[0].sdu_len(p.preset.octets), 310);
        assert_eq!(p.channel_count(), 2);
        assert_eq!(p.describe(), "LC3 48 kHz 10 ms 155 octets (124 kbps/ch), 2 ch over 1 CIS, 48_6_2");
        assert_eq!(p.sink_kbps(), 248);

        // Not preferred: one ASE per channel
        let request = StreamRequest { prefer_two_channel_ase: false, ..StreamRequest::default() };
        let p = plan(&[sink(1, FL | FR, 2, 0x03)], &request, EMU_ISO).unwrap();
        assert_eq!(layout(&p), vec![(1, 1, 0, vec![(FL, Left)]), (1, 2, 1, vec![(FR, Right)])]);
    }

    #[test]
    fn two_ase() {
        // 'two-ase': FL + FR, 2 sink ASEs, 1 channel per ASE
        let p = plan(&[sink(1, FL | FR, 2, 0x01)], &StreamRequest::default(), EMU_ISO).unwrap();
        assert_eq!(p.preset.name, "48_6_2");
        assert_eq!(layout(&p), vec![(1, 1, 0, vec![(FL, Left)]), (1, 2, 1, vec![(FR, Right)])]);
        assert_eq!(p.describe(), "LC3 48 kHz 10 ms 155 octets (124 kbps/ch), 2 ch over 2 CIS, 48_6_2");
    }

    #[test]
    fn earbuds() {
        // 'earbuds': two devices, FL and FR, one ASE each
        let devices = [sink(1, FL, 1, 0x01), sink(2, FR, 1, 0x01)];
        let p = plan(&devices, &StreamRequest::default(), EMU_ISO).unwrap();
        assert_eq!(p.preset.name, "48_6_2");
        assert_eq!(layout(&p), vec![(1, 1, 0, vec![(FL, Left)]), (2, 1, 1, vec![(FR, Right)])]);
        assert_eq!((p.cis[0].acl, p.cis[1].acl), (0x41, 0x42));
    }

    #[test]
    fn missing_earbud_gets_the_downmix() {
        // Only the left earbud: its channel carries the downmix
        let p = plan(&[sink(1, FL, 1, 0x01)], &StreamRequest::default(), EMU_ISO).unwrap();
        assert_eq!(layout(&p), vec![(1, 1, 0, vec![(FL, Mono)])]);
        assert_eq!(codec_config_ltvs(&p, &p.cis[0]), [2, 1, 8, 2, 2, 1, 5, 3, 1, 0, 0, 0, 3, 4, 155, 0, 2, 5, 1]);
    }

    #[test]
    fn mono_and_no_location() {
        // 'mono' (no location) with --le-preset 16_2_1
        let request = StreamRequest { preset_order: vec!["16_2_1".into()], ..StreamRequest::default() };
        let p = plan(&[sink(1, 0, 1, 0x01)], &request, EMU_ISO).unwrap();
        assert_eq!(p.preset.name, "16_2_1");
        assert_eq!(layout(&p), vec![(1, 1, 0, vec![(LOCATION_MONO, Mono)])]);
        assert_eq!(p.describe(), "LC3 16 kHz 10 ms 40 octets (32 kbps/ch), 1 ch over 1 CIS, 16_2_1");
        // No Audio_Channel_Allocation for a mono ASE
        assert_eq!(codec_config_ltvs(&p, &p.cis[0]), [2, 1, 3, 2, 2, 1, 3, 4, 40, 0, 2, 5, 1]);

        // No location, but 2 channels per ASE: still one mono channel
        let p = plan(&[sink(1, 0, 2, 0x03)], &StreamRequest::default(), EMU_ISO).unwrap();
        assert_eq!(layout(&p), vec![(1, 1, 0, vec![(LOCATION_MONO, Mono)])]);
        // Front Left + Right, but one 1-channel ASE: mono (renders the downmix)
        let p = plan(&[sink(1, FL | FR, 1, 0x01)], &StreamRequest::default(), EMU_ISO).unwrap();
        assert_eq!(layout(&p), vec![(1, 1, 0, vec![(LOCATION_MONO, Mono)])]);
        // A location other than FL / FR counts as none
        let p = plan(&[sink(1, 0x0000_0004, 1, 0x01)], &StreamRequest::default(), EMU_ISO).unwrap();
        assert_eq!(layout(&p), vec![(1, 1, 0, vec![(LOCATION_MONO, Mono)])]);
    }

    #[test]
    fn sdu_too_large_for_the_iso_packet() {
        // 2 x 155 + 4 > 251: two 1-channel ASEs instead
        let iso = IsoLimits { packet_length: 251, packet_count: 8 };
        let p = plan(&[sink(1, FL | FR, 2, 0x03)], &StreamRequest::default(), iso).unwrap();
        assert_eq!(p.preset.name, "48_6_2");
        assert_eq!(layout(&p), vec![(1, 1, 0, vec![(FL, Left)]), (1, 2, 1, vec![(FR, Right)])]);
        // Only one ASE: one mono channel
        let p = plan(&[sink(1, FL | FR, 1, 0x03)], &StreamRequest::default(), iso).unwrap();
        assert_eq!(layout(&p), vec![(1, 1, 0, vec![(LOCATION_MONO, Mono)])]);
        // 155 + 4 > 158: the next preset (48_4_2, 120 octets) fits
        let iso = IsoLimits { packet_length: 158, packet_count: 8 };
        let p = plan(&[sink(1, FL, 1, 0x01)], &StreamRequest::default(), iso).unwrap();
        assert_eq!(p.preset.name, "48_4_2");
        // Nothing fits
        let iso = IsoLimits { packet_length: 40, packet_count: 8 };
        assert_eq!(
            plan(&[sink(1, FL | FR, 2, 0x03)], &StreamRequest::default(), iso),
            Err("no LC3 configuration of the devices fits the adapter's ISO packets (40 bytes)".into())
        );
    }

    #[test]
    fn more_cis_than_possible() {
        // Three stereo devices with one ASE per channel: 6 CIS > 4
        let request = StreamRequest { prefer_two_channel_ase: false, ..StreamRequest::default() };
        let devices = [sink(1, FL | FR, 2, 0x01), sink(2, FL | FR, 2, 0x01), sink(3, FL | FR, 2, 0x01)];
        assert_eq!(
            plan(&devices, &request, EMU_ISO),
            Err("the group needs more CIS than the adapter can take (4)".into())
        );
        // Two of them: 4 CIS, the most there may be
        let p = plan(&devices[..2], &request, EMU_ISO).unwrap();
        assert_eq!(p.cis.len(), 4);
        assert_eq!(p.cis.iter().map(|c| c.cis_id).collect::<Vec<_>>(), [0, 1, 2, 3]);
        // Fewer ISO buffers than CIS
        let iso = IsoLimits { packet_length: 960, packet_count: 1 };
        assert_eq!(
            plan(&[sink(1, FL | FR, 2, 0x01)], &StreamRequest::default(), iso),
            Err("the group needs more CIS than the adapter can take (1)".into())
        );
    }

    #[test]
    fn refusals() {
        let request = StreamRequest::default();
        assert_eq!(plan(&[], &request, EMU_ISO), Err("no device".into()));
        assert_eq!(
            plan(&[sink(1, FL | FR, 2, 0x03)], &request, IsoLimits { packet_length: 0, packet_count: 0 }),
            Err("the Bluetooth adapter reports no ISO data buffers (no LE Audio / CIS support)".into())
        );
        let mut no_ase = sink(2, FL, 1, 0x01);
        no_ase.ases[0].sink = false;
        no_ase.name = "AA:BB:CC:DD:EE:FF".into();
        assert_eq!(
            plan(&[sink(1, FL, 1, 0x01), no_ase], &request, EMU_ISO),
            Err("AA:BB:CC:DD:EE:FF: no sink ASE (not an LE Audio sink?)".into())
        );
        // 44.1 kHz only
        let mut odd = sink(1, FL, 1, 0x01);
        odd.sink_pacs[0].caps.sampling_frequencies = SF_BIT_44100;
        assert_eq!(
            plan(&[odd], &request, EMU_ISO),
            Err("no LC3 configuration supported by all devices (sink PAC records)".into())
        );
        // Unknown preset names are skipped
        let request = StreamRequest { preset_order: vec!["nope".into(), "24_2_2".into()], ..request };
        assert_eq!(plan(&[sink(1, FL, 1, 0x01)], &request, EMU_ISO).unwrap().preset.name, "24_2_2");
    }

    #[test]
    fn octet_range_and_frame_duration() {
        // 7.5 ms not supported: the 10 ms 48_2_gr after 48_3_gr
        let mut d = sink(1, FL | FR, 1, 0x03);
        d.sink_pacs[0].caps.frame_durations = FD_BIT_10000US;
        let request = StreamRequest {
            preset_order: vec!["48_3_gr".into(), "48_2_gr".into()],
            contexts: CONTEXT_GAME,
            target_phy: PHY_2M,
            prefer_two_channel_ase: true,
            ..StreamRequest::default()
        };
        let p = plan(&[d.clone()], &request, EMU_ISO).unwrap();
        assert_eq!(p.preset.name, "48_2_gr");
        assert_eq!(p.presentation_delay_us, 10000);
        // Octets above the PAC's maximum
        d.sink_pacs[0].caps.max_octets = 120;
        let p = plan(&[d.clone()], &StreamRequest::default(), EMU_ISO).unwrap();
        assert_eq!(p.preset.name, "48_4_2");
        // max_octets 0: no octet limit
        d.sink_pacs[0].caps.max_octets = 0;
        d.sink_pacs[0].caps.min_octets = 200;
        assert_eq!(plan(&[d], &StreamRequest::default(), EMU_ISO).unwrap().preset.name, "48_6_2");
    }

    #[test]
    fn streaming_contexts() {
        let m = CONTEXT_MEDIA;
        let u = CONTEXT_UNSPECIFIED;
        let c = CONTEXT_CONVERSATIONAL;
        let g = CONTEXT_GAME;
        assert_eq!(choose_streaming_contexts(&[m | u, m], m), m);
        assert_eq!(choose_streaming_contexts(&[m | u | g], g | m), g | m);
        assert_eq!(choose_streaming_contexts(&[m | u, m | g], g | m), m);
        // Game not available: Unspecified if every device has it
        assert_eq!(choose_streaming_contexts(&[m | u, u], g), u);
        assert_eq!(choose_streaming_contexts(&[m | u, m], g), 0);
        assert_eq!(choose_streaming_contexts(&[m, c], m), 0);
        assert_eq!(choose_streaming_contexts(&[0], m), 0);
        assert_eq!(choose_streaming_contexts(&[], m), m);

        // In the plan
        let mut d = sink(1, FL, 1, 0x01);
        d.available_sink_contexts = u | c;
        let p = plan(&[d.clone()], &StreamRequest::default(), EMU_ISO).unwrap();
        assert_eq!((p.requested_contexts, p.contexts), (m, u));
        d.available_sink_contexts = 0;
        let p = plan(&[d], &StreamRequest::default(), EMU_ISO).unwrap();
        assert_eq!(p.contexts, 0);
    }

    /// Config QoS as bt-host's BAP procedure builds it from the plan (v1
    /// Unicast::set_phase ConfigQos, QoS within the server's preferences)
    fn qos(p: &StreamPlan, c: &CisPlan, framing: u8, latency_ms: u16) -> ConfigQos {
        ConfigQos {
            ase_id: c.ase_id,
            cig_id: p.cig_id,
            cis_id: c.cis_id,
            sdu_interval_us: p.preset.sdu_interval_us(),
            framing,
            phy: p.phy,
            max_sdu: c.sdu_len(p.preset.octets),
            rtn: p.preset.rtn,
            max_transport_latency_ms: latency_ms,
            presentation_delay_us: p.presentation_delay_us,
        }
    }

    /// Golden bytes, derived by hand from v1's codec_config_ltvs() and
    /// Unicast's Config Codec / Config QoS PDUs (le_audio_bap.cpp)
    #[test]
    fn golden_codec_config_and_qos() {
        // stereo: 48_6_2, one 2-channel ASE
        let p = plan(&[sink(1, FL | FR, 2, 0x03)], &StreamRequest::default(), EMU_ISO).unwrap();
        let cfg = codec_config_ltvs(&p, &p.cis[0]);
        assert_eq!(
            cfg,
            [
                0x02, 0x01, 0x08, // Sampling_Frequency 48 kHz
                0x02, 0x02, 0x01, // Frame_Duration 10 ms
                0x05, 0x03, 0x03, 0x00, 0x00, 0x00, // Audio_Channel_Allocation FL | FR
                0x03, 0x04, 0x9B, 0x00, // Octets_Per_Codec_Frame 155
                0x02, 0x05, 0x01, // Codec_Frame_Blocks_Per_SDU 1
            ]
        );
        let pdu = crate::pacs_ascs::cp_config_codec(&[crate::pacs_ascs::ConfigCodec {
            ase_id: p.cis[0].ase_id,
            target_latency: p.preset.target_latency,
            target_phy: p.phy,
            codec_id: [CODING_FORMAT_LC3, 0, 0, 0, 0],
            config: cfg,
        }]);
        assert_eq!(&pdu[..11], [0x01, 0x01, 0x01, 0x03, 0x02, 0x06, 0, 0, 0, 0, 19]);
        assert_eq!(
            cp_config_qos(&[qos(&p, &p.cis[0], 0, p.preset.max_transport_latency_ms)]),
            [
                0x02, 0x01, // Config QoS, 1 ASE
                0x01, 0x01, 0x00, // ASE 1, CIG 1, CIS 0
                0x10, 0x27, 0x00, // SDU interval 10000 us
                0x00, 0x02, // unframed, 2M PHY
                0x36, 0x01, // max SDU 310
                0x0D, // RTN 13
                0x64, 0x00, // max transport latency 100 ms
                0x40, 0x9C, 0x00, // presentation delay 40000 us
            ]
        );

        // earbuds with GMAP 48_3_gr (tools/emu/le_audio_tests/tmap_gmap.py:
        // "SDU interval 7500 us, max SDU 90, RTN 1, latency 15 ms,
        // presentation delay 10000 us")
        let request =
            StreamRequest { preset_order: vec!["48_3_gr".into()], contexts: CONTEXT_GAME, ..StreamRequest::default() };
        let p = plan(&[sink(1, FL, 1, 0x01), sink(2, FR, 1, 0x01)], &request, EMU_ISO).unwrap();
        assert_eq!(p.describe(), "LC3 48 kHz 7.5 ms 90 octets (96 kbps/ch), 2 ch over 2 CIS, 48_3_gr");
        assert_eq!(p.preset.target_latency, TARGET_LATENCY_LOW);
        assert_eq!(codec_config_ltvs(&p, &p.cis[0]), [2, 1, 8, 2, 2, 0, 5, 3, 1, 0, 0, 0, 3, 4, 90, 0, 2, 5, 1]);
        assert_eq!(codec_config_ltvs(&p, &p.cis[1]), [2, 1, 8, 2, 2, 0, 5, 3, 2, 0, 0, 0, 3, 4, 90, 0, 2, 5, 1]);
        assert_eq!(
            cp_config_qos(&[qos(&p, &p.cis[1], 0, p.preset.max_transport_latency_ms)]),
            [0x02, 0x01, 0x01, 0x01, 0x01, 0x4C, 0x1D, 0x00, 0x00, 0x02, 90, 0x00, 0x01, 15, 0x00, 0x10, 0x27, 0x00]
        );
    }

    #[test]
    fn no_source_direction_unless_asked() {
        let p = plan(&[with_mic(sink(1, FL | FR, 2, 0x03), FL)], &StreamRequest::default(), EMU_ISO).unwrap();
        assert_eq!(p.source, None);
        assert_eq!(p.source_note, "");
        assert!(p.cis.iter().all(|c| c.source_ase.is_none()));
        assert_eq!(p.ases().len(), 1);
        assert_eq!(p.describe_source(), None);
    }

    #[test]
    fn conversational_headset() {
        // 'mic-stereo': one 2-channel sink ASE, the mic on the same CIS
        // The sinks take the microphone's preset (issue #641)
        let follows = plan(&[with_mic(sink(1, FL | FR, 2, 0x03), FL)], &conversational(), EMU_ISO).unwrap();
        assert_eq!(follows.describe(), "LC3 32 kHz 10 ms 80 octets (64 kbps/ch), 2 ch over 1 CIS, 32_2_2");
        assert_eq!(follows.source.as_ref().unwrap().preset.name, "32_2_2");
        assert_eq!(layout(&follows), vec![(1, 1, 0, vec![(FL, Left), (FR, Right)])]);
        // Unless told otherwise (an explicit preset, a GMAP UGT with the
        // Source feature): the media preset
        let keep = StreamRequest { sinks_follow_microphone: false, ..conversational() };
        let p = plan(&[with_mic(sink(1, FL | FR, 2, 0x03), FL)], &keep, EMU_ISO).unwrap();
        assert_eq!(p.preset.name, "48_6_2");
        assert_eq!(layout(&p), vec![(1, 1, 0, vec![(FL, Left), (FR, Right)])]);
        let s = p.source.as_ref().unwrap();
        // 48_6_2 is high reliability: so is the microphone (one latency
        // class per CIG, issue #86)
        assert_eq!((s.preset.name.as_str(), s.preset.rtn, s.preset.max_transport_latency_ms), ("32_2_2", 13, 95));
        // Developer > Debug's microphone preset is taken as it is
        let exact =
            StreamRequest { source_preset_order: vec!["32_2_1".into()], source_preset_exact: true, ..keep.clone() };
        let d = with_mic(sink(1, FL | FR, 2, 0x03), FL);
        assert_eq!(plan(&[d], &exact, EMU_ISO).unwrap().source.unwrap().preset.name, "32_2_1");
        assert_eq!((s.requested_contexts, s.contexts), (CONTEXT_CONVERSATIONAL, CONTEXT_CONVERSATIONAL));
        assert_eq!(s.presentation_delay_us, 40000);
        assert_eq!(p.cis[0].source_ase, Some(SourceDir { ase_id: 3, channels: 1, allocation: FL, octets: 80 }));
        assert_eq!(p.cis[0].source_ase.unwrap().sdu_len(), 80);
        // The sink ASEs name Conversational alone (issue #86: Media |
        // Conversational rejected by EarFun earbuds)
        assert_eq!((p.requested_contexts, p.contexts), (CONTEXT_CONVERSATIONAL, CONTEXT_CONVERSATIONAL));
        assert_eq!(
            p.ases(),
            [
                PlannedAse { device_id: 1, ase_id: 1, cis: 0, sink: true },
                PlannedAse { device_id: 1, ase_id: 3, cis: 0, sink: false }
            ]
        );
        assert!(p.has_ase(1, 3) && !p.has_ase(1, 2) && !p.has_ase(2, 3));
        assert_eq!(p.sink_cis().count(), 1);
        assert_eq!(p.source_cis().count(), 1);
        assert_eq!(p.describe(), "LC3 48 kHz 10 ms 155 octets (124 kbps/ch), 2 ch over 1 CIS, 48_6_2");
        assert_eq!(
            p.describe_source().unwrap(),
            "microphone: LC3 32 kHz 10 ms 80 octets (64 kbps), 1 ch over 1 CIS, 32_2_2"
        );
        assert_eq!(
            source_codec_config_ltvs(&p, &p.cis[0].source_ase.unwrap()),
            [2, 1, 6, 2, 2, 1, 5, 3, 1, 0, 0, 0, 3, 4, 80, 0, 2, 5, 1]
        );
        // A microphone with both locations: the one its CIS carries, Front
        // Left first (issue #641: no Channel Allocation before)
        let p = plan(&[with_mic(sink(1, FL | FR, 2, 0x03), FL | FR)], &keep, EMU_ISO).unwrap();
        let dir = p.cis[0].source_ase.unwrap();
        assert_eq!(dir.allocation, FL);
        assert_eq!(source_codec_config_ltvs(&p, &dir), [2, 1, 6, 2, 2, 1, 5, 3, 1, 0, 0, 0, 3, 4, 80, 0, 2, 5, 1]);
    }

    #[test]
    fn game_duplex_uses_smaller_playback_preset_when_needed() {
        let mut device = with_mic(sink(1, FL | FR, 2, 0x03), FL);
        device.sink_pacs[0].caps.frame_durations |= FD_BIT_7500US;
        device.source_pacs[0].caps.frame_durations |= FD_BIT_7500US;
        device.source_pacs[0].caps.min_octets = 30;
        // No rate chosen for the microphone (LC3 LL), or the duplex one
        let request = game_duplex();
        let chosen = StreamRequest { source_rate: Some(16000), ..game_duplex() };
        assert_eq!(
            plan(std::slice::from_ref(&device), &request, EMU_ISO).unwrap(),
            plan(std::slice::from_ref(&device), &chosen, EMU_ISO).unwrap()
        );
        for (max_octets, expected) in [(117, "48_5_1"), (90, "48_3_1")] {
            device.sink_pacs[0].caps.max_octets = max_octets;
            let p = plan(std::slice::from_ref(&device), &request, EMU_ISO).unwrap();
            assert_eq!((p.preset.name.as_str(), p.contexts), (expected, CONTEXT_GAME));
            assert!(request.planned_duplex(&p));
            let mic = p.source.unwrap();
            assert_eq!((mic.preset.name.as_str(), mic.contexts), ("16_1_1", CONTEXT_CONVERSATIONAL));
        }
    }

    /// A conversational request with the Game duplex presets, as
    /// TMAP / GMAP asks for them
    fn game_duplex() -> StreamRequest {
        StreamRequest {
            duplex_sinks: Some(DuplexSinks {
                presets: vec!["48_5_1".into(), "48_3_1".into()],
                contexts: CONTEXT_GAME,
                source_rate: 16000,
                source_preset: None,
                one_cis: false,
            }),
            ..conversational()
        }
    }

    #[test]
    fn one_cis_per_device_takes_the_first_preset_that_fits() {
        // A 251-byte ISO buffer: 2 x 155 octets do not fit one packet
        let iso = IsoLimits { packet_length: 251, packet_count: 8 };
        let headset = sink(1, FL | FR, 2, 0x03);
        let p = plan(std::slice::from_ref(&headset), &StreamRequest::default(), iso).unwrap();
        assert_eq!((p.preset.name.as_str(), p.cis.len()), ("48_6_2", 2));
        assert!(p.splits_a_device());
        // After that failed: 48_4_2, 2 x 120 octets over one CIS
        let one = StreamRequest { one_cis_per_device: true, ..StreamRequest::default() };
        let p = plan(std::slice::from_ref(&headset), &one, iso).unwrap();
        assert_eq!((p.preset.name.as_str(), p.cis.len()), ("48_4_2", 1));
        assert!(!p.splits_a_device());
        assert_eq!(layout(&p), vec![(1, 1, 0, vec![(FL, Left), (FR, Right)])]);
        // No 2-channel ASE: one ASE per channel is all there is
        let per_channel = sink(1, FL | FR, 2, 0x01);
        let usual = plan(std::slice::from_ref(&per_channel), &StreamRequest::default(), iso).unwrap();
        assert_eq!(plan(std::slice::from_ref(&per_channel), &one, iso).unwrap(), usual);
        // No preset whose two channels fit: the usual plan
        let small = IsoLimits { packet_length: 60, packet_count: 8 };
        let usual = plan(std::slice::from_ref(&headset), &StreamRequest::default(), small).unwrap();
        assert!(usual.splits_a_device());
        assert_eq!(plan(std::slice::from_ref(&headset), &one, small).unwrap(), usual);
        // Earbuds (a CIS each) are not split devices
        let buds = [sink(1, FL, 1, 0x01), sink(2, FR, 1, 0x01)];
        let usual = plan(&buds, &StreamRequest::default(), iso).unwrap();
        assert!(!usual.splits_a_device());
        assert_eq!(plan(&buds, &one, iso).unwrap(), usual);
    }

    #[test]
    fn game_duplex_falls_back_to_the_usual_plan() {
        // What the same request gives without the duplex presets
        let usual = |d: &PlanDevice, r: &StreamRequest| {
            plan(std::slice::from_ref(d), &StreamRequest { duplex_sinks: None, ..r.clone() }, EMU_ISO).unwrap()
        };
        let request = game_duplex();

        // The sinks take neither preset (no 7.5 ms frames): they follow the
        // microphone, Conversational on both directions
        let mut device = with_mic(sink(1, FL | FR, 2, 0x03), FL);
        device.sink_pacs[0].caps.frame_durations = FD_BIT_10000US;
        let p = plan(std::slice::from_ref(&device), &request, EMU_ISO).unwrap();
        assert_eq!(p, usual(&device, &request));
        assert_eq!((p.preset.name.as_str(), p.contexts), ("32_2_2", CONTEXT_CONVERSATIONAL));

        // 7.5 ms on both directions from here on
        device.sink_pacs[0].caps.frame_durations |= FD_BIT_7500US;
        device.source_pacs[0].caps.frame_durations |= FD_BIT_7500US;
        device.source_pacs[0].caps.min_octets = 30;
        assert_eq!(plan(std::slice::from_ref(&device), &request, EMU_ISO).unwrap().preset.name, "48_5_1");

        // Manual Game keeps its exact source preset, even when another
        // preset at the same rate is available.
        let mut manual = request.clone();
        manual.duplex_sinks.as_mut().unwrap().source_preset = Some("16_1_1".into());
        let p = plan(std::slice::from_ref(&device), &manual, EMU_ISO).unwrap();
        assert_eq!((p.contexts, p.source.unwrap().preset.name.as_str()), (CONTEXT_GAME, "16_1_1"));
        let mut no_exact = device.clone();
        no_exact.source_pacs[0].caps.min_octets = 40;
        assert_eq!(plan(std::slice::from_ref(&no_exact), &manual, EMU_ISO).unwrap(), usual(&no_exact, &manual));

        // The microphone is not at the duplex rate: no 16 kHz Source PAC
        let mut no_16k = device.clone();
        no_16k.source_pacs[0].caps.sampling_frequencies = SF_BIT_32000;
        let p = plan(std::slice::from_ref(&no_16k), &request, EMU_ISO).unwrap();
        assert_eq!(p, usual(&no_16k, &request));
        assert_eq!(p.source.as_ref().unwrap().preset.sampling_hz, 32000);
        assert_ne!(p.preset.sampling_hz, 48000);
        // ... or a microphone preset given exactly
        let exact =
            StreamRequest { source_preset_order: vec!["32_1_1".into()], source_preset_exact: true, ..request.clone() };
        assert_eq!(plan(std::slice::from_ref(&device), &exact, EMU_ISO).unwrap(), usual(&device, &exact));
        // ... or another rate chosen for it
        device.source_pacs[0].caps.sampling_frequencies |= SF_BIT_32000;
        let other = StreamRequest { source_rate: Some(32000), ..request.clone() };
        let p = plan(std::slice::from_ref(&device), &other, EMU_ISO).unwrap();
        assert_eq!(p, usual(&device, &other));
        assert_eq!(p.source.as_ref().unwrap().preset.sampling_hz, 32000);

        // ... or asked for one CIS only, and the headset has one channel
        // per ASE (two CIS)
        let mut one_cis = request.clone();
        one_cis.duplex_sinks.as_mut().unwrap().one_cis = true;
        assert_eq!(plan(std::slice::from_ref(&device), &one_cis, EMU_ISO).unwrap().preset.name, "48_5_1");
        let mut two_ases = device.clone();
        two_ases.sink_pacs = emu_pacs(0x01);
        two_ases.sink_pacs[0].caps.frame_durations |= FD_BIT_7500US;
        let p = plan(std::slice::from_ref(&two_ases), &request, EMU_ISO).unwrap();
        assert_eq!((p.preset.name.as_str(), p.sink_cis().count()), ("48_5_1", 2));
        assert_eq!(plan(std::slice::from_ref(&two_ases), &one_cis, EMU_ISO).unwrap(), usual(&two_ases, &one_cis));

        // ... or a stream with the duplex presets failed before
        let refused = StreamRequest { duplex_refused: true, ..request.clone() };
        let p = plan(std::slice::from_ref(&device), &refused, EMU_ISO).unwrap();
        assert_eq!(p, usual(&device, &refused));
        assert!(!refused.planned_duplex(&p));

        // A sink without the Game context available
        let mut no_game = device.clone();
        no_game.available_sink_contexts = CONTEXT_MEDIA | CONTEXT_CONVERSATIONAL;
        assert_eq!(plan(std::slice::from_ref(&no_game), &request, EMU_ISO).unwrap(), usual(&no_game, &request));

        // No microphone in the stream, or none on the device
        let media = StreamRequest { conversational: false, ..request.clone() };
        assert_eq!(plan(std::slice::from_ref(&device), &media, EMU_ISO).unwrap().preset.name, "48_6_2");
        let no_mic = sink(1, FL | FR, 2, 0x03);
        assert_eq!(plan(std::slice::from_ref(&no_mic), &request, EMU_ISO).unwrap(), usual(&no_mic, &request));
    }

    #[test]
    fn sinks_follow_the_microphone() {
        // TWS earbuds, the left one with the microphone: both sinks at the
        // microphone's preset, two CIS
        let devices = [with_mic(sink(1, FL, 1, 0x01), FL), sink(2, FR, 1, 0x01)];
        let p = plan(&devices, &conversational(), EMU_ISO).unwrap();
        assert_eq!(p.describe(), "LC3 32 kHz 10 ms 80 octets (64 kbps/ch), 2 ch over 2 CIS, 32_2_2");
        assert_eq!(p.source.as_ref().unwrap().preset.name, "32_2_2");
        // Without the microphone: the media preset
        let p = plan(&devices, &StreamRequest::default(), EMU_ISO).unwrap();
        assert_eq!(p.preset.name, "48_6_2");
        // A 16 kHz microphone chosen: the sinks follow it
        let request = StreamRequest { source_rate: Some(16000), ..conversational() };
        let p = plan(&devices, &request, EMU_ISO).unwrap();
        assert_eq!((p.preset.name.as_str(), p.source.unwrap().preset.name.as_str()), ("16_2_2", "16_2_2"));
        // Sinks that take none of the microphone's presets: the media one,
        // the microphone as before
        let mut only48 = with_mic(sink(1, FL | FR, 2, 0x03), FL);
        only48.sink_pacs[0].caps.sampling_frequencies = SF_BIT_48000;
        let p = plan(&[only48], &conversational(), EMU_ISO).unwrap();
        assert_eq!((p.preset.name.as_str(), p.source.unwrap().preset.name.as_str()), ("48_6_2", "32_2_2"));
        // Sinks without the rate chosen for the microphone: the next of the
        // microphone's presets for them, the microphone at its rate
        let mut no16 = with_mic(sink(1, FL | FR, 2, 0x03), FL);
        no16.sink_pacs[0].caps.sampling_frequencies = SF_BIT_32000 | SF_BIT_48000;
        let p = plan(&[no16], &request, EMU_ISO).unwrap();
        assert_eq!((p.preset.name.as_str(), p.source.unwrap().preset.name.as_str()), ("32_2_2", "16_2_2"));
    }

    #[test]
    fn conversational_source_presets() {
        // 16 kHz only: 16_2_1 ('mic-mono-16k')
        let mut d = with_mic(sink(1, 0, 1, 0x01), 0);
        d.source_pacs[0].caps.sampling_frequencies = SF_BIT_16000;
        let request =
            StreamRequest { preset_order: vec!["16_2_1".into()], sinks_follow_microphone: false, ..conversational() };
        let p = plan(&[d.clone()], &request, EMU_ISO).unwrap();
        // A low-latency sink preset keeps the low-latency microphone
        assert_eq!(p.source.as_ref().unwrap().preset.name, "16_2_1");
        assert_eq!(p.cis[0].source_ase.unwrap().octets, 40);
        // A 7.5 ms sink preset prefers a 7.5 ms microphone preset when the
        // device has one
        let mut d2 = with_mic(sink(1, FL | FR, 2, 0x03), FL);
        d2.source_pacs[0].caps.frame_durations = FD_BIT_7500US | FD_BIT_10000US;
        d2.source_pacs[0].caps.min_octets = 30;
        let request =
            StreamRequest { preset_order: vec!["48_3_gr".into()], sinks_follow_microphone: false, ..conversational() };
        let p = plan(&[d2.clone()], &request, EMU_ISO).unwrap();
        assert_eq!(p.source.as_ref().unwrap().preset.name, "32_1_1");
        // The GMAP order
        let request = StreamRequest {
            preset_order: vec!["48_3_gr".into()],
            source_preset_order: vec!["32_1_gs".into(), "32_2_gs".into()],
            sinks_follow_microphone: false,
            ..conversational()
        };
        let s = plan(&[d2], &request, EMU_ISO).unwrap().source.unwrap();
        assert_eq!((s.preset.name.as_str(), s.presentation_delay_us, s.preset.rtn), ("32_1_gs", 60000, 1));
        // Nothing the Source PAC allows: no microphone, playback stays
        d.source_pacs[0].caps.sampling_frequencies = SF_BIT_48000;
        let p = plan(&[d.clone()], &conversational(), EMU_ISO).unwrap();
        assert_eq!(p.source, None);
        assert_eq!(p.source_note, "no microphone configuration supported by every device (source PAC records)");
        assert!(p.cis.iter().all(|c| c.source_ase.is_none()));
        assert_eq!(p.requested_contexts, CONTEXT_MEDIA);
        // No source ASE at all
        let p = plan(&[sink(1, FL | FR, 2, 0x03)], &conversational(), EMU_ISO).unwrap();
        assert_eq!(p.source_note, "no device of the group has a source ASE");
    }

    #[test]
    fn microphone_rate_chosen() {
        // The emulator's microphone: 16 and 32 kHz, Auto takes 32 kHz
        let d = with_mic(sink(1, 0, 1, 0x01), 0);
        let s = plan(std::slice::from_ref(&d), &conversational(), EMU_ISO).unwrap().source.unwrap();
        assert_eq!((s.preset.name.as_str(), s.rates.as_slice()), ("32_2_2", &[32000, 16000][..]));
        // 16 kHz chosen
        let request = StreamRequest { source_rate: Some(16000), ..conversational() };
        let s = plan(std::slice::from_ref(&d), &request, EMU_ISO).unwrap().source.unwrap();
        assert_eq!(s.preset.name, "16_2_2");
        assert_eq!(s.rates, [32000, 16000]);
        // A rate the device does not allow: the first that fits
        let request = StreamRequest { source_rate: Some(24000), ..conversational() };
        let s = plan(&[d], &request, EMU_ISO).unwrap().source.unwrap();
        assert_eq!(s.preset.name, "32_2_2");
    }

    #[test]
    fn conversational_earbuds() {
        // 'mic-earbuds': the left earbud has the microphone
        let devices = [with_mic(sink(1, FL, 1, 0x01), FL), sink(2, FR, 1, 0x01)];
        let p = plan(&devices, &conversational(), EMU_ISO).unwrap();
        assert_eq!(layout(&p), vec![(1, 1, 0, vec![(FL, Left)]), (2, 1, 1, vec![(FR, Right)])]);
        assert_eq!(p.cis[0].source_ase.map(|s| s.ase_id), Some(3));
        assert_eq!(p.cis[1].source_ase, None);
        // Sink contexts: Conversational only where every sink has it,
        // else the usual ones, so playback still starts
        let mut right = sink(2, FR, 1, 0x01);
        right.available_sink_contexts = CONTEXT_MEDIA;
        let p = plan(&[devices[0].clone(), right], &conversational(), EMU_ISO).unwrap();
        assert_eq!(p.contexts, CONTEXT_MEDIA);
        assert_ne!(p.requested_contexts & CONTEXT_MEDIA, 0);
        // Both with a microphone: one source per earbud
        let devices = [with_mic(sink(1, FL, 1, 0x01), FL), with_mic(sink(2, FR, 1, 0x01), FR)];
        let p = plan(&devices, &conversational(), EMU_ISO).unwrap();
        assert_eq!(p.source_cis().count(), 2);
        assert_eq!(p.cis[1].source_ase.unwrap().allocation, FR);
        assert_eq!(
            p.describe_source().unwrap(),
            "microphone: LC3 32 kHz 10 ms 80 octets (64 kbps), 2 ch over 2 CIS, 32_2_2"
        );
    }

    #[test]
    fn source_only_member() {
        // A set member with a microphone and no sink ASE: its own CIS, P->C
        // only
        let mut mic = with_mic(sink(2, 0, 0, 0x01), FL);
        mic.ases.retain(|a| !a.sink);
        let devices = [sink(1, FL | FR, 2, 0x03), mic.clone()];
        let p = plan(&devices, &conversational(), EMU_ISO).unwrap();
        assert_eq!(p.cis.len(), 2);
        assert!(p.cis[0].has_sink() && p.cis[0].source_ase.is_none());
        assert!(!p.cis[1].has_sink());
        assert_eq!((p.cis[1].device_id, p.cis[1].cis_id, p.cis[1].acl), (2, 1, 0x42));
        assert_eq!(p.cis[1].source_ase.unwrap().ase_id, 3);
        assert_eq!(p.sink_cis().count(), 1);
        assert_eq!(p.ases().len(), 2);
        assert_eq!(p.channel_count(), 2);
        // Not conversational: such a device is refused as before
        assert_eq!(
            plan(&devices, &StreamRequest::default(), EMU_ISO),
            Err("sink 2: no sink ASE (not an LE Audio sink?)".into())
        );
        // Microphones only
        assert_eq!(plan(&[mic], &conversational(), EMU_ISO), Err("no device of the group has a sink ASE".into()));
        // No CIS left for it: no microphone
        let request = StreamRequest { prefer_two_channel_ase: false, ..conversational() };
        let devices = [sink(1, FL | FR, 2, 0x01), sink(3, FL | FR, 2, 0x01), devices[1].clone()];
        let p = plan(&devices, &request, EMU_ISO).unwrap();
        assert_eq!(p.cis.len(), 4);
        assert_eq!(p.source, None);
        assert_eq!(p.source_note, "1 more CIS for the microphone than the adapter can take (4)");
        // ... and the sinks keep the media preset then
        assert_eq!(p.preset.name, "48_6_2");
    }
}
