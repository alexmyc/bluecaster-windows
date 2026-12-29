//! The application on the BTstack thread ([`btstack_sys::App`]): setup of
//! HCI and the profiles, event handling, the jobs the callers of
//! [`crate::BtHost`] send, and the media sender.
//!
//! Ported from v1's BtStackTransport (btstack_transport.cpp); the comments
//! keep v1's reasons.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use btstack_sys::consts::*;
use btstack_sys::{AclState, App, AvdtpState, HciBackend, HciState, Source, Stack};
use codec::CodecKind;
use codec::caps::{AacCapabilities, AacObjectType, ConfigRequest, Configuration, SbcCapabilities, VendorCapability};
use codec::sbc::{Allocation, ChannelMode};

use crate::bringup::{self, ChipLoader};
use crate::esco_watch::{EscoWatch, Verdict};
use crate::events::{addr_at, addr_str, event_type, hci_error_string, le16, le24, subevent, u8_at};
use crate::l2cap::L2cap;
use crate::le::core::LeCore;
use crate::le::iso_send::TIMER_ISO;
use crate::link_details::{self, LinkTracker};
use crate::link_keys::FileLinkKeyStore;
use crate::media::{MediaPacket, RTP_HEADER_SIZE};
use crate::probe::ProbeReport;
use crate::rfcomm::{Rfcomm, TIMER_RFCOMM};
use crate::sdp_services::SdpServices;
use crate::shared::{CLOSING_AVRCP, CLOSING_HFP, CLOSING_SUSPEND, Shared};
use crate::stats::LinkStats;
use crate::{AfhClassification, Button, ConnectFailure, Controls, DiscoveredDevice, HostEvent, InitFailure, MediaKey};
use crate::{atheros, broadcom, intel, mediatek, qualcomm, realtek_btnic};

pub(crate) type Job = Box<dyn FnOnce(&mut HostApp, &Stack) + Send>;

pub(crate) const TIMER_AFH: u32 = 1;
pub(crate) const TIMER_PLAYBACK: u32 = 2;
/// Read the version again after a Realtek download (HCI was busy)
const TIMER_RTK_VERIFY: u32 = 5;
/// The chip loader's answer timeout (crate::bringup)
const TIMER_LOADER: u32 = 7;
/// One of our link detail commands still unanswered (link_details.rs)
const TIMER_LINK_COMMAND: u32 = 8;
/// The stream's rate after a voice link (crate::esco_watch)
const TIMER_ESCO_WATCH: u32 = 9;
/// Packets waiting on a stream that takes none (crate::stall_watch)
const TIMER_STALL_WATCH: u32 = 10;
/// The keyboards' lights follow Windows' lock keys (crate::hid)
const TIMER_HID_LEDS: u32 = 11;
const RTK_VERIFY_RETRY_MS: u32 = 100;
const RTK_VERIFY_TRIES: u8 = 20;
/// Each L2CAP packet starts with a 4-byte header
const L2CAP_HEADER_SIZE: usize = 4;

/// One radio reading per tick (RSSI and the AFH map in turn)
const AFH_TICK_MS: u32 = 2500;
/// Re-survey the Wi-Fi every 30 s
const AFH_CLASSIFY_EVERY_TICKS: u32 = 12;
/// How long an active A2DP stream runs before releasing a persisted AFH
/// warm-seed back to autonomous controller channel assessment.
const WARM_SEED_RELEASE_AFTER: Duration = Duration::from_secs(45);
/// Classic ACL HCI QoS Setup latency (us) for active A2DP streams: 10 ms
/// (16 slots) gives the baseband scheduler higher A2DP priority / tighter Tpoll.
const A2DP_QOS_LATENCY_US: u32 = 10_000;
const PLAYBACK_TICK_MS: u32 = 1000;
/// No audio for ~2 s = paused
const PLAYBACK_IDLE_TICKS: u32 = 2;
/// Let the player react to a button before the capture check takes over
const PLAYBACK_HOLD: Duration = Duration::from_millis(3000);
/// One volume command at a time; a lost response must not block for good
const VOLUME_RESPONSE_TIMEOUT: Duration = Duration::from_millis(1000);
/// The shared radio's LE scan, in 0.625 ms units: 160 ms interval, 10 ms window
const SHARED_RADIO_SCAN_INTERVAL: u16 = 0x0100;
const SHARED_RADIO_SCAN_WINDOW: u16 = 0x0010;

/// What the BTstack thread needs to set up HCI
pub(crate) struct Setup {
    /// No adapter of our own to set up (H4 over TCP, or the shared radio)
    pub virtual_controller: bool,
    /// The shared radio: one LE peripheral of Windows' on this adapter
    pub shared_radio: bool,
    pub link_key_file: Option<PathBuf>,
    pub firmware_dir: PathBuf,
    pub realtek_pid: u16,
    /// Realtek firmware / config file stems (no extension) of the chip
    pub realtek_files: Option<(String, String)>,
    /// HostConfig::realtek_firmware_file
    pub realtek_firmware_file: Option<PathBuf>,
    pub broadcom_ids: Vec<(u16, u16)>,
    /// HostConfig::broadcom_marks
    pub broadcom_marks: Option<std::sync::Arc<dyn broadcom::PatchMarks>>,
    /// HFP audio gateway for the headphones' battery level
    pub battery: bool,
    /// The HFP audio gateway also offers the audio connection
    /// (HostConfig::voice)
    pub voice: bool,
    /// Told where a loader is (HostConfig::on_loader)
    pub on_loader: Option<crate::bringup::LoaderHook>,
    /// Run the chip probe instead of HCI init (BtHost::probe): its report
    pub probe: Option<mpsc::Sender<ProbeReport>>,
    /// HostConfig::local_name
    pub local_name: String,
    /// HostConfig::le_keys
    pub le_keys: Option<crate::LeKeysConfig>,
    /// HostConfig::hid
    pub hid: Option<crate::HidConfig>,
    /// What classic and LE keyboards and mice share (the LE core has it too)
    pub hid_engine: crate::hid::SharedHid,
    /// HostConfig::firmware_adapter
    pub firmware_adapter: Option<(u16, u16)>,
}

/// HCI Page Timeout (in 0.625 ms slots): 0x1800 = 6144 * 0.625 ms = 3.84 s
/// (1.5x Bluetooth R2 page scan interval, 3x R1), allowing bounded multi-attempt
/// paging retries inside the handover window without hanging for 20.48 s.
pub(crate) const HCI_PAGE_TIMEOUT_SLOTS: u16 = 0x1800;

/// Audio (major 0x04), Hi-Fi audio device (minor 0x28), audio service: an
/// A2DP source (the A2DP sink tool has its own while on)
pub(crate) const CLASS_OF_DEVICE: u32 = 0x200428;
/// The AVRCP target's features: category 1 (player), where the headphones'
/// buttons arrive
pub(crate) const TARGET_FEATURES: u16 = AVRCP_FEATURE_MASK_CATEGORY_PLAYER_OR_RECORDER;

/// LMP subversions Realtek chips report while running their ROM code,
/// before a firmware download (BTstack's btstack_chipset_realtek.c)
/// AVDTP signal identifiers (AVDTP 8.5)
const AVDTP_SI_SET_CONFIGURATION: u8 = 0x03;
const AVDTP_SI_START: u8 = 0x07;
const AVDTP_SI_SUSPEND: u8 = 0x09;

fn is_realtek_rom_lmp(lmp_subver: u16) -> bool {
    matches!(lmp_subver, 0x1200 | 0x8723 | 0x8821 | 0x8761 | 0x8822 | 0x8852 | 0x8851)
}

/// The warning for a controller of a vendor whose chips need a firmware
/// download (MediaTek, Qualcomm, Atheros) when no loader of ours ran
/// without error in this run: a chip none of them covers, or a loader that
/// failed. None after a loader's success (its firmware loaded or running
/// already) and for the emulator's virtual controller.
fn missing_loader_warning(company: u16, loader_ok: bool, virtual_controller: bool) -> Option<String> {
    if loader_ok || virtual_controller || !matches!(company, 0x0046 | 0x001D | 0x0045) {
        return None;
    }
    let name = crate::chips::company_name(company).unwrap_or("unknown");
    Some(format!(
        "no firmware loader ran for this {name} controller; it runs the firmware it has (ROM only, unless Windows loaded one)"
    ))
}

/// A Realtek controller runs its ROM code while no Realtek setup ran: no
/// chip of BTstack's table configured (`realtek_pid` 0) and no loader of ours
/// loaded it (the LMP subversions of [`is_realtek_rom_lmp`])
fn rom_without_setup(
    company: u16,
    lmp_subver: u16,
    realtek_pid: u16,
    loader_ok: bool,
    virtual_controller: bool,
) -> bool {
    company == COMPANY_ID_REALTEK
        && realtek_pid == 0
        && !loader_ok
        && !virtual_controller
        && is_realtek_rom_lmp(lmp_subver)
}

/// How a loader's error ends the adapter's start, and what the user is told
/// (crate::FirmwareFailure):
/// - a file not found: Missing, with the files (Intel's go in the firmware
///   folder; the other vendors' come from their Windows driver), or Invalid
///   when the firmware folder had it but it was not usable (`loaded`'s
///   rejections), so the user deletes or replaces it
/// - a file the loader read but refused (another ROM's): Invalid when it was
///   the firmware folder's, else Missing (the driver's is the wrong one)
/// - the chip stopped answering once the loader had begun (`step`):
///   FirmwareFailed with the step (issue #692)
/// - a replug: NeedsReplug; anything else (a chip the loader does not know):
///   Failed
pub(crate) fn loader_failure(
    vendor: &str,
    e: &bringup::LoadError,
    missing: Vec<String>,
    loaded: &crate::driver_files::LoadedFirmware,
    step: &str,
) -> (InitFailure, Option<crate::FirmwareFailure>) {
    use bringup::LoadError;
    let vendor_s = vendor.to_owned();
    let in_folder = |file: &str| {
        loaded.folder_files.iter().any(|f| f.eq_ignore_ascii_case(file))
            || loaded.rejected.iter().any(|r| r.folder && r.file.eq_ignore_ascii_case(file))
    };
    match e {
        LoadError::Replug(_) => (InitFailure::NeedsReplug, None),
        LoadError::MissingFile(file) | LoadError::BadFile { file, .. } if in_folder(file) => (
            InitFailure::FirmwareMissing,
            Some(crate::FirmwareFailure::Invalid { vendor: vendor_s, file: file.clone() }),
        ),
        LoadError::MissingFile(file) | LoadError::BadFile { file, .. } => {
            let files = if missing.is_empty() { vec![file.clone()] } else { missing };
            (
                InitFailure::FirmwareMissing,
                Some(crate::FirmwareFailure::Missing {
                    vendor: vendor_s,
                    files,
                    folder: vendor == "Intel",
                    driver_installed: None,
                }),
            )
        }
        LoadError::Timeout(_) | LoadError::Command { .. } | LoadError::Rejected(_) | LoadError::Host(_)
            if !step.is_empty() =>
        {
            (
                InitFailure::FirmwareFailed,
                Some(crate::FirmwareFailure::Download { vendor: vendor_s, step: step.to_owned() }),
            )
        }
        _ => (InitFailure::Failed, None),
    }
}

/// True when the active stream's max ACL payload fits inside a single
/// `2-DH5` baseband packet (`<= 679 B`), where disabling fragile 8-DPSK
/// `3-DH*` packets gives ~4 dB better 2.4 GHz interference margin with
/// identical 6-slot (`3.75 ms`) airtime:
/// - `LDAC` when `media_mtu < 991` (2 frames x 330 B + 1 = 661 B media = 677 B ACL;
///   3 frames require 991 B media, so 883-byte sinks like WH-1000XM4 always emit 677 B).
/// - `SBC` / `SBC-XQ` / `AAC` when `media_mtu <= 663` (e.g. Marshall Emberton II
///   at 660 B -> 673 B ACL; keeps `3-DH5` enabled for `AAC VBR 5` and `SBC-XQ bp43`
///   on 883-byte sinks so peak packets stay unfragmented).
pub(crate) fn prefer_2dh5_modulation(codec: Option<CodecKind>, media_mtu: u16) -> bool {
    match codec {
        Some(CodecKind::Ldac) => media_mtu < 991,
        Some(CodecKind::SbcXq | CodecKind::Sbc | CodecKind::Aac) => media_mtu <= 663,
        _ => false,
    }
}

pub(crate) struct HostApp {
    pub shared: Arc<Shared>,
    pub controls: Arc<Controls>,
    pub stats: Arc<LinkStats>,
    pub jobs: mpsc::Receiver<Job>,
    pub events: mpsc::Sender<HostEvent>,
    pub media: rtrb::Consumer<MediaPacket>,
    /// The encode thread queues packets only while this is set
    pub media_streaming: crate::media::StreamingFlag,
    pub setup: Setup,
    /// The transport HCI runs on once the firmware loader is done, in place
    /// of the loader's own (the shared radio, after an Intel adapter's
    /// firmware loaded over WinUSB)
    pub after_loader: Option<Box<dyn HciBackend>>,
    pub afh: Option<Box<dyn crate::AfhSource>>,
    /// LE Audio (experimental): None while off
    pub le: Option<LeCore>,
    /// RFCOMM client channels of IPC clients
    pub rfcomm: Rfcomm,
    /// Classic L2CAP channels of vendor control protocols
    pub l2cap: L2cap,
    /// A device's services asked for (developer mode)
    pub sdp_services: SdpServices,
    /// A plain LE scan runs ([`crate::BtHost::le_survey`]): what it heard
    pub le_survey: Option<crate::le_survey::Survey>,

    // ---- connection (BTstack thread only) ----
    pub a2dp_cid: u16,
    pub avrcp_cid: u16,
    pub local_seid: u8,
    pub remote_seid: u8,
    pub remote_addr: Option<[u8; 6]>,
    /// ACL handle of the HFP service level connection, once up
    pub hfp_acl: Option<u16>,
    /// The HFP audio connection (headset microphone)
    pub voice: crate::voice::Voice,
    /// Keyboards and mice (experimental, HostConfig::hid)
    pub hid: crate::hid::HidHost,
    /// The A2DP sink tool (developer mode): off unless the core turns it on
    pub sink: crate::sink::Sink,
    /// More headphones (developer mode): further A2DP source connections
    pub outputs: crate::outputs::Outputs,
    pub streaming: bool,
    /// When the current active A2DP stream entered `STREAM_STARTED`
    stream_started_at: Option<Instant>,
    /// True while Classic BR/EDR Page Scan was paused for active A2DP streaming
    page_scan_paused: bool,
    /// Windows 10 1 ms system timer resolution held strictly while Classic A2DP streams
    a2dp_timer_resolution: Option<btstack_sys::HighTimerResolution>,
    /// Codec of the configured stream (RTP or not)
    pub stream_codec: Option<CodecKind>,
    pub endpoints: HashMap<CodecKind, u8>,
    pub can_send_requested: bool,
    /// Stream timing (stats.timing): when the pending can-send request was
    /// made, the last media packet sent, the last Number Of Completed
    /// Packets event
    can_send_asked: Option<Instant>,
    last_media_sent: Option<Instant>,
    last_completed: Option<Instant>,
    /// SEP discovery in progress
    sep_sinks: u8,
    sep_sinks_in_use: u8,
    /// Capabilities of the discovery in progress
    caps: codec::caps::RemoteCaps,

    // ---- init / chipset ----
    init_started: Instant,
    /// Manufacturer the controller reported in this init (Read Local Version)
    controller_company: Option<u16>,
    /// Developer > Debug's command (crate::debug_command): waiting to be
    /// sent, then its opcode until the answer comes
    debug_command: Option<Vec<u8>>,
    debug_command_sent: Option<u16>,
    /// Packets the controller reported completed (Number Of Completed
    /// Packets), by connection handle; logged when the handle disconnects,
    /// so a CIS that never had one shows 0 (issue #86: MediaTek ISO)
    completed_by_handle: std::collections::BTreeMap<u16, u64>,
    /// Per-handle FIFO of host ACL media submission timestamps for closed-loop
    /// `HCI_Number_Of_Completed_Packets` round-trip completion latency (µs).
    acl_tx_times: std::collections::BTreeMap<u16, std::collections::VecDeque<Instant>>,
    rtk_version_seen: bool,
    rtk_lmp_first: u16,
    rtk_verify_pending: bool,
    /// Version reads left before the download stays "not verified"
    rtk_verify_tries: u8,
    bcm_checked: bool,
    /// The chip bring-up before HCI init (raw transport): Intel's firmware
    /// download
    loader: Option<Box<dyn ChipLoader>>,
    /// The step and percent last told to setup.on_loader
    loader_shown: Option<(&'static str, Option<u8>)>,
    /// A chip loader finished without error in this run (its firmware
    /// loaded, or running already): no "no loader" warning then
    loader_ok: bool,
    /// The loader's last step that sent the chip something ("download"),
    /// for the error when it stops part way (issue #692)
    loader_step: &'static str,

    // ---- AVRCP ----
    volume_in_flight: Option<Instant>,
    playback_status: u8,
    playback_prev_frames: u64,
    playback_idle_ticks: u32,
    playback_hold_until: Instant,
    /// The controller's flush count last added to stats.controller_flushes
    flushes_seen: u32,

    // ---- AFH ----
    afh_sent_map: Option<[u8; 10]>,
    afh_policy_version_seen: Option<u32>,
    afh_ticks: u32,
    /// The controller's recent AFH maps ("blend") and the link they are of
    afh_history: crate::afh::ControllerHistory,
    afh_history_handle: Option<u16>,
    /// The adapter whose own LE bonds file this run uses (set once HCI init
    /// read its address)
    le_bonds_adapter: Option<[u8; 6]>,
    /// The adapter whose own link key file this run uses (set once HCI
    /// init read its address; crate::link_keys)
    link_keys_adapter: Option<[u8; 6]>,
    /// The next radio reading is RSSI (else the AFH map). Its own toggle: a
    /// classification sent on a tick must not always skip the same reading
    read_rssi_next: bool,
    /// 4-phase round-robin counter while streaming so at most ONE HCI radio
    /// command fires per 2.5 s tick instead of bursting 3 back-to-back.
    radio_poll_phase: u8,
    /// Alternates `FailedContacts` vs `LinkQuality` on streaming diagnostic ticks
    poll_fcc_next: bool,

    // ---- link details ----
    link: LinkTracker,
    /// ACL handle of the started stream (its controller backlog)
    media_acl: Option<u16>,
    /// The stream's rate after a voice link (#86)
    esco: EscoWatch,
    /// A stream whose link takes no packets any more (#86)
    stall: crate::stall_watch::StallWatch,
}

/// The SET_CONFIGURATION of `config` from the local endpoint `local` on the
/// A2DP connection `cid` (the stream's, or a further headphone's,
/// [`crate::outputs`]); BTstack's request status
pub(crate) fn send_config(stack: &Stack, cid: u16, local: u8, config: &Configuration) -> u8 {
    match &config.request {
        ConfigRequest::Sbc {
            sampling_frequency,
            channel_mode,
            blocks,
            subbands,
            allocation,
            min_bitpool,
            max_bitpool,
        } => stack.a2dp_set_config_sbc(
            cid,
            local,
            config.remote_seid,
            *sampling_frequency,
            match channel_mode {
                ChannelMode::Mono => AVDTP_CHANNEL_MODE_MONO,
                ChannelMode::DualChannel => AVDTP_CHANNEL_MODE_DUAL_CHANNEL,
                ChannelMode::Stereo => AVDTP_CHANNEL_MODE_STEREO,
                ChannelMode::JointStereo => AVDTP_CHANNEL_MODE_JOINT_STEREO,
            },
            match blocks {
                4 => AVDTP_SBC_BLOCK_LENGTH_4,
                8 => AVDTP_SBC_BLOCK_LENGTH_8,
                12 => AVDTP_SBC_BLOCK_LENGTH_12,
                _ => AVDTP_SBC_BLOCK_LENGTH_16,
            },
            if *subbands == 4 { AVDTP_SBC_SUBBANDS_4 } else { AVDTP_SBC_SUBBANDS_8 },
            match allocation {
                Allocation::Loudness => AVDTP_SBC_ALLOCATION_METHOD_LOUDNESS,
                Allocation::Snr => AVDTP_SBC_ALLOCATION_METHOD_SNR,
            },
            *min_bitpool,
            *max_bitpool,
        ),
        ConfigRequest::Aac { object_type, sampling_frequency, channels, bit_rate, vbr } => stack.a2dp_set_config_aac(
            cid,
            local,
            config.remote_seid,
            match object_type {
                AacObjectType::Mpeg2Lc => AVDTP_AAC_MPEG2_LC,
                AacObjectType::Mpeg4Lc => AVDTP_AAC_MPEG4_LC,
            },
            *sampling_frequency,
            *channels,
            *bit_rate,
            *vbr,
        ),
        ConfigRequest::Vendor(info) => stack.a2dp_set_config_other(cid, local, config.remote_seid, info),
    }
}

/// Why the signaling connection failed. Page timeout, or a device that never
/// took the connection: no answer. Connection / L2CAP RTX timeout, a
/// connection BTstack gave up on, or an SDP query cut off: the link came up
/// and then carried nothing.
pub(crate) fn signaling_failure(status: u8) -> ConnectFailure {
    match status {
        ERROR_CODE_PAGE_TIMEOUT | ERROR_CODE_CONNECTION_ACCEPT_TIMEOUT_EXCEEDED => ConnectFailure::NoAnswer,
        L2CAP_CONNECTION_RESPONSE_RESULT_REFUSED_SECURITY
        | L2CAP_CONNECTION_PIN_OR_LINK_KEY_MISSING
        | ERROR_CODE_AUTHENTICATION_FAILURE
        | ERROR_CODE_PIN_OR_KEY_MISSING => ConnectFailure::AuthFailed,
        ERROR_CODE_CONNECTION_TIMEOUT
        | L2CAP_CONNECTION_RESPONSE_RESULT_RTX_TIMEOUT
        | L2CAP_CONNECTION_BASEBAND_DISCONNECT
        | SDP_QUERY_INCOMPLETE
        | ERROR_CODE_UNSPECIFIED_ERROR => ConnectFailure::LinkLost,
        ERROR_CODE_ACL_CONNECTION_ALREADY_EXISTS => ConnectFailure::Crossed,
        _ => ConnectFailure::Other,
    }
}

/// A plain LE scan beside a stream: 15 ms of every 100 ms (0.625 ms units),
/// leaving the radio to classic audio
const SURVEY_STREAMING: (u16, u16) = (0x00A0, 0x0018);
/// Without a stream: 30 ms of every 60 ms
const SURVEY_IDLE: (u16, u16) = (0x0060, 0x0030);

impl HostApp {
    /// Starts a plain LE scan ([`crate::BtHost::le_survey`]); false while
    /// an LE Audio scan runs. The shared radio's own scan runs already,
    /// and is left as it is.
    pub(crate) fn start_le_survey(&mut self, stack: &Stack) -> bool {
        if self.le.as_ref().is_some_and(|le| le.scanning()) || self.le_survey.is_some() {
            return false;
        }
        self.le_survey = Some(crate::le_survey::Survey::default());
        if !self.setup.shared_radio {
            let (interval, window) = if self.streaming { SURVEY_STREAMING } else { SURVEY_IDLE };
            stack.le_set_scan_params(true, interval, window, 0);
            stack.le_start_scan();
        }
        tracing::info!("LE survey: scan started");
        true
    }

    pub(crate) fn stop_le_survey(&mut self, stack: &Stack) -> Vec<crate::le_survey::NearbyLe> {
        let Some(mut survey) = self.le_survey.take() else { return Vec::new() };
        if !self.setup.shared_radio && !self.le.as_ref().is_some_and(|le| le.scanning()) {
            stack.le_stop_scan();
        }
        let found = survey.take();
        tracing::info!("LE survey: {} advertiser(s)", found.len());
        found
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        shared: Arc<Shared>,
        controls: Arc<Controls>,
        stats: Arc<LinkStats>,
        jobs: mpsc::Receiver<Job>,
        events: mpsc::Sender<HostEvent>,
        media: rtrb::Consumer<MediaPacket>,
        media_streaming: crate::media::StreamingFlag,
        setup: Setup,
        afh: Option<Box<dyn crate::AfhSource>>,
        le: Option<LeCore>,
    ) -> HostApp {
        let hid = crate::hid::HidHost::new(setup.hid_engine.clone());
        HostApp {
            shared,
            controls,
            stats,
            jobs,
            events,
            media,
            media_streaming,
            setup,
            after_loader: None,
            afh,
            le,
            rfcomm: Rfcomm::default(),
            l2cap: L2cap::default(),
            sdp_services: SdpServices::default(),
            le_survey: None,
            a2dp_cid: 0,
            avrcp_cid: 0,
            local_seid: 0,
            remote_seid: 0,
            remote_addr: None,
            hfp_acl: None,
            voice: Default::default(),
            hid,
            sink: Default::default(),
            outputs: Default::default(),
            streaming: false,
            stream_started_at: None,
            page_scan_paused: false,
            a2dp_timer_resolution: None,
            stream_codec: None,
            endpoints: HashMap::new(),
            can_send_requested: false,
            can_send_asked: None,
            last_media_sent: None,
            last_completed: None,
            sep_sinks: 0,
            sep_sinks_in_use: 0,
            caps: Default::default(),
            init_started: Instant::now(),
            controller_company: None,
            debug_command: None,
            debug_command_sent: None,
            completed_by_handle: Default::default(),
            acl_tx_times: Default::default(),
            rtk_version_seen: false,
            rtk_lmp_first: 0,
            rtk_verify_pending: false,
            rtk_verify_tries: 0,
            bcm_checked: false,
            loader: None,
            loader_shown: None,
            loader_ok: false,
            loader_step: "",
            volume_in_flight: None,
            playback_status: AVRCP_PLAYBACK_STATUS_STOPPED,
            playback_prev_frames: 0,
            playback_idle_ticks: 0,
            playback_hold_until: Instant::now(),
            flushes_seen: 0,
            afh_sent_map: None,
            afh_policy_version_seen: None,
            afh_ticks: 0,
            afh_history: Default::default(),
            afh_history_handle: None,
            le_bonds_adapter: None,
            link_keys_adapter: None,
            read_rssi_next: true,
            radio_poll_phase: 0,
            poll_fcc_next: true,
            link: LinkTracker::default(),
            media_acl: None,
            esco: EscoWatch::default(),
            stall: Default::default(),
        }
    }

    /// The A2DP link's details into the stats (cleared without one)
    fn publish_link(&self) {
        let handle = self.shared.lock().a2dp_con_handle;
        self.link.publish(&self.stats, handle);
    }

    /// What the controller holds of the stream's link now
    fn sample_controller_backlog(&self, stack: &Stack) {
        if let Some(n) = self.media_acl.and_then(|h| stack.acl_packets_in_controller(h)) {
            self.stats.record_controller_backlog(n);
        }
    }

    fn init_failed(&self, failure: InitFailure) {
        self.shared.update(|s| {
            if s.init_done.is_none() {
                s.init_done = Some(Err(failure));
            }
        });
    }

    // ======================================================================
    // Setup
    // ======================================================================

    /// The Intel firmware download (crate::intel), then HCI init. Intel
    /// controllers start in a bootloader after a cold boot; with the
    /// firmware running the loader is done after one command. The firmware
    /// folder first, then Intel's Windows driver.
    pub fn start_intel_loader(&mut self, stack: &Stack) {
        let (dir, adapter) = (self.setup.firmware_dir.clone(), self.setup.firmware_adapter);
        tracing::info!("Intel adapter: checking bootloader firmware");
        let loader = intel::Loader::new(crate::firmware_pick::reader(dir, adapter, intel::SOURCE))
            .with_driver(Box::new(move |req| intel::driver::from_windows_driver_for(req, adapter)));
        self.start_loader(stack, Box::new(loader));
    }

    /// The MediaTek MT79xx firmware download (crate::mediatek), then HCI
    /// init: the firmware folder first, then MediaTek's Windows driver
    /// (crate::firmware_pick)
    pub fn start_mediatek_loader(&mut self, stack: &Stack) {
        let (dir, adapter) = (self.setup.firmware_dir.clone(), self.setup.firmware_adapter);
        tracing::info!("MediaTek adapter: checking its firmware");
        let loader = mediatek::Loader::new(crate::firmware_pick::reader(dir, adapter, mediatek::SOURCE));
        // Developer > Debug: a register write and the command before reset
        let command = crate::debug_command::get().filter(|_| crate::debug_command::before_reset());
        let loader =
            crate::mtk_debug_steps::DebugSteps::wrap(Box::new(loader), crate::debug_command::register(), command);
        self.start_loader(stack, loader);
    }

    /// The Qualcomm rampatch and NVM download (crate::qualcomm), then HCI
    /// init: the firmware folder first, then Qualcomm's Windows driver
    pub fn start_qualcomm_loader(&mut self, stack: &Stack) {
        let (dir, adapter) = (self.setup.firmware_dir.clone(), self.setup.firmware_adapter);
        tracing::info!("Qualcomm adapter: checking its firmware");
        let loader = qualcomm::Loader::new(crate::firmware_pick::reader(dir, adapter, qualcomm::SOURCE));
        self.start_loader(stack, Box::new(loader));
    }

    /// The Qualcomm Atheros AR30xx patch and system configuration download
    /// (crate::atheros), then HCI init: the firmware folder first, then
    /// Qualcomm Atheros' Windows driver
    pub fn start_atheros_loader(&mut self, stack: &Stack) {
        let (dir, adapter) = (self.setup.firmware_dir.clone(), self.setup.firmware_adapter);
        tracing::info!("Qualcomm Atheros adapter: checking its firmware");
        let loader = atheros::Loader::new(crate::firmware_pick::reader(dir, adapter, atheros::SOURCE));
        self.start_loader(stack, Box::new(loader));
    }

    /// The download of a Realtek chip whose firmware only Realtek's Windows
    /// driver has (crate::realtek_btnic), then HCI init: the firmware folder
    /// first, then the driver
    pub fn start_realtek_driver_loader(&mut self, stack: &Stack, chip: &'static str, file: &'static str) {
        let (dir, adapter) = (self.setup.firmware_dir.clone(), self.setup.firmware_adapter);
        tracing::info!("Realtek {chip}: checking its firmware");
        let loader =
            realtek_btnic::Loader::new(crate::firmware_pick::reader(dir, adapter, realtek_btnic::SOURCE), chip, file);
        self.start_loader(stack, Box::new(loader));
    }

    /// The patch of Broadcom's Windows driver (crate::broadcom), then HCI
    /// init: the firmware folder first, then the driver. A .hcd in the
    /// firmware folder for the adapter goes BTstack's way instead, during
    /// HCI init (the transport is installed already).
    pub fn start_broadcom_loader(&mut self, stack: &Stack) {
        let dir = self.setup.firmware_dir.clone();
        if find_bcm_hcd(&dir, &self.setup.broadcom_ids).is_some() {
            tracing::info!("Broadcom adapter: the firmware folder's .hcd is used instead of Broadcom's driver's patch");
            self.setup_hci_and_power_on(stack, None);
            return;
        }
        tracing::info!("Broadcom adapter: checking its patch");
        // No .hcd in the folder: BTstack's PatchRAM check after Read Local
        // Version has nothing to do
        self.bcm_checked = true;
        let adapter = self.setup.firmware_adapter;
        let mut loader = broadcom::Loader::new(crate::firmware_pick::reader(dir, adapter, broadcom::SOURCE));
        if let Some(marks) = self.setup.broadcom_marks.clone() {
            loader = loader.with_marks(marks, env!("CARGO_PKG_VERSION"));
        }
        self.start_loader(stack, Box::new(loader));
    }

    /// A tool (the chip probe, a chip script) on the transport installed
    /// already, in place of HCI init: its report goes to `setup.probe`
    pub fn start_tool(&mut self, stack: &Stack, make: crate::ToolLoader) {
        let loader = make(&self.setup.firmware_dir);
        self.start_loader(stack, loader);
    }

    /// A chip bring-up (crate::bringup) on the transport installed already,
    /// then HCI init
    fn start_loader(&mut self, stack: &Stack, mut loader: Box<dyn ChipLoader>) {
        crate::set_firmware_failure(None);
        self.loader_step = "";
        if !stack.raw_begin() {
            tracing::error!("could not open the Bluetooth adapter");
            if let Some(tx) = self.setup.probe.take() {
                let error = Some("could not open the Bluetooth adapter".to_owned());
                let _ = tx.send(ProbeReport { error, ..ProbeReport::default() });
            }
            self.init_failed(InitFailure::Failed);
            return;
        }
        let actions = loader.start();
        self.loader = Some(loader);
        self.run_loader(stack, actions);
    }

    fn run_loader(&mut self, stack: &Stack, actions: Vec<bringup::Action>) {
        let mut actions: std::collections::VecDeque<_> = actions.into();
        while let Some(action) = actions.pop_front() {
            let failed = match action {
                // Done at once; what the loader answers runs before the
                // actions after it
                bringup::Action::UsbControl(request) => {
                    let result = stack.raw_control(&request);
                    if let Some(loader) = self.loader.as_mut() {
                        for a in loader.on_control(result).into_iter().rev() {
                            actions.push_front(a);
                        }
                    }
                    None
                }
                bringup::Action::Command(c) => {
                    (!stack.raw_send(HCI_COMMAND_DATA_PACKET, &c)).then_some("the adapter does not take commands")
                }
                bringup::Action::BulkCommand(c) => {
                    (!stack.raw_send_bulk_command(&c)).then_some("the adapter does not take commands")
                }
                bringup::Action::Bootloader(on) => {
                    stack.set_bootloader(on);
                    None
                }
                bringup::Action::Timer(ms) => {
                    (!stack.timer_start(TIMER_LOADER, ms)).then_some("the loader's timer could not be started")
                }
                bringup::Action::Done(result) => {
                    self.loader_done(stack, result);
                    return;
                }
            };
            if let Some(why) = failed {
                self.loader_done(stack, Err(bringup::LoadError::Host(why)));
                return;
            }
        }
        self.show_loader();
    }

    /// Tells HostConfig::on_loader where the loader is, when its step or
    /// percent changed (not for the tools, whose reports say it)
    fn show_loader(&mut self) {
        if let Some(step) = self.loader.as_ref().map(|l| l.step()).filter(|s| !s.is_empty()) {
            self.loader_step = step;
        }
        let (Some(loader), Some(hook)) = (self.loader.as_ref(), self.setup.on_loader.as_ref()) else { return };
        if self.setup.probe.is_some() || loader.step().is_empty() {
            return;
        }
        let percent = loader.progress().filter(|(_, all)| *all > 0).map(|(n, all)| (n * 100 / all).min(100) as u8);
        let now = (loader.step(), percent);
        if self.loader_shown == Some(now) {
            return;
        }
        self.loader_shown = Some(now);
        hook(&bringup::LoaderProgress { vendor: loader.vendor(), step: now.0.to_owned(), percent, done: None });
    }

    /// The loader's end, for HostConfig::on_loader
    fn show_loader_done(&mut self, vendor: &'static str, step: String, ok: bool) {
        self.loader_shown = None;
        if let (Some(hook), None) = (self.setup.on_loader.as_ref(), self.setup.probe.as_ref()) {
            hook(&bringup::LoaderProgress { vendor, step, percent: None, done: Some(ok) });
        }
    }

    fn loader_done(&mut self, stack: &Stack, result: Result<bringup::Outcome, bringup::LoadError>) {
        stack.timer_stop(TIMER_LOADER);
        let Some(mut loader) = self.loader.take() else { return };
        // The probe: no HCI init after it. Raw mode stays until the stack is
        // shut down, so BTstack gets no packet
        if let Some(tx) = self.setup.probe.take() {
            let mut report = loader.take_report().unwrap_or_default();
            if let Err(e) = &result {
                report.error = Some(e.to_string());
            }
            report.usb = stack.usb_descriptors();
            let _ = tx.send(report);
            return;
        }
        let vendor = loader.vendor();
        match result {
            Ok(outcome) => {
                stack.raw_end();
                if outcome == bringup::Outcome::Rom {
                    crate::driver_files::note_rom();
                }
                let said = match outcome {
                    bringup::Outcome::AlreadyRunning => "firmware running already".to_owned(),
                    bringup::Outcome::Loaded { firmware, detail: Some(detail) } => {
                        format!("firmware {firmware} loaded ({detail})")
                    }
                    bringup::Outcome::Loaded { firmware, detail: None } => format!("firmware {firmware} loaded"),
                    bringup::Outcome::Rom => "ROM firmware, nothing to load".to_owned(),
                    // Only from the probe, which returned above
                    bringup::Outcome::Probed => String::new(),
                };
                tracing::info!("{vendor} controller: {said}");
                self.loader_ok = true;
                self.show_loader_done(vendor, said, true);
                let next = self.after_loader.take();
                if next.is_some() {
                    // Free the adapter for the transport that takes it over
                    stack.close_installed_transport();
                }
                self.setup_hci_and_power_on(stack, next);
            }
            // Raw mode stays to the end of the run: hci_init has not run, so
            // BTstack must get no packet (late answers go to the app, which
            // drops them), and the transport keeps its bootloader mode (the
            // controller is still in its bootloader)
            Err(e) => {
                // File names only: the firmware folder's path holds the
                // user's name
                let step = self.loader_step;
                match &e {
                    bringup::LoadError::MissingFile(file) => {
                        let files = loader.missing_file_hint(file);
                        tracing::error!(
                            "{vendor} firmware download failed: {file} was not found in the firmware folder or \
                             the vendor's Windows driver. Put {files} in the firmware folder and connect again."
                        );
                    }
                    e if step.is_empty() => tracing::error!("{vendor} firmware download failed: {e}"),
                    e => tracing::error!("{vendor} firmware download failed at the step \"{step}\": {e}"),
                }
                let said = match &e {
                    bringup::LoadError::MissingFile(file) => format!("{} missing", loader.missing_file_hint(file)),
                    e => e.to_string(),
                };
                self.show_loader_done(vendor, said, false);
                // The adapter's start fails with the advice to replug it, or
                // with the files to get
                let missing = match &e {
                    bringup::LoadError::MissingFile(file) => loader.missing_files(file),
                    _ => Vec::new(),
                };
                let (failure, mut why) =
                    loader_failure(vendor, &e, missing, &crate::driver_files::loaded_firmware(), step);
                // Whether the vendor's driver is there: "install it" or "its
                // version has no firmware for this adapter"
                if let Some(crate::FirmwareFailure::Missing { folder: false, driver_installed, .. }) = &mut why {
                    *driver_installed = self
                        .setup
                        .firmware_adapter
                        .and_then(|(vid, pid)| crate::driver_facts::vendor_driver_installed(vid, pid));
                }
                crate::set_firmware_failure(why);
                self.init_failed(failure);
            }
        }
    }

    /// hci_init() through hci_power_control(ON). Directly from the init
    /// closure, or once the Intel firmware download has finished (then the
    /// transport is installed already: `backend` is None).
    pub fn setup_hci_and_power_on(&mut self, stack: &Stack, backend: Option<Box<dyn HciBackend>>) {
        match backend {
            Some(b) => stack.hci_init(b),
            None => stack.hci_init_installed(),
        }
        if self.setup.virtual_controller && self.setup.realtek_pid != 0 {
            // The virtual controller is no Realtek chip, even when a Realtek
            // adapter is plugged in (it would never answer vendor commands)
            tracing::info!("H4 over TCP: ignoring Realtek PID 0x{:04X}", self.setup.realtek_pid);
            self.setup.realtek_pid = 0;
        }
        let pid = self.setup.realtek_pid;
        if pid != 0 {
            tracing::info!("Realtek adapter PID 0x{pid:04X}");
            // The driver opens the .bin files (csrc/realtek.c); the
            // extension-less copies earlier versions made are not needed
            if let Some((fw, cfg)) = self.setup.realtek_files.clone() {
                remove_alias(&self.setup.firmware_dir, &fw);
                remove_alias(&self.setup.firmware_dir, &cfg);
            }
            let driver_fw = self.setup.realtek_firmware_file.as_ref().map(|p| p.to_string_lossy().into_owned());
            if let Some(p) = &self.setup.realtek_firmware_file {
                tracing::info!(
                    "Realtek firmware from Realtek's Windows driver ({}, {} bytes)",
                    p.file_name().map(|n| n.to_string_lossy()).unwrap_or_default(),
                    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
                );
            }
            stack.realtek_setup(pid, &self.setup.firmware_dir.to_string_lossy(), driver_fw.as_deref());
            stack.set_chipset_realtek();
        } else {
            tracing::info!("no Realtek PID configured, skipping the Realtek chipset init");
        }

        tracing::debug!(
            "hci setup: link key file {:?}, battery (HFP) {}, LE Audio {}, virtual controller {}",
            self.setup.link_key_file,
            self.setup.battery,
            self.le.is_some(),
            self.setup.virtual_controller
        );
        // The shared file until the adapter's address is read, then the
        // adapter's own (use_adapter_link_keys)
        self.link_keys_adapter = None;
        match &self.setup.link_key_file {
            Some(file) => stack.set_link_key_store(Some(Box::new(FileLinkKeyStore::open(file)))),
            None => stack.set_link_key_store(None),
        }
        // Bounded ~3.84 s page timeout (0x1800 * 0.625 ms) so retries complete inside handover
        stack.gap_setup(CLASS_OF_DEVICE, HCI_PAGE_TIMEOUT_SLOTS, &self.setup.local_name);
        // L2CAP before any profile: it registers with HCI for Connection
        // Complete events
        stack.l2cap_init();
        // Before any link opens: the flush timeout is written when one does
        let flush_ms = crate::stats::media_flush_ms();
        stack.enable_media_flush(flush_ms);
        if flush_ms > 0 {
            tracing::info!("A2DP media: the controller drops audio it could not deliver within {flush_ms} ms");
        } else {
            tracing::info!("A2DP media: controller flush off (BLUECASTER_MEDIA_FLUSH_MS=0)");
        }
        stack.sdp_init();
        stack.add_hci_event_handler();
        stack.a2dp_source_init();
        stack.avrcp_init();
        // Controller category 2 (monitor / amplifier): our CT sends absolute
        // volume; target category 1 (player): the headphones' buttons
        stack.sdp_register_records(AVRCP_FEATURE_MASK_CATEGORY_MONITOR_OR_AMPLIFIER, TARGET_FEATURES);
        self.register_endpoints(stack);
        // HFP/SCO telephony is intentionally stripped in this lean Hi-Fi LDAC build
        // so Windows/headphones never drop into Hands-Free call profile.
        if self.setup.battery || self.setup.voice {
            tracing::info!("HFP/SCO headset telephony disabled in lean Hi-Fi LDAC build");
        }
        // Keyboards and mice (experimental, developer mode; issue #413)
        if self.setup.hid.is_some() {
            self.hid.stack_init(stack);
            stack.timer_start(TIMER_HID_LEDS, crate::hid::LEDS_TICK_MS);
        }
        // LE Audio (developer mode): SM, GATT client / server, ISO. Without
        // it only SM and the bonds file, for the LE keys of classic devices
        // (issue #86); nothing of LE Audio runs then.
        // The bonds of the adapter itself follow once its address is read
        // (use_adapter_bonds), with the LE keys taken from Windows
        self.le_bonds_adapter = None;
        if let Some(le) = self.le.as_mut() {
            le.stack_init(stack);
        } else if let Some(keys) = self.setup.le_keys.as_ref().filter(|_| !stack.le_initialized()) {
            tracing::info!("LE keys: initializing (SM, bonds)");
            stack.le_init(Box::new(crate::le_bond_file::TlvFile::open(&keys.bonds_file)));
        }
        // The Realtek driver sends vendor commands before HCI Reset (reading
        // the LMP subversion); without custom pre-init that step runs in the
        // download's slot and the download never happens
        if pid != 0 {
            stack.enable_custom_pre_init();
        }
        self.controller_company = None;
        self.rtk_version_seen = false;
        self.rtk_lmp_first = 0;
        self.rtk_verify_pending = false;
        self.rtk_verify_tries = 0;
        self.init_started = Instant::now();
        self.shared.update(|s| {
            s.power_on_at = Some(Instant::now());
            s.realtek_rom = false;
            s.hci_version_settled = false;
        });
        tracing::info!("hci_init done, powering on");
        if stack.power_on().is_err() {
            tracing::error!("could not open the Bluetooth adapter");
            // Issue #81: an RTL8852BU whose firmware was missing failed here
            // with "failed to initialize WinUSB (error 50)", which reads as
            // a driver problem; the firmware was all it lacked
            let missing = self.missing_realtek_files(true);
            if !missing.is_empty() {
                tracing::warn!(
                    "the Realtek firmware is missing too ({} in the firmware folder): add it, then start again",
                    missing.join(", ")
                );
            }
            self.init_failed(InitFailure::Failed);
        }
    }

    /// The chip's Realtek files not in the firmware folder ("rtl8852bu_fw.bin"),
    /// the config file too if `with_config`
    fn missing_realtek_files(&self, with_config: bool) -> Vec<String> {
        let Some((fw, cfg)) = self.setup.realtek_files.as_ref().filter(|_| self.setup.realtek_pid != 0) else {
            return Vec::new();
        };
        let dir = &self.setup.firmware_dir;
        // Realtek's Windows driver's file stands in for the firmware
        let fw = self.setup.realtek_firmware_file.is_none().then_some(fw);
        [fw, with_config.then_some(cfg)]
            .into_iter()
            .flatten()
            // The driver also takes the extension-less file alone
            .filter(|s| !dir.join(format!("{s}.bin")).is_file() && !dir.join(s.as_str()).is_file())
            .map(|s| format!("{s}.bin"))
            .collect()
    }

    /// Read the version after the Realtek download; the result decides
    /// between "loaded" and the ROM code (on_local_version)
    fn verify_realtek_download(&mut self, stack: &Stack) {
        if stack.cmd_read_local_version() == ERROR_CODE_SUCCESS {
            self.rtk_verify_pending = true;
        } else if self.rtk_verify_tries > 0 {
            // HCI is busy right after start-up: again a moment later
            tracing::debug!("realtek verify: HCI busy, retrying ({} tries left)", self.rtk_verify_tries);
            self.rtk_verify_tries -= 1;
            stack.timer_start(TIMER_RTK_VERIFY, RTK_VERIFY_RETRY_MS);
        } else {
            tracing::info!(
                "Realtek firmware download ran (ROM LMP subversion 0x{:04X}); not verified",
                self.rtk_lmp_first
            );
            self.shared.update(|s| s.hci_version_settled = true);
        }
    }

    fn register_endpoints(&mut self, stack: &Stack) {
        // Lean Hi-Fi build: register LDAC + AAC + SBC endpoints only
        for (slot, ep) in codec::caps::local_endpoints()
            .iter()
            .filter(|ep| matches!(ep.kind, CodecKind::Ldac | CodecKind::Aac | CodecKind::Sbc))
            .enumerate()
        {
            match stack.create_stream_endpoint(slot, ep.codec_type, &ep.caps, &ep.config) {
                Some(seid) => {
                    tracing::debug!("registered the {} endpoint (SEID {seid})", ep.kind);
                    self.endpoints.insert(ep.kind, seid);
                }
                None => tracing::warn!("failed to register the {} endpoint", ep.kind),
            }
        }
    }

    // ======================================================================
    // Jobs (called through BtHost)
    // ======================================================================

    /// a2dp_source_establish_stream; resets capability discovery only once
    /// BTstack accepts the outgoing stream (so a COMMAND_DISALLOWED collision
    /// with an incoming AVDTP channel never wipes in-progress incoming caps).
    pub fn establish(&mut self, stack: &Stack, addr: [u8; 6]) -> Result<(), u8> {
        tracing::debug!("establish: {} (acl {:?})", addr_str(&addr), stack.acl_state(&addr));
        // Authenticate and encrypt before the SDP query, as Windows does.
        // Some headphones (Sony ULT WEAR) ignore L2CAP on a link that is not
        // authenticated yet and drop it after 10 s (issue #602).
        stack.secure_next_sdp(Some(&addr));
        match stack.a2dp_establish_stream(&addr) {
            Ok(cid) => {
                tracing::debug!("establish: a2dp cid 0x{cid:04X}");
                self.remote_addr = Some(addr);
                self.caps = Default::default();
                self.sep_sinks = 0;
                self.sep_sinks_in_use = 0;
                self.stream_codec = None;
                // Packets of a previous stream must not go out on this one
                while self.media.pop().is_ok() {}
                self.can_send_requested = false;
                self.a2dp_cid = cid;
                Ok(())
            }
            Err(status) => {
                stack.secure_next_sdp(None);
                tracing::debug!("establish: refused 0x{status:02X} ({})", hci_error_string(status));
                Err(status)
            }
        }
    }

    /// Closes an AVDTP connection to `addr` BTstack still knows (left over
    /// when a stream was given up on), which would make
    /// a2dp_source_establish_stream fail with COMMAND_DISALLOWED. Returns
    /// whether a release event follows.
    pub fn release_leftover(&mut self, stack: &Stack, addr: [u8; 6]) -> Option<bool> {
        let (state, cid) = stack.avdtp_state_for_addr(&addr);
        tracing::debug!("leftover AVDTP for {}: {state:?} (cid 0x{cid:04X})", addr_str(&addr));
        if state == AvdtpState::None {
            return None;
        }
        tracing::info!("closing a leftover AVDTP connection (cid 0x{cid:04x}) first");
        stack.a2dp_disconnect(cid);
        Some(state == AvdtpState::Open)
    }

    /// `addr` has an incoming A2DP signaling connection open or coming up.
    /// Called before outgoing `establish()` (or when `establish()` collides
    /// with an incoming connection): matches even when `self.a2dp_cid == 0`.
    pub fn has_a2dp_from_device(&self, stack: &Stack, addr: [u8; 6]) -> bool {
        let (state, cid) = stack.avdtp_state_for_addr(&addr);
        tracing::debug!("A2DP of {}: {state:?} (cid 0x{cid:04X}, ours 0x{:04X})", addr_str(&addr), self.a2dp_cid);
        matches!(state, AvdtpState::Open | AvdtpState::Pending)
            && cid != 0
            && (self.a2dp_cid == 0 || cid == self.a2dp_cid)
    }

    /// Adopts an A2DP signaling connection the remote device opened itself so
    /// `remote_addr`, `a2dp_cid`, media queue state, and AVRCP match an
    /// outgoing `establish()` connection.
    pub fn adopt_incoming_a2dp(&mut self, stack: &Stack, addr: [u8; 6]) {
        self.remote_addr = Some(addr);
        self.stream_codec = None;
        while self.media.pop().is_ok() {}
        self.can_send_requested = false;
        let (state, cid) = stack.avdtp_state_for_addr(&addr);
        if cid != 0 && self.a2dp_cid == 0 {
            self.a2dp_cid = cid;
        }
        tracing::debug!(
            "adopt_incoming_a2dp: {} ({state:?}, cid 0x{:04X}, avrcp 0x{:04X})",
            addr_str(&addr),
            self.a2dp_cid,
            self.avrcp_cid
        );
        if self.avrcp_cid == 0 {
            if let Err(status) = stack.avrcp_connect(&addr) {
                tracing::debug!("AVRCP connect after incoming A2DP adoption returned 0x{status:02x}");
            } else {
                tracing::debug!("AVRCP connect requested after incoming A2DP adoption");
            }
        }
    }

    /// Takes the stream the device configured and opened itself for
    /// `config`: our endpoint for its codec, the same codec information
    pub fn adopt_device_stream(&mut self, config: &Configuration, configured: &(u8, Option<Vec<u8>>)) -> bool {
        let ours = self.endpoints.get(&codec::caps::endpoint_kind(config.kind)).copied();
        let same = match &config.request {
            ConfigRequest::Vendor(info) => configured.1.as_ref() == Some(info),
            // The event has no codec information to compare
            _ => false,
        };
        if ours != Some(configured.0) || !same {
            return false;
        }
        self.stream_codec = Some(config.kind);
        // Packets of a previous stream must not go out on this one
        while self.media.pop().is_ok() {}
        self.can_send_requested = false;
        true
    }

    /// Tears down a half-open or open AVDTP connection after a failed or
    /// cancelled connect, or for a disconnect. Returns whether a release
    /// event follows.
    pub fn abort(&mut self, stack: &Stack) -> bool {
        if self.a2dp_cid == 0 {
            tracing::debug!("abort: no a2dp cid");
            return false;
        }
        tracing::debug!("abort: cid 0x{:04X} {:?}", self.a2dp_cid, stack.avdtp_state_for_cid(self.a2dp_cid));
        match stack.avdtp_state_for_cid(self.a2dp_cid) {
            // Already finalized by BTstack (e.g. signaling connect failed)
            AvdtpState::None => false,
            // Signaling channel up: normal close, RELEASED follows
            AvdtpState::Open => {
                stack.a2dp_disconnect(self.a2dp_cid);
                true
            }
            // Not open yet (SDP query / waiting for L2CAP): the disconnect
            // emits a failed CONNECTION_ESTABLISHED and frees the connection
            // at once, but a pending outgoing L2CAP channel would be
            // orphaned: drop the ACL too if it is up. A page still running
            // has no valid handle: it is cancelled, or the next connection
            // waits behind its SDP query until the page times out
            AvdtpState::Pending => {
                stack.a2dp_disconnect(self.a2dp_cid);
                if let Some(addr) = self.remote_addr {
                    match stack.acl_state(&addr) {
                        AclState::Open(handle) => {
                            tracing::debug!("abort: dropping ACL handle 0x{handle:04X} of the pending connection");
                            stack.disconnect(handle);
                        }
                        AclState::Paging => {
                            tracing::info!("cancelling the page of {}", addr_str(&addr));
                            stack.cmd_create_connection_cancel(&addr);
                        }
                        _ => {}
                    }
                }
                false
            }
        }
    }

    /// The device being streamed to, connected (not while the connection is
    /// set up, which may be given up on)
    pub fn streams_to(&self, addr: [u8; 6]) -> bool {
        self.a2dp_cid != 0 && self.remote_addr == Some(addr) && self.shared.lock().connected
    }

    /// After an abort: this was never a live stream. RFCOMM channels to the
    /// device go too, in case no signaling release came to close them.
    pub fn forget_connection(&mut self, stack: &Stack) {
        tracing::debug!("forget connection (cid 0x{:04X}, streaming {})", self.a2dp_cid, self.streaming);
        if let Some(addr) = self.remote_addr {
            self.rfcomm.close_device(stack, addr);
            self.l2cap.close_device(stack, addr);
        }
        self.a2dp_cid = 0;
        self.set_streaming(stack, false);
        self.send_link_reads(stack);
        self.can_send_requested = false;
    }

    /// HCI Disconnect of the ACL link to the remote. True if one is going down.
    pub fn drop_acl(&mut self, stack: &Stack) -> bool {
        let Some(addr) = self.remote_addr else { return false };
        let state = stack.acl_state(&addr);
        tracing::debug!("drop ACL: {} {state:?}", addr_str(&addr));
        match state {
            AclState::Open(handle) => {
                // Logged here, before HCI Disconnect: its Disconnection
                // Complete can be logged before the caller's thread goes on
                tracing::info!("dropping the ACL link");
                stack.disconnect(handle) == ERROR_CODE_SUCCESS
            }
            _ => false,
        }
    }

    pub fn set_config(&mut self, stack: &Stack, config: &Configuration) -> u8 {
        let Some(&local) = self.endpoints.get(&codec::caps::endpoint_kind(config.kind)) else {
            tracing::debug!("set configuration: no local endpoint for {}", config.kind);
            return ERROR_CODE_COMMAND_DISALLOWED;
        };
        self.local_seid = local;
        self.remote_seid = config.remote_seid;
        self.stream_codec = Some(config.kind);
        // A sink's delay report, if any, follows the configuration: it can
        // come before the stream is open (STREAM_ESTABLISHED)
        self.stats.set_sink_delay(None);
        self.esco.reconfigured();
        // Another stream setting (chosen by hand): the bit rate asked for
        // again, lowered only after the next voice link
        if self.esco.is_lowered() {
            tracing::info!("stream after the voice link: new configuration, the full bit rate again");
            self.stop_esco_watch(stack);
        }
        let cid = self.a2dp_cid;
        tracing::debug!(
            "set configuration: cid 0x{cid:04X}, local SEID {local}, remote SEID {}, {} {:?}",
            config.remote_seid,
            config.kind,
            config.request
        );
        let status = send_config(stack, cid, local, config);
        tracing::debug!("set configuration: request status 0x{status:02X}");
        status
    }

    pub fn start_stream(&mut self, stack: &Stack) -> u8 {
        if self.a2dp_cid == 0 || self.local_seid == 0 {
            tracing::debug!("start: no stream (cid 0x{:04X}, local SEID {})", self.a2dp_cid, self.local_seid);
            return ERROR_CODE_COMMAND_DISALLOWED;
        }
        let status = stack.a2dp_start_stream(self.a2dp_cid, self.local_seid);
        tracing::debug!(
            "start: AVDTP start (cid 0x{:04X}, local SEID {}) status 0x{status:02X}",
            self.a2dp_cid,
            self.local_seid
        );
        status
    }

    pub fn pause_stream(&mut self, stack: &Stack) {
        if self.a2dp_cid != 0 && self.local_seid != 0 {
            let status = stack.a2dp_pause_stream(self.a2dp_cid, self.local_seid);
            tracing::debug!(
                "suspend: AVDTP suspend (cid 0x{:04X}, local SEID {}) status 0x{status:02X}",
                self.a2dp_cid,
                self.local_seid
            );
            if status == ERROR_CODE_SUCCESS {
                self.shared.update(|s| s.profiles_closing |= CLOSING_SUSPEND);
            }
        }
        self.set_streaming(stack, false);
        self.send_link_reads(stack);
    }

    /// Paging long after the page timeout: the controller lost the Create
    /// Connection, or BTstack never got to send it
    pub fn still_paging(&self, stack: &Stack) -> bool {
        self.remote_addr.is_some_and(|a| stack.acl_state(&a) == AclState::Paging)
    }

    /// Sends HCI Read BD_ADDR for a liveness probe. False if HCI cannot send
    /// a command now (one still waits for its answer).
    pub fn probe(&mut self, stack: &Stack) -> bool {
        if !stack.can_send_command_now() {
            tracing::trace!("probe: HCI busy");
            return false;
        }
        let status = stack.cmd_read_bd_addr();
        tracing::debug!("probe: Read BD_ADDR sent (0x{status:02X})");
        status == ERROR_CODE_SUCCESS
    }

    /// While a voice link is open, gives the headphones the volume as their
    /// HFP speaker gain (+VGS): the voice link plays at that gain, and the
    /// AVRCP volume does not reach it. `volume` None: the current one.
    pub fn sync_speaker_gain(&mut self, stack: &Stack, volume: Option<u8>) {
        let Some(acl) = self.voice.audio_acl() else { return };
        let c = &self.controls;
        let volume = volume.or_else(|| {
            [
                c.volume_request.load(Ordering::Acquire),
                c.volume.load(Ordering::Acquire),
                c.restore_volume.load(Ordering::Acquire),
            ]
            .into_iter()
            .find_map(|v| u8::try_from(v).ok())
        });
        let Some(volume) = volume else {
            tracing::debug!("HFP: volume unknown, the headphones keep their speaker gain");
            return;
        };
        let gain = crate::voice::speaker_gain(volume);
        let status = stack.hfp_ag_set_speaker_gain(acl, gain);
        tracing::debug!("HFP: speaker gain {gain} for volume {volume} (0x{status:02x})");
    }

    /// AT+VGS: the headphones changed their speaker gain on the voice link
    /// (their buttons): it becomes the volume, so Windows follows and A2DP
    /// comes back at the same level
    fn on_speaker_gain(&mut self, stack: &Stack, gain: u8) {
        if self.voice.audio_acl().is_none() {
            tracing::debug!("HFP: headphones' speaker gain {gain} (no voice link, AVRCP keeps the volume)");
            return;
        }
        let current = self.controls.volume.load(Ordering::Acquire);
        if u8::try_from(current).is_ok_and(|v| crate::voice::speaker_gain(v) == gain) {
            return;
        }
        let volume = crate::voice::gain_volume(gain);
        tracing::info!("HFP: headphones' speaker gain {gain} = volume {volume}");
        self.controls.volume.store(i32::from(volume), Ordering::Release);
        let _ = self.events.send(HostEvent::Volume(volume));
        if self.avrcp_cid != 0 {
            self.controls.volume_request.store(i32::from(volume), Ordering::Release);
            self.send_pending_volume(stack);
        }
    }

    /// Sends the queued volume request, if AVRCP is free
    pub fn send_pending_volume(&mut self, stack: &Stack) {
        if self.avrcp_cid == 0 {
            return;
        }
        if self.volume_in_flight.is_some_and(|t| t.elapsed() < VOLUME_RESPONSE_TIMEOUT) {
            tracing::debug!("volume: a request is in flight, queued");
            return;
        }
        if let Some(t) = self.volume_in_flight {
            tracing::debug!("volume: no response for {} ms, sending the next", t.elapsed().as_millis());
        }
        let v = self.controls.volume_request.swap(-1, Ordering::AcqRel);
        if v < 0 {
            return;
        }
        let status = stack.avrcp_set_absolute_volume(self.avrcp_cid, v as u8);
        if status != ERROR_CODE_SUCCESS {
            tracing::debug!("volume: set absolute volume {v} busy (0x{status:02X}), kept queued");
            // Busy with another AVRCP command: keep it unless a newer one came
            let _ = self.controls.volume_request.compare_exchange(-1, v, Ordering::AcqRel, Ordering::Acquire);
            return;
        }
        tracing::debug!("volume: set absolute volume {v} sent (avrcp cid 0x{:04X})", self.avrcp_cid);
        self.volume_in_flight = Some(Instant::now());
        self.controls.volume.store(v, Ordering::Release);
    }

    // ======================================================================
    // Media
    // ======================================================================

    /// The stream started or stopped. Packets left from before a suspend or
    /// a lost link are stale: dropped before the encode thread may queue
    /// again (v1 flushed after a reconnect).
    fn set_streaming(&mut self, stack: &Stack, on: bool) {
        if on != self.streaming {
            self.stall.reset();
            let completed = self.media_completed();
            if on {
                self.stream_started_at = Some(Instant::now());
                self.esco.stream_started(Instant::now(), completed);
                // Pause Classic BR/EDR Page Scan strictly while actively streaming
                // (when no A2DP sink tool or Classic HID device needs incoming pages)
                // to eliminate periodic 11.25 ms radio listen interruptions.
                if !self.page_scan_paused && !self.sink.on() && self.setup.hid_engine.borrow().classic.is_empty() {
                    stack.gap_connectable(false);
                    self.page_scan_paused = true;
                }
            } else {
                self.stream_started_at = None;
                self.esco.stream_stopped(Instant::now(), completed);
                // Sniff allowed again and full ACL packet types restored;
                // goes out with the next link command (send_link_reads)
                self.link.stream_stopped(self.media_acl);
                if std::mem::take(&mut self.page_scan_paused) && stack.hci_state() == HciState::Working {
                    stack.gap_connectable(true);
                }
            }
        }
        if on && !self.streaming {
            let stale = self.media.slots();
            if stale > 0 {
                if let Ok(chunk) = self.media.read_chunk(stale) {
                    chunk.commit_all();
                }
                tracing::info!("dropped {stale} media packet(s) queued before the stream started");
            }
            self.stats.queue_depth.store(0, Ordering::Relaxed);
            self.stats.queue_wait_ms.store(0, Ordering::Relaxed);
        }
        if on != self.streaming {
            tracing::debug!(
                "media: streaming {on} (codec {:?}, cid 0x{:04X}, local SEID {})",
                self.stream_codec,
                self.a2dp_cid,
                self.local_seid
            );
        }
        self.streaming = on;
        self.media_streaming.store(on, Ordering::Release);
        // Hold 1 ms timer resolution on Windows 10 strictly while A2DP/LDAC streams
        // so encode pacing and BTstack timers avoid 15.625 ms tick quantization.
        if on {
            if self.a2dp_timer_resolution.is_none() {
                self.a2dp_timer_resolution = Some(btstack_sys::HighTimerResolution::new());
            }
        } else {
            self.a2dp_timer_resolution = None;
        }
        // Gaps are measured within one started stream
        self.can_send_asked = None;
        self.last_media_sent = None;
        self.last_completed = None;
    }

    /// Packets the controller completed on the stream's link so far
    fn media_completed(&self) -> u64 {
        self.media_acl.and_then(|h| self.completed_by_handle.get(&h).copied()).unwrap_or(0)
    }

    /// A second of [`EscoWatch`]: the bit rate lowered when the stream came
    /// out of a voice link slow
    fn esco_tick(&mut self, stack: &Stack) {
        let Some(acl) = self.esco.watching() else { return };
        let keep = codec::dev::overrides().keep_bitrate_on_slow_link;
        if keep && self.esco.is_lowered() {
            tracing::info!("stream after the voice link: the full bit rate again (developer mode keeps it)");
            self.stop_esco_watch(stack);
            return;
        }
        let completed = (self.streaming && self.media_acl == Some(acl)).then(|| self.media_completed());
        match self.esco.tick(Instant::now(), completed) {
            Verdict::Wait => {}
            Verdict::Good { rate } => {
                tracing::info!("stream after the voice link: {rate} packets/s, as before");
            }
            Verdict::Lower { rate, before } => {
                if keep {
                    tracing::warn!(
                        "stream after the voice link: {rate} packets/s of {before} before; the full bit rate kept (developer mode)"
                    );
                    self.esco.stop();
                } else {
                    tracing::warn!(
                        "stream after the voice link: {rate} packets/s of {before} before; lowering the bit rate until \
                         the next voice link or another stream setting"
                    );
                    self.stats.slow_link.store(true, Ordering::Release);
                }
            }
        }
        if self.esco.watching().is_some() {
            stack.timer_start(TIMER_ESCO_WATCH, crate::esco_watch::TICK.as_millis() as u32);
        }
    }

    /// A second of [`crate::stall_watch::StallWatch`] while streaming: a link
    /// that takes no packets any more is dropped, and the session connects
    /// again (its disconnection is a lost connection)
    fn stall_tick(&mut self, stack: &Stack) {
        let Some(acl) = self.media_acl.filter(|_| self.streaming) else { return };
        let waiting = stack.acl_packets_in_controller(acl).unwrap_or(0);
        if let Some(took) = self.stall.tick(Instant::now(), self.media_completed(), waiting) {
            tracing::warn!(
                "stream: no packet completed for {} s with {waiting} waiting in the controller; dropping the link to connect again",
                took.as_secs()
            );
            // Not a slow link: no lowered bit rate, no voice link to put it right
            self.stop_esco_watch(stack);
            if self.drop_acl(stack) {
                return;
            }
            tracing::warn!("stream: the stalled link could not be dropped");
        }
        stack.timer_start(TIMER_STALL_WATCH, crate::stall_watch::TICK.as_millis() as u32);
    }

    /// The watch ends: the full bit rate again
    fn stop_esco_watch(&mut self, stack: &Stack) {
        self.esco.stop();
        stack.timer_stop(TIMER_ESCO_WATCH);
        self.stats.slow_link.store(false, Ordering::Release);
    }

    fn drop_stale_media(&mut self, now: Instant) {
        if !self.streaming {
            return;
        }
        let dropped = crate::media::drop_stale(&mut self.media, &self.stats, now);
        if dropped > 0 {
            let n = self.stats.queue_drops.load(Ordering::Relaxed);
            if n <= 10 || n.is_power_of_two() {
                tracing::debug!(
                    "media: dropped {dropped} old packet(s), {} queued, {n} queue drop(s) so far",
                    self.media.slots()
                );
            }
        }
    }

    /// Developer mode's limit on the media link's ACL packets in the
    /// controller is reached: the next packet waits for a completed one
    fn controller_full(&self, stack: &Stack) -> bool {
        let max = u32::from(codec::dev::overrides().controller_media_max);
        max != 0 && self.media_acl.and_then(|h| stack.acl_packets_in_controller(h)).is_some_and(|n| n >= max)
    }

    fn kick_media(&mut self, stack: &Stack) {
        if self.streaming && !self.can_send_requested && self.a2dp_cid != 0 && !self.media.is_empty() {
            if self.controller_full(stack) {
                // Number Of Completed Packets asks again
                return;
            }
            self.can_send_requested = true;
            self.can_send_asked = Some(Instant::now());
            tracing::trace!("media: request can send now (queued {})", self.media.slots());
            stack.a2dp_request_can_send_now(self.a2dp_cid, self.local_seid);
        }
    }

    fn can_send_now(&mut self, stack: &Stack) {
        self.can_send_requested = false;
        let now = Instant::now();
        if let Some(asked) = self.can_send_asked.take() {
            self.stats.timing.can_send_wait_us.record_duration(now - asked);
        }
        self.drop_stale_media(now);
        if let Ok(packet) = self.media.pop() {
            let depth = self.media.slots() as u32;
            self.stats.queue_depth.store(depth, Ordering::Relaxed);
            // Remote L2CAP MTU minus the RTP header; aptX / aptX LL go
            // without one
            let max = stack
                .a2dp_max_media_payload_size(self.a2dp_cid, self.local_seid)
                .map(|m| if packet.rtp { m as usize } else { m as usize + RTP_HEADER_SIZE });
            let payload = packet.payload();
            if codec::dev::overrides().packet_dump && packet.rtp {
                static DUMPED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                if DUMPED.fetch_add(1, Ordering::Relaxed) < 6 {
                    let head: Vec<String> = payload.iter().take(24).map(|b| format!("{b:02X}")).collect();
                    tracing::info!(
                        "media packet: {} bytes, ts {}: {}",
                        payload.len(),
                        packet.timestamp,
                        head.join(" ")
                    );
                }
            }
            if max.is_some_and(|m| payload.len() <= m) {
                let status = if packet.rtp {
                    stack.a2dp_send_media_payload_rtp(
                        self.a2dp_cid,
                        self.local_seid,
                        u8::from(packet.marker),
                        packet.timestamp,
                        payload,
                    )
                } else {
                    stack.a2dp_send_media_packet(self.a2dp_cid, self.local_seid, payload)
                };
                if status == ERROR_CODE_SUCCESS {
                    if let Some(last) = self.last_media_sent.replace(now) {
                        self.stats.timing.send_gap_us.record_duration(now - last);
                    }
                    self.stats.packets_sent.fetch_add(1, Ordering::Relaxed);
                    let bytes = payload.len() + if packet.rtp { RTP_HEADER_SIZE } else { 0 };
                    self.stats.bytes_sent.fetch_add(bytes as u64, Ordering::Relaxed);
                    // The L2CAP packet in ACL packets of the controller's size
                    let acl_len = usize::from(stack.max_acl_data_packet_length()).max(1);
                    let acl = (bytes + L2CAP_HEADER_SIZE).div_ceil(acl_len);
                    self.stats.acl_packets_sent.fetch_add(acl as u64, Ordering::Relaxed);
                    if let Some(h) = self.media_acl {
                        let q =
                            self.acl_tx_times.entry(h).or_insert_with(|| std::collections::VecDeque::with_capacity(64));
                        for _ in 0..acl {
                            if q.len() >= 64 {
                                let _ = q.pop_front();
                            }
                            q.push_back(now);
                        }
                    }
                    self.sample_controller_backlog(stack);
                    tracing::trace!(
                        "media: sent {} bytes, ts {}, marker {}, rtp {}, queued {depth}",
                        payload.len(),
                        packet.timestamp,
                        packet.marker,
                        packet.rtp
                    );
                } else {
                    let n = self.stats.send_errors.fetch_add(1, Ordering::Relaxed) + 1;
                    if n <= 10 || n.is_power_of_two() {
                        tracing::debug!(
                            "media: send failed 0x{status:02X} ({} bytes, ts {}), {n} send error(s) so far",
                            payload.len(),
                            packet.timestamp
                        );
                    }
                }
            } else {
                let n = self.stats.send_errors.fetch_add(1, Ordering::Relaxed) + 1;
                if n <= 10 || n.is_power_of_two() {
                    tracing::debug!(
                        "media: packet of {} bytes over the max payload {max:?}, dropped, {n} send error(s) so far",
                        payload.len()
                    );
                }
            }
        } else {
            tracing::trace!("media: can send now, queue empty");
        }
        // Chain the next one; when empty, the next queued packet wakes us
        self.kick_media(stack);
    }

    // ======================================================================
    // HCI events
    // ======================================================================

    fn handle_hci(&mut self, stack: &Stack, p: &[u8]) {
        let Some(ev) = event_type(p) else { return };
        // Events from the controller (not BTstack's own 0x60..0xFE)
        if ev < 0x60 || ev == HCI_EVENT_VENDOR_SPECIFIC {
            self.shared.update(|s| s.controller_events += 1);
        }
        if ev == HCI_EVENT_NUMBER_OF_COMPLETED_PACKETS && self.streaming {
            let now = Instant::now();
            if let Some(last) = self.last_completed.replace(now) {
                self.stats.timing.completed_gap_us.record_duration(now - last);
            }
            self.stats.timing.completed_events.fetch_add(1, Ordering::Relaxed);
            // BTstack counted the completed packets before passing it on
            self.sample_controller_backlog(stack);
            // A packet held back by developer mode's limit may go now
            self.drop_stale_media(now);
            self.kick_media(stack);
        }
        if self.link.on_hci(ev, p, self.streaming) {
            self.publish_link();
        }
        if ev == HCI_EVENT_NUMBER_OF_COMPLETED_PACKETS {
            tracing::trace!("HCI completed packets: {:02X?}", p.get(2..));
            let now = Instant::now();
            for (handle, n) in completed_counts(p) {
                *self.completed_by_handle.entry(handle).or_default() += u64::from(n);
                if Some(handle) == self.media_acl
                    && let Some(q) = self.acl_tx_times.get_mut(&handle)
                {
                    let mut latest_rtt_us = None;
                    for _ in 0..n {
                        if let Some(sent_at) = q.pop_front() {
                            latest_rtt_us = Some(
                                now.saturating_duration_since(sent_at).as_micros().min(u128::from(u32::MAX)) as u32,
                            );
                        }
                    }
                    if let Some(rtt) = latest_rtt_us {
                        self.stats.record_acl_rtt_us(rtt);
                    }
                }
            }
        }
        // The controller's SCO buffer length, which BTstack's H2 path
        // asserts on (crate::voice)
        if let Some(b) = btstack_sys::events::read_buffer_size(p) {
            self.voice.on_buffer_size(&b);
        }
        match ev {
            BTSTACK_EVENT_STATE => match u8_at(p, 2) {
                Some(state @ (1 | 3..)) => tracing::debug!("HCI state {state} ({:?})", stack.hci_state()),
                Some(2) => self.on_working(stack),
                Some(0) => {
                    tracing::info!("HCI state OFF");
                    stack.timer_stop(TIMER_AFH);
                    stack.timer_stop(TIMER_PLAYBACK);
                    stack.timer_stop(TIMER_RTK_VERIFY);
                    stack.timer_stop(TIMER_LINK_COMMAND);
                    self.stats.with_radio(|r| *r = Default::default());
                    self.link.reset();
                    self.media_acl = None;
                    self.stop_esco_watch(stack);
                    self.publish_link();
                    self.shared.update(|s| {
                        s.hci_ready = false;
                        s.hci_off = true;
                    });
                }
                _ => {}
            },
            // The transport finished writing a packet. Over USB a Command
            // Complete can arrive before the write of its command finished,
            // and BTstack takes no command until then: a link reading queued
            // at that moment (the piconet clock a source-timed stream waits
            // for, issue #671) goes out now.
            HCI_EVENT_TRANSPORT_PACKET_SENT => self.send_link_reads(stack),
            HCI_EVENT_COMMAND_STATUS => {
                if let (Some(status), Some(opcode)) = (u8_at(p, 2), le16(p, 4))
                    && self.debug_command_sent == Some(opcode)
                {
                    self.debug_command_sent = None;
                    tracing::info!(
                        "debug command 0x{opcode:04X}: Command Status 0x{status:02X} ({})",
                        hci_error_string(status)
                    );
                }
                if let (Some(status), Some(opcode)) = (u8_at(p, 2), le16(p, 4))
                    && status != ERROR_CODE_SUCCESS
                {
                    tracing::debug!("HCI command 0x{opcode:04X} status 0x{status:02X} ({})", hci_error_string(status));
                    // An inquiry the controller refused: BTstack goes idle
                    // without an Inquiry Complete, the scan would wait for it
                    if opcode == HCI_OPCODE_INQUIRY {
                        self.shared.update(|s| s.inquiry_done = true);
                    }
                }
                self.send_link_reads(stack);
            }
            HCI_EVENT_COMMAND_COMPLETE => {
                let opcode = le16(p, 3).unwrap_or(0);
                if self.debug_command_sent == Some(opcode) {
                    self.debug_command_sent = None;
                    let status = u8_at(p, 5).unwrap_or(0xFF);
                    let local = self.shared.lock().local_address.clone();
                    tracing::info!(
                        "debug command 0x{opcode:04X}: Command Complete 0x{status:02X} ({}), return {}",
                        hci_error_string(status),
                        return_bytes(p.get(6..).unwrap_or_default(), local.as_deref())
                    );
                }
                tracing::trace!("HCI command complete 0x{opcode:04X} status {:?}", u8_at(p, 5));
                if let Some(status) = u8_at(p, 5)
                    && status != ERROR_CODE_SUCCESS
                {
                    tracing::debug!(
                        "HCI command 0x{opcode:04X} complete with 0x{status:02X} ({})",
                        hci_error_string(status)
                    );
                }
                if opcode == HCI_OPCODE_READ_LOCAL_VERSION_INFORMATION && p.len() >= 14 {
                    self.on_local_version(stack, p);
                }
                if opcode == HCI_OPCODE_READ_BD_ADDR {
                    // Status, then the address little-endian
                    if p.len() >= 12 && p[5] == 0 {
                        let a: Vec<String> = p[6..12].iter().rev().map(|b| format!("{b:02X}")).collect();
                        let addr = a.join(":");
                        tracing::debug!("controller address {addr}");
                        self.shared.update(|s| s.local_address = Some(addr));
                        let mut local = [0u8; 6];
                        for (o, b) in local.iter_mut().zip(p[6..12].iter().rev()) {
                            *o = *b;
                        }
                        self.use_adapter_link_keys(stack, local);
                        self.use_adapter_bonds(stack, local);
                    }
                    self.shared.update(|s| {
                        if s.probe_pending {
                            s.probe_pending = false;
                            s.probe_answered = true;
                        }
                    });
                }
                self.on_radio_command_complete(opcode, p);
                self.send_link_reads(stack);
            }
            HCI_EVENT_USER_CONFIRMATION_REQUEST => {
                // Just Works
                if let Some(addr) = addr_at(p, 2) {
                    tracing::info!("accepting pairing with {}", addr_str(&addr));
                    stack.ssp_confirmation_response(&addr);
                }
            }
            HCI_EVENT_PIN_CODE_REQUEST => {
                let Some(addr) = addr_at(p, 2) else { return };
                // A keyboard being added (legacy pairing): a PIN of
                // BlueCaster's, shown to the user, who types it on the
                // keyboard. Neither address nor PIN in the log.
                let pin = crate::hid::Passkey::random();
                if self.setup.hid_engine.borrow_mut().passkey_shown(&[addr], pin) {
                    tracing::info!("hid: legacy pairing of the new device, answering with the number shown");
                    stack.pin_code_response(&addr, &pin.digits());
                    return;
                }
                // Legacy pairing: the default PIN
                tracing::info!("PIN code requested by {} (legacy pairing), answering 0000", addr_str(&addr));
                stack.pin_code_response(&addr, "0000");
            }
            HCI_EVENT_USER_PASSKEY_NOTIFICATION => {
                // The device types the number (only the device being added
                // as a keyboard is answered as a display, see shim.c)
                let (Some(addr), Some(value)) = (addr_at(p, 2), p.get(8..12)) else { return };
                let mut v = [0u8; 4];
                v.copy_from_slice(value);
                let passkey = crate::hid::Passkey::new(u32::from_le_bytes(v));
                if !self.setup.hid_engine.borrow_mut().passkey_shown(&[addr], passkey) {
                    tracing::warn!("pairing: a device asks for a number to be typed on it, which is not shown");
                }
            }
            // Security steps, logged so that an authentication failure
            // shows which side refused (BTstack answers these itself)
            HCI_EVENT_LINK_KEY_REQUEST => {
                if let Some(addr) = addr_at(p, 2) {
                    tracing::info!("link key requested for {}", addr_str(&addr));
                }
            }
            HCI_EVENT_LINK_KEY_NOTIFICATION => {
                // The key itself (bytes 8..24) is never logged
                if let (Some(addr), Some(kind)) = (addr_at(p, 2), u8_at(p, 24)) {
                    tracing::info!("new link key from pairing with {} (type {kind})", addr_str(&addr));
                    // A keyboard being added paired (legacy pairing ends here)
                    self.setup.hid_engine.borrow_mut().pairing_end(stack, Some(&addr), None);
                }
            }
            HCI_EVENT_IO_CAPABILITY_RESPONSE => {
                if let (Some(addr), Some(io), Some(oob), Some(auth)) =
                    (addr_at(p, 2), u8_at(p, 8), u8_at(p, 9), u8_at(p, 10))
                {
                    tracing::info!(
                        "pairing: {} answers IO capability {io}, OOB {oob}, authentication requirements 0x{auth:02X}",
                        addr_str(&addr)
                    );
                }
            }
            HCI_EVENT_SIMPLE_PAIRING_COMPLETE => {
                if let (Some(status), Some(addr)) = (u8_at(p, 2), addr_at(p, 3)) {
                    if status == 0 {
                        tracing::info!("pairing with {} complete", addr_str(&addr));
                    } else {
                        tracing::warn!(
                            "pairing with {} failed: 0x{status:02X} ({})",
                            addr_str(&addr),
                            hci_error_string(status)
                        );
                    }
                    // A keyboard being added: its number goes away, and
                    // pairing is as usual again
                    self.setup.hid_engine.borrow_mut().pairing_end(stack, Some(&addr), None);
                }
            }
            HCI_EVENT_AUTHENTICATION_COMPLETE => {
                if let (Some(status), Some(handle)) = (u8_at(p, 2), le16(p, 3)) {
                    let handle = handle & 0x0FFF;
                    // What connect_retrying decides on: a key the device
                    // refused vs. a collision with its own authentication
                    self.shared.update(|s| {
                        if s.target_acl_handle == Some(handle) {
                            s.target_auth_status = Some(status);
                        }
                    });
                    if status == 0 {
                        tracing::info!("authentication complete (handle 0x{handle:04x})");
                    } else {
                        tracing::warn!(
                            "authentication failed (handle 0x{handle:04x}): 0x{status:02X} ({})",
                            hci_error_string(status)
                        );
                    }
                }
            }
            // LE links log theirs in le::core
            HCI_EVENT_ENCRYPTION_CHANGE => {
                if let (Some(status), Some(handle), Some(on)) = (u8_at(p, 2), le16(p, 3), u8_at(p, 5)) {
                    let handle = handle & 0x0FFF;
                    if self.shared.lock().target_acl_handle == Some(handle) {
                        if status == 0 {
                            if on != 0 {
                                self.shared.update(|s| s.target_encrypted = true);
                            }
                            tracing::info!("encryption {} (handle 0x{handle:04x})", if on != 0 { "on" } else { "off" });
                        } else {
                            tracing::warn!(
                                "encryption failed (handle 0x{handle:04x}): 0x{status:02X} ({})",
                                hci_error_string(status)
                            );
                        }
                    }
                }
            }
            HCI_EVENT_CONNECTION_REQUEST => {
                // BTstack accepts it; the link that comes up is the device's own
                let Some(addr) = addr_at(p, 2) else { return };
                tracing::debug!("HCI connection request from {}", addr_str(&addr));
                self.shared.update(|s| {
                    if !s.acl_requests.contains(&addr) {
                        s.acl_requests.push(addr);
                    }
                });
            }
            HCI_EVENT_META_GAP => {
                // An LE link of ours: its remote controller is read (LeCore
                // keeps the company, issue #799)
                if let Some(c) = btstack_sys::events::le_connection_complete(p)
                    && c.status == ERROR_CODE_SUCCESS
                    && c.role == 0
                {
                    self.link.le_connected(c.handle & 0x0FFF, c.peer_addr);
                    self.send_link_reads(stack);
                }
            }
            HCI_EVENT_CONNECTION_COMPLETE => {
                let (Some(status), Some(handle), Some(addr)) = (u8_at(p, 2), le16(p, 3), addr_at(p, 5)) else {
                    return;
                };
                tracing::debug!(
                    "HCI connection complete: {} status 0x{status:02X}, handle 0x{:04X}, link type {:?}, encryption {:?}, target {}",
                    addr_str(&addr),
                    handle & 0x0FFF,
                    u8_at(p, 11),
                    u8_at(p, 12),
                    self.remote_addr == Some(addr)
                );
                if status != 0 {
                    self.shared.update(|s| s.acl_requests.retain(|&a| a != addr));
                    tracing::warn!(
                        "HCI connection to {} failed: 0x{status:02X} ({})",
                        addr_str(&addr),
                        hci_error_string(status)
                    );
                } else {
                    tracing::info!("HCI ACL connection established to {}", addr_str(&addr));
                    self.link.connected(stack, handle & 0x0FFF, addr);
                    let target = self.remote_addr == Some(addr);
                    let acl = u8_at(p, 11) == Some(1);
                    let notify_idle = self.shared.update(|s| {
                        s.acl_up_from = Some(addr);
                        let by_device = s.acl_requests.contains(&addr);
                        s.acl_requests.retain(|&a| a != addr);
                        s.acl_links.retain(|&(_, a, _)| a != addr);
                        s.acl_links.push((handle & 0x0FFF, addr, by_device));
                        s.last_link_up = Some((addr, Instant::now()));
                        if target {
                            s.target_acl_down_reason = 0;
                            s.target_acl_handle = Some(handle & 0x0FFF);
                            s.target_encrypted = false;
                        }
                        by_device && acl && !s.connected && !s.streaming
                    });
                    if notify_idle {
                        let _ = self.events.send(HostEvent::DeviceConnected(addr));
                    }
                }
            }
            GAP_EVENT_INQUIRY_RESULT => {
                let (Some(addr), Some(psrm), Some(cod), Some(clock), Some(rssi)) =
                    (addr_at(p, 2), u8_at(p, 8), le24(p, 9), le16(p, 12), u8_at(p, 15))
                else {
                    return;
                };
                let name = if u8_at(p, 25) == Some(1) {
                    let len = u8_at(p, 26).unwrap_or(0) as usize;
                    p.get(27..27 + len).map(|n| String::from_utf8_lossy(n).into_owned()).unwrap_or_default()
                } else {
                    String::new()
                };
                let line =
                    format!("inquiry result: {} CoD=0x{cod:06X} RSSI={} name=“{name}”", addr_str(&addr), rssi as i8);
                let d = DiscoveredDevice { addr, name, class_of_device: cod, rssi: rssi as i8 };
                // A device answers again and again (inquiry with RSSI / EIR):
                // the repeats at trace
                if self.shared.update(|s| !s.inquiry_done && s.add_found(d, psrm, clock)) {
                    tracing::info!("{line}");
                } else {
                    tracing::trace!("{line}");
                }
            }
            HCI_EVENT_REMOTE_NAME_REQUEST_COMPLETE => {
                let (Some(status), Some(addr)) = (u8_at(p, 2), addr_at(p, 3)) else { return };
                // Up to 248 bytes, NUL-terminated when shorter
                let raw = p.get(9..).unwrap_or_default();
                let raw = &raw[..raw.iter().position(|&b| b == 0).unwrap_or(raw.len())];
                let name = String::from_utf8_lossy(raw).trim().to_string();
                tracing::info!(
                    "remote name of {}: status 0x{status:02X} name={}",
                    addr_str(&addr),
                    format_args!("“{name}”")
                );
                self.shared.update(|s| {
                    if status == 0 && !name.is_empty() {
                        s.set_found_name(&addr, &name);
                        s.remote_name = Some((addr, name));
                    }
                    s.name_done = true;
                });
            }
            GAP_EVENT_INQUIRY_COMPLETE => {
                tracing::debug!("inquiry complete (status {:?})", u8_at(p, 2));
                self.shared.update(|s| s.inquiry_done = true);
            }
            // What the voice link runs with on the air (#86: to tell a
            // link that sounds bad from one that does not)
            HCI_EVENT_SYNCHRONOUS_CONNECTION_COMPLETE => {
                let (Some(status), Some(link_type), Some(interval), Some(window), Some(air)) =
                    (u8_at(p, 2), u8_at(p, 11), u8_at(p, 12), u8_at(p, 13), u8_at(p, 18))
                else {
                    return;
                };
                if status == 0 {
                    tracing::info!(
                        "SCO link: {}, interval {interval} slots, retransmission window {window} slots, rx {} / tx {} bytes, air mode {air}",
                        if link_type == 2 { "eSCO" } else { "SCO" },
                        le16(p, 14).unwrap_or(0),
                        le16(p, 16).unwrap_or(0)
                    );
                    if let Some(addr) = addr_at(p, 5) {
                        self.link.voice_link_started(addr);
                        self.send_link_reads(stack);
                    }
                }
            }
            HCI_EVENT_DISCONNECTION_COMPLETE => {
                let (Some(handle), Some(reason)) = (le16(p, 3), u8_at(p, 5)) else { return };
                let handle = handle & 0x0FFF;
                tracing::info!(
                    "HCI disconnection (handle 0x{handle:04x}, reason 0x{reason:02x}: {}), {} packet(s) completed by the controller",
                    hci_error_string(reason),
                    self.completed_by_handle.remove(&handle).unwrap_or(0)
                );
                self.acl_tx_times.remove(&handle);
                // The audio connection's SCO link: released even if HFP
                // never says so
                if u8_at(p, 2) == Some(0) {
                    // Its ACL link gets its packet types set again, and the
                    // stream's rate is watched: the controller can stay
                    // slow after eSCO (#86)
                    if let Some(acl) = self.voice.acl_of_sco(handle) {
                        self.link.voice_link_ended(acl, self.media_acl == Some(acl));
                        self.send_link_reads(stack);
                        if self.media_acl == Some(acl) {
                            // The full bit rate again: the voice link may
                            // have put the link right
                            self.stats.slow_link.store(false, Ordering::Release);
                            if self.esco.voice_link_ended(Instant::now(), acl) {
                                stack.timer_start(TIMER_ESCO_WATCH, crate::esco_watch::TICK.as_millis() as u32);
                            }
                        }
                    }
                    if self.esco.watching() == Some(handle) {
                        self.stop_esco_watch(stack);
                    }
                    if let Some(e) = self.voice.on_disconnected(handle) {
                        let _ = self.events.send(e);
                    }
                }
                let lost = self.shared.update(|s| {
                    s.acl_down = true;
                    // An ACL link (not a voice link) went down: nothing on
                    // it can confirm a close any more
                    if s.acl_links.iter().any(|&(h, _, _)| h == handle) {
                        s.profiles_closing = 0;
                    }
                    s.acl_links.retain(|&(h, _, _)| h != handle);
                    if s.target_acl_handle == Some(handle) {
                        s.target_acl_down_reason = reason;
                        s.target_acl_handle = None;
                    }
                    // Other links (e.g. a device used before that drops its
                    // idle link a moment later) must not end this stream
                    if let Some(a2dp) = s.a2dp_con_handle
                        && a2dp != handle
                    {
                        tracing::info!("not the A2DP link (handle 0x{a2dp:04x}), stream unaffected");
                        return false;
                    }
                    // Also when A2DP was released just before (headphones
                    // switched off release it first, then the link)
                    if s.a2dp_con_handle.take().is_some() || s.connected || s.streaming {
                        s.link_lost_reason = reason;
                    }
                    if s.connected || s.streaming {
                        s.connected = false;
                        s.streaming = false;
                        s.disconnect_occurred = true;
                        return true;
                    }
                    false
                });
                self.link.disconnected(handle);
                self.sink.link_down(handle);
                self.publish_link();
                if self.media_acl == Some(handle) {
                    self.media_acl = None;
                    self.stats.controller_backlog.store(0, Ordering::Relaxed);
                }
                tracing::debug!(
                    "disconnection of handle 0x{handle:04X}: a2dp link lost {lost}, hfp acl {:?}, streaming {}",
                    self.hfp_acl,
                    self.streaming
                );
                if lost {
                    self.set_streaming(stack, false);
                    if let Some(le) = self.le.as_mut() {
                        le.run(stack, |ctx| ctx.set_a2dp_streaming(false));
                    }
                    self.send_link_reads(stack);
                    self.can_send_requested = false;
                    self.stats.queue_depth.store(0, Ordering::Relaxed);
                    self.stats.queue_wait_ms.store(0, Ordering::Relaxed);
                    tracing::warn!("connection lost");
                    let _ = self.events.send(HostEvent::ConnectionLost);
                }
            }
            HCI_EVENT_A2DP_META if !self.outputs.owns(le16(p, 3).unwrap_or(0)) => self.handle_a2dp(stack, p),
            HCI_EVENT_AVRCP_META => self.handle_avrcp(stack, p),
            _ => {}
        }
    }

    fn on_working(&mut self, stack: &Stack) {
        let elapsed = self.init_started.elapsed().as_millis();
        tracing::info!("HCI ready (took {elapsed} ms)");
        // A Realtek download read back below settles the HCI version later
        let mut verifying = false;
        tracing::debug!(
            "realtek check: pid 0x{:04X}, version seen {}, first LMP subversion 0x{:04X} (ROM {})",
            self.setup.realtek_pid,
            self.rtk_version_seen,
            self.rtk_lmp_first,
            is_realtek_rom_lmp(self.rtk_lmp_first)
        );
        if self.setup.realtek_pid != 0 {
            if self.rtk_version_seen {
                // Judged by the LMP subversion, as BTstack's Realtek driver
                // does: firmware loaded in an earlier session survives until
                // the adapter loses power, and the download is then skipped
                if !is_realtek_rom_lmp(self.rtk_lmp_first) {
                    tracing::info!(
                        "Realtek firmware already running from an earlier session (LMP subversion 0x{:04X}), download skipped",
                        self.rtk_lmp_first
                    );
                } else if let [fw, ..] = self.missing_realtek_files(false).as_slice() {
                    // Issue #81: without the firmware file there was nothing
                    // to download, the controller stays on its ROM code
                    tracing::warn!(
                        "Realtek firmware NOT loaded (LMP subversion 0x{:04X} is the ROM code; {fw} missing in the firmware folder)",
                        self.rtk_lmp_first
                    );
                    self.shared.update(|s| s.realtek_rom = true);
                } else {
                    // HCI init read the version only before the download
                    self.rtk_verify_tries = RTK_VERIFY_TRIES;
                    verifying = true;
                    self.verify_realtek_download(stack);
                }
            } else if let Some(company) = self.controller_company.filter(|&c| c != COMPANY_ID_REALTEK) {
                // Another adapter on WinUSB opened instead of the Realtek
                // one: its quick init says nothing about Realtek firmware
                tracing::warn!(
                    "the opened controller is {} (company 0x{company:04X}), not the Realtek chip 0x{:04X} the setup is for: no Realtek firmware check",
                    crate::chips::company_name(company).unwrap_or("unknown"),
                    self.setup.realtek_pid
                );
            } else if elapsed < 500 {
                tracing::warn!("HCI init took < 500 ms: Realtek firmware likely NOT loaded");
                self.shared.update(|s| s.realtek_rom = true);
            }
        }
        // The shared radio: Windows' scans see what this one reports (the
        // broker forwards the selected peripheral's advertisements). Active,
        // a 10 ms window every 160 ms, leaving the radio to classic audio.
        if self.setup.shared_radio
            && stack.le_set_scan_params(true, SHARED_RADIO_SCAN_INTERVAL, SHARED_RADIO_SCAN_WINDOW, 0)
                == ERROR_CODE_SUCCESS
        {
            stack.le_start_scan();
            tracing::info!("shared radio: observing LE advertisements during classic audio");
        }
        self.completed_by_handle.clear();
        self.acl_tx_times.clear();
        // MediaTek controllers: the ISO setup command, or Developer > Debug's
        // (set to go before reset, the MediaTek loader sent that already)
        self.debug_command_sent = None;
        self.debug_command = crate::debug_command::after_init(self.controller_company == Some(0x0046));
        crate::le::iso_send::depth_for_controller(self.controller_company == Some(0x0046));
        self.send_debug_command(stack);
        let le_audio_capable = stack.controller_iso() == Some(true);
        tracing::info!(
            "controller: LE Audio isochronous channels {}",
            if le_audio_capable { "supported" } else { "not supported" }
        );
        self.shared.update(|s| {
            s.hci_ready = true;
            s.hci_off = false;
            s.le_audio_capable = le_audio_capable;
            s.init_done = Some(Ok(()));
            if !verifying {
                s.hci_version_settled = true;
            }
        });
        self.afh_ticks = 0;
        self.afh_policy_version_seen = None;
        self.afh_sent_map = None;
        self.link.reset();
        self.afh_history.clear();
        self.afh_history_handle = None;
        stack.timer_start(TIMER_AFH, 200);
    }

    /// Drops `addr`'s LE bonds from the bonds files the running stack does
    /// not hold: the shared one and the other adapters' ones
    pub(crate) fn forget_le_bond_in_other_files(&self, addr: &[u8; 6]) {
        let shared = match self.le.as_ref() {
            Some(le) => le.shared_bonds_file().map(std::path::Path::to_path_buf),
            None => self.setup.le_keys.as_ref().map(|k| k.bonds_file.clone()),
        };
        let Some(shared) = shared else { return };
        // Until the adapter's address is read the stack holds the shared file
        let held = match self.le_bonds_adapter {
            Some(local) => crate::le_bond_file::adapter_file(&shared, &local),
            None => shared.clone(),
        };
        match crate::le_bond_file::forget_except(&shared, Some(&held), addr) {
            Ok(n) => tracing::debug!("LE bond forgotten: {n} more in the other adapters' files"),
            Err(e) => {
                tracing::warn!("LE bond forgotten: another adapter's bonds file cannot be changed ({})", e.kind())
            }
        }
    }

    /// Drops `addr`'s link key from the files the running stack does not
    /// hold: the shared one and the other adapters' ones
    pub(crate) fn forget_link_key_in_other_files(&self, addr: &[u8; 6]) {
        let Some(shared) = self.setup.link_key_file.as_deref() else { return };
        let held = self.link_keys_adapter.map(|local| crate::link_keys::adapter_file(shared, &local));
        crate::link_keys::forget_except(shared, Some(held.as_deref().unwrap_or(shared)), addr);
    }

    /// The adapter in use, once HCI init read its address (its link keys
    /// and LE bonds are its own files from then on)
    pub(crate) fn adapter_address(&self) -> Option<[u8; 6]> {
        self.link_keys_adapter
    }

    /// HCI init read the adapter's address: its own link keys from now on
    /// (once per run; a later Read BD_ADDR is a probe)
    fn use_adapter_link_keys(&mut self, stack: &Stack, local: [u8; 6]) {
        if self.link_keys_adapter.is_some() {
            return;
        }
        self.link_keys_adapter = Some(local);
        if let Some(file) = &self.setup.link_key_file {
            stack.set_link_key_store(Some(Box::new(FileLinkKeyStore::open_for_adapter(file, &local))));
        }
    }

    /// HCI init read the adapter's address: LE uses that adapter's own
    /// bonds from now on (once per run; a later Read BD_ADDR is a probe)
    fn use_adapter_bonds(&mut self, stack: &Stack, local: [u8; 6]) {
        if self.le_bonds_adapter.is_some() || !stack.le_initialized() {
            return;
        }
        self.le_bonds_adapter = Some(local);
        if let Some(le) = self.le.as_mut() {
            le.use_adapter_bonds(stack, &local);
        } else if let Some(keys) = self.setup.le_keys.as_ref() {
            stack.le_replace_store(Box::new(crate::le_bond_file::TlvFile::open_for_adapter(&keys.bonds_file, &local)));
            if let Some(imported) = keys.imported_bonds_file.as_deref() {
                crate::le_import::apply(stack, imported);
            }
        }
    }

    fn on_local_version(&mut self, stack: &Stack, p: &[u8]) {
        // Command Complete: [5] status [6] HCI version [9] LMP version
        // [10..11] manufacturer [12..13] LMP subversion
        if u8_at(p, 5) != Some(0) {
            tracing::debug!("Read Local Version failed (status {:?})", u8_at(p, 5));
            return;
        }
        let hci_ver = u8_at(p, 6).unwrap_or(0);
        if let Some(v) = u8_at(p, 6) {
            self.shared.update(|s| s.hci_version = Some(v));
        }
        let manufacturer = le16(p, 10).unwrap_or(0);
        let lmp_subver = le16(p, 12).unwrap_or(0);
        tracing::debug!(
            "local version: HCI revision 0x{:04X}, LMP version {}, state {:?}, verify pending {}",
            le16(p, 7).unwrap_or(0),
            u8_at(p, 9).unwrap_or(0),
            stack.hci_state(),
            self.rtk_verify_pending
        );
        tracing::info!(
            "controller: company 0x{manufacturer:04X} ({}), HCI version {hci_ver}, LMP subversion 0x{lmp_subver:04X}",
            crate::chips::company_name(manufacturer).unwrap_or("unknown")
        );
        self.controller_company = Some(manufacturer);
        self.shared.update(|s| s.controller_company = Some(manufacturer));
        if manufacturer == COMPANY_ID_REALTEK && self.setup.realtek_pid != 0 {
            // The first read of an init comes before the firmware download
            if !self.rtk_version_seen {
                self.rtk_lmp_first = lmp_subver;
            }
            self.rtk_version_seen = true;
            if self.rtk_verify_pending {
                self.rtk_verify_pending = false;
                self.shared.update(|s| s.hci_version_settled = true);
                if is_realtek_rom_lmp(lmp_subver) {
                    tracing::warn!(
                        "Realtek firmware NOT loaded (LMP subversion 0x{lmp_subver:04X} is the ROM code); check the firmware files"
                    );
                    self.shared.update(|s| s.realtek_rom = true);
                } else {
                    tracing::info!(
                        "Realtek firmware loaded (LMP subversion 0x{:04X} -> 0x{lmp_subver:04X})",
                        self.rtk_lmp_first
                    );
                }
            }
        }
        // A Realtek controller no Realtek setup ran for (an ID no table
        // knows, issue #808): on its ROM code, firmware the stack never
        // loads. Told as the Realtek ROM case is, once per start.
        if rom_without_setup(
            manufacturer,
            lmp_subver,
            self.setup.realtek_pid,
            self.loader_ok,
            self.setup.virtual_controller,
        ) && !self.shared.lock().realtek_rom
        {
            tracing::warn!(
                "Realtek controller on its ROM code (LMP subversion 0x{lmp_subver:04X}) and no Realtek firmware set up for it: \
                 it cannot connect or stream"
            );
            crate::driver_files::note_rom();
            self.shared.update(|s| s.realtek_rom = true);
        }
        if let Some(why) = missing_loader_warning(manufacturer, self.loader_ok, self.setup.virtual_controller) {
            tracing::warn!("{why}");
        }
        // Broadcom (Cypress / Infineon map to it inside BTstack): the
        // PatchRAM goes in during custom init, which follows this command;
        // after the upload BTstack resets without re-reading the version
        if self.bcm_checked || self.setup.realtek_pid != 0 || self.setup.virtual_controller {
            return;
        }
        if manufacturer != COMPANY_ID_BROADCOM || stack.hci_state() != HciState::Initializing {
            return;
        }
        self.bcm_checked = true;
        tracing::debug!(
            "broadcom: looking for PatchRAM in the firmware folder for adapters {:04X?}",
            self.setup.broadcom_ids
        );
        match find_bcm_hcd(&self.setup.firmware_dir, &self.setup.broadcom_ids) {
            Some(path) => {
                tracing::info!("Broadcom PatchRAM {}", crate::driver_files::file_name(&path));
                stack.set_chipset_bcm(&path.to_string_lossy());
            }
            None => {
                tracing::info!("Broadcom controller: no usable .hcd in the firmware folder, running ROM firmware");
                crate::driver_files::note_rom();
            }
        }
    }

    // ======================================================================
    // A2DP / AVDTP
    // ======================================================================

    fn handle_sep(&mut self, p: &[u8]) {
        if event_type(p) != Some(HCI_EVENT_AVDTP_META) {
            return;
        }
        match subevent(p) {
            Some(AVDTP_SUBEVENT_SIGNALING_SEP_FOUND) => {
                let (seid, in_use, media, sep_type) = (
                    u8_at(p, 5).unwrap_or(0),
                    u8_at(p, 6).unwrap_or(0) != 0,
                    u8_at(p, 7).unwrap_or(0xFF),
                    u8_at(p, 8).unwrap_or(0xFF),
                );
                if sep_type == AVDTP_SINK && media == AVDTP_AUDIO {
                    self.sep_sinks += 1;
                    if in_use {
                        self.sep_sinks_in_use += 1;
                    }
                }
                tracing::info!(
                    "remote SEP {seid}: {} {}{}",
                    if sep_type == AVDTP_SINK { "sink" } else { "source" },
                    if media == AVDTP_AUDIO { "audio" } else { "other" },
                    if in_use { ", IN USE (codec not queried)" } else { "" }
                );
            }
            Some(AVDTP_SUBEVENT_SIGNALING_SEP_DICOVERY_DONE) => {
                // Counted per discovery: a later one replaces the result
                tracing::debug!(
                    "SEP discovery done: {} audio sink(s), {} in use",
                    self.sep_sinks,
                    self.sep_sinks_in_use
                );
                self.caps.audio_sinks = self.sep_sinks;
                self.caps.audio_sinks_in_use = self.sep_sinks_in_use;
                self.sep_sinks = 0;
                self.sep_sinks_in_use = 0;
                if self.caps.audio_sinks_in_use > 0 {
                    tracing::info!(
                        "remote SEPs in use by another connection: {} of {} audio sink SEP(s); their codecs stay unavailable \
                         while the device streams to it (e.g. a phone on a dual connection)",
                        self.caps.audio_sinks_in_use,
                        self.caps.audio_sinks
                    );
                }
            }
            _ => {}
        }
    }

    fn handle_a2dp(&mut self, stack: &Stack, p: &[u8]) {
        match subevent(p) {
            Some(A2DP_SUBEVENT_SIGNALING_CONNECTION_ESTABLISHED) => {
                let (Some(cid), Some(handle), Some(status)) = (le16(p, 3), le16(p, 11), u8_at(p, 13)) else { return };
                if self.a2dp_cid != 0 && cid != self.a2dp_cid {
                    // Late event of an old / aborted connection: must not
                    // clobber the one being established
                    tracing::info!(
                        "ignoring a signaling event of stale cid 0x{cid:04x} (current 0x{:04x})",
                        self.a2dp_cid
                    );
                    return;
                }
                self.a2dp_cid = cid;
                if status != ERROR_CODE_SUCCESS {
                    tracing::warn!("signaling connection failed (0x{status:02x})");
                    let failure = signaling_failure(status);
                    tracing::debug!(
                        "signaling connection failed: cid 0x{cid:04X}, status 0x{status:02X} ({}) -> {failure:?}",
                        hci_error_string(status)
                    );
                    self.shared.update(|s| {
                        s.last_connect_failure = Some(failure);
                        s.connect_done = Some(false);
                    });
                } else {
                    tracing::info!("signaling connection established (cid 0x{cid:04x}, handle 0x{handle:04x})");
                    // Not done yet: the capability discovery follows, also
                    // on a connection the device opened
                    self.caps = Default::default();
                    self.shared.update(|s| {
                        s.a2dp_con_handle = Some(handle & 0x0FFF);
                        // A device may configure and open the stream itself
                        s.stream_config = None;
                        s.stream_done = None;
                    });
                    self.link.a2dp_opened(stack, handle & 0x0FFF);
                    self.publish_link();
                    self.send_link_reads(stack);
                }
            }
            Some(A2DP_SUBEVENT_SIGNALING_MEDIA_CODEC_OTHER_CAPABILITY) => {
                let seid = u8_at(p, 5).unwrap_or(0);
                let len = le16(p, 9).unwrap_or(0) as usize;
                // The length is the remote's; BTstack copies at most 30
                // bytes (AVDTP_MAX_MEDIA_CODEC_INFORMATION_LENGTH): aptX
                // Adaptive's 40 arrive cut to 30, which still hold all it uses
                let Some(info) = p.get(11..).map(|rest| &rest[..len.min(rest.len())]) else { return };
                tracing::debug!("SEID {seid} codec capability (header {:02X?}): {info:02X?}", p.get(3..11));
                match self.caps.add_vendor(seid, info) {
                    VendorCapability::Taken(kind) => {
                        // A source-timed stream (the profile's choice, made
                        // in the core) starts from a piconet clock reading
                        // and follows the later ones: ask for it before the
                        // stream is set up
                        if kind == codec::CodecKind::AptxAdaptive {
                            // Not held while the command goes out
                            let handle = self.shared.lock().a2dp_con_handle;
                            if let Some(handle) = handle {
                                self.link.piconet_clock_wanted(handle);
                                self.send_link_reads(stack);
                            }
                        }
                        tracing::info!("remote supports {kind} (SEID {seid}, {info:02X?})")
                    }
                    VendorCapability::Ignored(kind, why) => {
                        tracing::info!("remote supports {kind} (SEID {seid}) - {why}, ignored")
                    }
                    VendorCapability::AptxAdaptive => tracing::info!(
                        "remote supports aptX Adaptive (SEID {seid}) - not built in; classic aptX is used only \
                         if the remote lists it"
                    ),
                    VendorCapability::Unknown { vendor_id, codec_id } => tracing::info!(
                        "remote vendor codec 0x{vendor_id:08X}/0x{codec_id:04X} (SEID {seid}) - unsupported"
                    ),
                    VendorCapability::TooShort => {}
                }
            }
            Some(A2DP_SUBEVENT_SIGNALING_MEDIA_CODEC_SBC_CAPABILITY) => {
                let seid = u8_at(p, 5).unwrap_or(0);
                // 12111111111: subevent, cid, SEID, media type, then the
                // bitmaps and the bitpool range
                let at = |i: usize| u8_at(p, i).unwrap_or(0);
                tracing::debug!("SEID {seid} SBC capability event: {:02X?}", p.get(3..));
                let sbc = SbcCapabilities {
                    sampling_frequency: at(7),
                    channel_mode: at(8),
                    block_length: at(9),
                    subbands: at(10),
                    allocation_method: at(11),
                    min_bitpool: at(12),
                    max_bitpool: at(13),
                };
                self.caps.add_sbc_caps(seid, sbc);
                tracing::info!(
                    "remote supports SBC (SEID {seid}, frequencies 0x{:X}, channel modes 0x{:X}, blocks 0x{:X}, \
                     subbands 0x{:X}, allocation 0x{:X}, bitpool {}-{}){}",
                    sbc.sampling_frequency,
                    sbc.channel_mode,
                    sbc.block_length,
                    sbc.subbands,
                    sbc.allocation_method,
                    sbc.min_bitpool,
                    sbc.max_bitpool,
                    match sbc.xq_refusal() {
                        None => " - SBC XQ possible".to_string(),
                        Some(why) => format!(" - no SBC XQ: {why}"),
                    }
                );
            }
            Some(A2DP_SUBEVENT_SIGNALING_MEDIA_CODEC_MPEG_AAC_CAPABILITY) => {
                let seid = u8_at(p, 5).unwrap_or(0);
                // 1211121311: subevent, cid, SEID, media type, object types,
                // frequencies, channels, bit rate, VBR, DRC
                let at = |i: usize| u8_at(p, i).unwrap_or(0);
                tracing::debug!("SEID {seid} AAC capability event: {:02X?}", p.get(3..));
                let aac = AacCapabilities {
                    object_types: at(7),
                    sampling_frequency: le16(p, 8).unwrap_or(0),
                    channels: at(10),
                    bit_rate: le24(p, 11).unwrap_or(0),
                    vbr: at(14) != 0,
                };
                self.caps.add_aac_caps(seid, aac);
                tracing::info!(
                    "remote supports AAC (SEID {seid}, object types 0x{:X}, frequencies 0x{:X}, channels 0x{:X}, \
                     bit rate {}, VBR {}){}",
                    aac.object_types,
                    aac.sampling_frequency,
                    aac.channels,
                    aac.bit_rate,
                    aac.vbr,
                    if aac.usable() { "" } else { " - not usable" }
                );
            }
            Some(A2DP_SUBEVENT_SIGNALING_CAPABILITIES_COMPLETE) => {
                let c = &self.caps;
                tracing::info!(
                    "capability discovery complete (LDAC={} aptX HD={} aptX LL={} aptX={} aptX Adaptive={}{} \
                     SBC={} SBC XQ={} AAC={} LHDC V5={} Opus={} Opus 05={} SSC={} FastStream={}{})",
                    c.ldac.is_some(),
                    c.aptx_hd.is_some(),
                    c.aptx_ll.is_some(),
                    c.aptx.is_some(),
                    c.aptx_adaptive,
                    if c.aptx_adaptive && c.aptxad.is_none() { " [not usable]" } else { "" },
                    c.sbc.is_some(),
                    c.has(CodecKind::SbcXq),
                    c.aac.is_some(),
                    c.lhdcv5.is_some(),
                    c.opus.is_some(),
                    c.opus05.is_some(),
                    c.ssc.is_some(),
                    c.faststream.is_some(),
                    if c.audio_sinks_in_use > 0 {
                        format!(", {} of {} audio sink SEP(s) in use", c.audio_sinks_in_use, c.audio_sinks)
                    } else {
                        String::new()
                    }
                );
                let caps = self.caps.clone();
                tracing::debug!("remote caps: {caps:?}");
                self.shared.update(|s| {
                    s.remote_caps = caps;
                    s.connected = true;
                    s.connect_done = Some(true);
                });
                // AVRCP for volume and buttons
                if let Some(addr) = self.remote_addr
                    && let Err(status) = stack.avrcp_connect(&addr)
                {
                    tracing::warn!("AVRCP connect request failed (0x{status:02x})");
                } else {
                    tracing::debug!("AVRCP connect requested");
                }
            }
            Some(A2DP_SUBEVENT_SIGNALING_CAPABILITIES_DONE) => {
                tracing::debug!("capabilities of SEID {:?} done", u8_at(p, 5));
            }
            Some(A2DP_SUBEVENT_COMMAND_ACCEPTED) => {
                tracing::debug!(
                    "A2DP command accepted (cid 0x{:04X}, local SEID {:?}, initiator {:?}, signal {:02X?})",
                    le16(p, 3).unwrap_or(0),
                    u8_at(p, 5),
                    u8_at(p, 6),
                    u8_at(p, 7)
                );
            }
            Some(A2DP_SUBEVENT_STREAM_STOPPED) => {
                tracing::debug!("stream stopped (local SEID {:?})", u8_at(p, 5));
            }
            Some(A2DP_SUBEVENT_SIGNALING_MEDIA_CODEC_SBC_CONFIGURATION)
            | Some(A2DP_SUBEVENT_SIGNALING_MEDIA_CODEC_MPEG_AAC_CONFIGURATION)
            | Some(A2DP_SUBEVENT_SIGNALING_MEDIA_CODEC_OTHER_CONFIGURATION) => {
                tracing::debug!("codec configuration event: {:02X?}", p.get(2..));
                let local = u8_at(p, 5).unwrap_or(0);
                tracing::info!("codec configured (local {local}, remote {})", u8_at(p, 6).unwrap_or(0));
                let info = (subevent(p) == Some(A2DP_SUBEVENT_SIGNALING_MEDIA_CODEC_OTHER_CONFIGURATION))
                    .then(|| le16(p, 11).and_then(|n| p.get(13..13 + n as usize)).map(<[u8]>::to_vec))
                    .flatten();
                self.shared.update(|s| s.stream_config = Some((local, info)));
            }
            Some(A2DP_SUBEVENT_STREAM_ESTABLISHED) => {
                let status = u8_at(p, 13).unwrap_or(0xFF);
                tracing::debug!(
                    "stream established event: cid 0x{:04X}, local SEID {:?}, remote SEID {:?}, status 0x{status:02X}",
                    le16(p, 3).unwrap_or(0),
                    u8_at(p, 11),
                    u8_at(p, 12)
                );
                if status != ERROR_CODE_SUCCESS {
                    tracing::warn!("stream establishment failed (0x{status:02x})");
                    self.shared.update(|s| s.stream_done = Some(false));
                    return;
                }
                self.local_seid = u8_at(p, 11).unwrap_or(0);
                self.remote_seid = u8_at(p, 12).unwrap_or(0);
                let remote_mtu = stack.a2dp_max_media_payload_size(self.a2dp_cid, self.local_seid).unwrap_or(679);
                // Encoders size packets from this; the limit also keeps every
                // payload within a queue slot
                let limit = self.controls.media_payload_limit.load(Ordering::Acquire) as u16;
                let mtu = remote_mtu.min(limit);
                tracing::info!(
                    "stream established (local {}, remote {}, mtu {remote_mtu}, used {mtu}, limit {limit})",
                    self.local_seid,
                    self.remote_seid
                );
                self.shared.update(|s| {
                    s.media_mtu = mtu;
                    s.stream_done = Some(true);
                });
                self.connect_hfp(stack);
            }
            Some(A2DP_SUBEVENT_SIGNALING_DELAY_REPORTING_CAPABILITY) => {
                tracing::debug!("remote SEID {} supports delay reporting", u8_at(p, 5).unwrap_or(0));
            }
            Some(A2DP_SUBEVENT_SIGNALING_DELAY_REPORT) => {
                // The sink's playout delay, from when a packet arrives until
                // it is heard, in 100 us units (AVDTP 8.19); sent after the
                // configuration and again when it changes
                let delay = le16(p, 6).unwrap_or(0);
                self.stats.set_sink_delay(Some(delay));
                tracing::info!(
                    "device delay report: {:.1} ms (effective host queue cap {} ms)",
                    f64::from(delay) / 10.0,
                    self.stats.effective_queue_max_wait().as_millis()
                );
            }
            Some(A2DP_SUBEVENT_STREAM_STARTED) => {
                tracing::info!("streaming started");
                let (a2dp_handle, media_mtu) = {
                    let s = self.shared.lock();
                    (s.a2dp_con_handle, s.media_mtu)
                };
                self.media_acl = a2dp_handle;
                self.sample_controller_backlog(stack);
                self.stats.mark_stream_start();
                self.link.stream_started(self.media_acl);
                let prefer_2dh5 = prefer_2dh5_modulation(self.stream_codec, media_mtu);
                self.link.set_prefer_2dh5(self.media_acl, prefer_2dh5);
                if prefer_2dh5 {
                    tracing::info!(
                        "transport: preferring robust 2-DH5 modulation (π/4-DQPSK) for {:?} (mtu {media_mtu})",
                        self.stream_codec
                    );
                }
                if let Some(acl) = self.media_acl {
                    if self.link.supports_qos_setup() {
                        let _ = stack.gap_qos_set_a2dp_best_effort(acl, A2DP_QOS_LATENCY_US);
                    } else {
                        tracing::info!("transport: controller does not list HCI_QoS_Setup (0x0807), skipping");
                    }
                }
                self.send_link_reads(stack);
                self.publish_link();
                self.set_streaming(stack, true);
                if let Some(le) = self.le.as_mut() {
                    le.run(stack, |ctx| ctx.set_a2dp_streaming(true));
                }
                stack.timer_start(TIMER_STALL_WATCH, crate::stall_watch::TICK.as_millis() as u32);
                self.can_send_requested = false;
                self.shared.update(|s| {
                    s.streaming = true;
                    s.start_done = Some(true);
                });
                self.kick_media(stack);
            }
            Some(A2DP_SUBEVENT_STREAMING_CAN_SEND_MEDIA_PACKET_NOW) => self.can_send_now(stack),
            Some(A2DP_SUBEVENT_STREAM_SUSPENDED) => {
                tracing::info!("stream suspended");
                self.set_streaming(stack, false);
                if let Some(le) = self.le.as_mut() {
                    le.run(stack, |ctx| ctx.set_a2dp_streaming(false));
                }
                self.send_link_reads(stack);
                self.shared.update(|s| {
                    s.streaming = false;
                    s.profiles_closing &= !CLOSING_SUSPEND;
                });
            }
            Some(A2DP_SUBEVENT_STREAM_RELEASED) => {
                tracing::info!("stream released");
                if let Some(le) = self.le.as_mut() {
                    le.run(stack, |ctx| ctx.set_a2dp_streaming(false));
                }
                self.set_streaming(stack, false);
                self.send_link_reads(stack);
                self.shared.update(|s| {
                    s.streaming = false;
                    s.profiles_closing &= !CLOSING_SUSPEND;
                });
            }
            Some(A2DP_SUBEVENT_SIGNALING_CONNECTION_RELEASED) => {
                let cid = le16(p, 3).unwrap_or(0);
                if self.a2dp_cid != 0 && cid != self.a2dp_cid {
                    // Late release of an old / aborted connection
                    tracing::info!(
                        "ignoring a signaling release of stale cid 0x{cid:04x} (current 0x{:04x})",
                        self.a2dp_cid
                    );
                    return;
                }
                // Closes the headphones still have to confirm: the link is
                // dropped after them (drop_acl_link), as some firmware hangs
                // when the link goes down with these closes open (issue #602)
                let mut closing = 0;
                if self.avrcp_cid != 0 {
                    if stack.avrcp_disconnect(self.avrcp_cid) == ERROR_CODE_SUCCESS {
                        closing |= CLOSING_AVRCP;
                    }
                    self.avrcp_cid = 0;
                }
                if let Some(acl) = self.hfp_acl.take() {
                    if let Some(e) = self.voice.stop(stack) {
                        let _ = self.events.send(e);
                    }
                    if stack.hfp_ag_release(acl) == ERROR_CODE_SUCCESS {
                        closing |= CLOSING_HFP;
                    }
                }
                // A Suspend still open is answered on the channel just
                // closed, or never
                self.shared.update(|s| s.profiles_closing = (s.profiles_closing & !CLOSING_SUSPEND) | closing);
                if let Some(addr) = self.remote_addr {
                    self.rfcomm.close_device(stack, addr);
                    self.l2cap.close_device(stack, addr);
                }
                self.shared.update(|s| s.battery = None);
                if self.a2dp_cid == 0 {
                    // No current connection: wake a pending disconnect wait,
                    // but report no loss
                    tracing::info!("signaling connection released (cid 0x{cid:04x}, no current connection)");
                    self.shared.update(|s| s.released = true);
                    return;
                }
                tracing::info!("signaling connection released (cid 0x{cid:04x})");
                self.a2dp_cid = 0;
                self.stop_esco_watch(stack);
                self.set_streaming(stack, false);
                if let Some(le) = self.le.as_mut() {
                    le.run(stack, |ctx| ctx.set_a2dp_streaming(false));
                }
                self.send_link_reads(stack);
                self.can_send_requested = false;
                self.stats.queue_depth.store(0, Ordering::Relaxed);
                self.stats.set_sink_delay(None);
                self.shared.update(|s| {
                    // Released before the capability discovery finished (the
                    // device ended the link right after accepting the
                    // channel, #671): the connect fails now instead of at its
                    // timeout. BtHost::connect learns from the link's
                    // disconnection reason whether the device ended it.
                    if s.connect_done.is_none() && !s.connected {
                        tracing::debug!("signaling released before the capability discovery finished");
                        s.last_connect_failure.get_or_insert(ConnectFailure::LinkLost);
                        s.connect_done = Some(false);
                    }
                    s.connected = false;
                    s.streaming = false;
                    s.disconnect_occurred = true;
                    s.link_lost_reason = 0;
                    s.released = true;
                });
                let _ = self.events.send(HostEvent::ConnectionLost);
            }
            Some(A2DP_SUBEVENT_COMMAND_REJECTED) => {
                // 12111: cid, local seid, is initiator, signal identifier.
                // A rejected SET_CONFIGURATION / START of ours ends its wait
                // now instead of at the timeout (BTstack reports neither as
                // a failed STREAM_ESTABLISHED / STREAM_STARTED).
                let initiator = u8_at(p, 6).unwrap_or(0) != 0;
                let signal = u8_at(p, 7).unwrap_or(0);
                tracing::debug!(
                    "A2DP command rejected: cid 0x{:04X}, local SEID {:?}, waits (stream, start): {:?}",
                    le16(p, 3).unwrap_or(0),
                    u8_at(p, 5),
                    {
                        let s = self.shared.lock();
                        (s.stream_done, s.start_done)
                    }
                );
                tracing::warn!(
                    "A2DP command rejected (signal 0x{signal:02x}{})",
                    if initiator { "" } else { ", remote's" }
                );
                if initiator {
                    match signal {
                        AVDTP_SI_SET_CONFIGURATION => self.shared.update(|s| {
                            s.stream_done.get_or_insert(false);
                        }),
                        AVDTP_SI_START => self.shared.update(|s| {
                            s.start_done.get_or_insert(false);
                        }),
                        AVDTP_SI_SUSPEND => self.shared.update(|s| s.profiles_closing &= !CLOSING_SUSPEND),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    // ======================================================================
    // AVRCP
    // ======================================================================

    /// HFP/SCO telephony is intentionally stripped in this lean Hi-Fi audio build
    /// (playback-only, zero hands-free profile interference).
    fn connect_hfp(&mut self, _stack: &Stack) {
        tracing::debug!("HFP: disabled in lean Hi-Fi audio build");
    }

    fn handle_hfp(&mut self, stack: &Stack, p: &[u8]) {
        self.voice.on_hf_activity();
        match subevent(p) {
            Some(HFP_SUBEVENT_SERVICE_LEVEL_CONNECTION_ESTABLISHED) => {
                let status = u8_at(p, 5).unwrap_or(0xFF);
                if status == 0 {
                    self.hfp_acl = le16(p, 3);
                    self.voice.on_slc_established();
                    tracing::debug!("HFP: service level connection on ACL {:04X?}", self.hfp_acl);
                    tracing::info!("HFP: service level connection established");
                    // The voice codecs the headphones listed (AT+BAC): the
                    // Codecs screen shows them (issue #86)
                    if let Some(acl) = self.hfp_acl {
                        let codecs: Vec<&'static str> =
                            stack.hfp_ag_remote_codecs(acl).into_iter().filter_map(crate::voice::codec_key).collect();
                        tracing::info!("HFP: the headphones' voice codecs: {}", codecs.join(", "));
                        let _ = self.events.send(HostEvent::VoiceCodecs(codecs));
                    }
                } else {
                    tracing::info!("HFP: service level connection failed (0x{status:02x})");
                    // RFCOMM DM: the headphones have HFP but refuse it to us,
                    // seen while a phone held it (multipoint)
                    if status == ERROR_CODE_CONNECTION_REJECTED_DUE_TO_LIMITED_RESOURCES {
                        tracing::info!("HFP: refused by the headphones (another device may hold HFP): battery unknown");
                        self.shared.update(|s| s.battery = None);
                        let _ = self.events.send(HostEvent::BatteryRefused);
                    }
                }
            }
            Some(HFP_SUBEVENT_SERVICE_LEVEL_CONNECTION_RELEASED) => {
                tracing::info!("HFP: service level connection released");
                self.hfp_acl = None;
                self.shared.update(|s| s.profiles_closing &= !CLOSING_HFP);
                if let Some(e) = self.voice.on_released() {
                    let _ = self.events.send(e);
                }
            }
            Some(HFP_SUBEVENT_AUDIO_CONNECTION_ESTABLISHED) => {
                if let Some(e) = self.voice.on_established(stack, p) {
                    let _ = self.events.send(e);
                }
                self.sync_speaker_gain(stack, None);
                // The microphone at full gain: the headphones otherwise keep
                // their own default, often low (issue #86); Windows' own
                // Bluetooth sets it too
                if let Some(acl) = self.voice.audio_acl() {
                    let status = stack.hfp_ag_set_microphone_gain(acl, crate::voice::MIC_GAIN);
                    tracing::debug!("HFP: microphone gain {} (0x{status:02x})", crate::voice::MIC_GAIN);
                }
            }
            Some(HFP_SUBEVENT_MICROPHONE_VOLUME) => {
                if let Some(gain) = u8_at(p, 5) {
                    tracing::info!("HFP: headphones' microphone gain {gain}");
                }
            }
            Some(HFP_SUBEVENT_SPEAKER_VOLUME) => {
                if let Some(gain) = u8_at(p, 5) {
                    self.on_speaker_gain(stack, gain);
                }
            }
            Some(HFP_SUBEVENT_AUDIO_CONNECTION_RELEASED) => {
                if let Some(e) = self.voice.on_released() {
                    let _ = self.events.send(e);
                }
            }
            // AT+BIEV: HF indicator 2, 0..100 percent
            Some(HFP_SUBEVENT_HF_INDICATOR) => {
                tracing::debug!("HFP: HF indicator {:04X?} = {:?}", le16(p, 5), u8_at(p, 7));
                if le16(p, 5) == Some(HFP_HF_INDICATOR_UUID_BATTERY_LEVEL)
                    && let Some(v) = u8_at(p, 7)
                {
                    tracing::info!("HFP: battery level {v}% (HF indicator)");
                    self.report_battery(v.min(100));
                }
            }
            // AT+IPHONEACCEV (Apple accessories): 0..9
            Some(HFP_SUBEVENT_APPLE_BATTERY_LEVEL) => {
                if let Some(v) = u8_at(p, 3) {
                    // 0 is 0-10%, 9 is 90-100% (as Android shows it)
                    let pct = (v.min(9) + 1) * 10;
                    tracing::info!("HFP: battery level {v} of 0-9 = {pct}% (Apple accessory)");
                    self.report_battery(pct);
                }
            }
            Some(sub) => tracing::debug!("HFP: subevent 0x{sub:02X}"),
            None => {}
        }
    }

    fn report_battery(&mut self, percent: u8) {
        self.shared.update(|s| s.battery = Some(percent));
        let _ = self.events.send(HostEvent::Battery(percent));
    }

    fn handle_avrcp(&mut self, stack: &Stack, p: &[u8]) {
        match subevent(p) {
            Some(AVRCP_SUBEVENT_CONNECTION_ESTABLISHED) => {
                let (Some(status), Some(cid)) = (u8_at(p, 3), le16(p, 4)) else { return };
                tracing::debug!(
                    "AVRCP connection event: cid 0x{cid:04X}, status 0x{status:02X} ({}), a2dp cid 0x{:04X}",
                    hci_error_string(status),
                    self.a2dp_cid
                );
                if status != ERROR_CODE_SUCCESS {
                    tracing::warn!("AVRCP connection failed (0x{status:02x})");
                    return;
                }
                if self.a2dp_cid == 0 {
                    // Requested at capability discovery, but A2DP was torn
                    // down before it came up: an orphan AVRCP link keeps the
                    // ACL open and makes the next avrcp_connect fail
                    tracing::info!("AVRCP connected (cid 0x{cid:04x}) after A2DP closed, disconnecting");
                    stack.avrcp_disconnect(cid);
                    return;
                }
                self.avrcp_cid = cid;
                tracing::info!("AVRCP connected (cid 0x{cid:04x})");
                self.volume_in_flight = None;
                // Remembered volume first, while AVRCP is idle, so the audio
                // does not start at the headphones' own (maybe loud) level
                let restore = self.controls.restore_volume.load(Ordering::Acquire);
                if restore >= 0 {
                    tracing::info!("AVRCP: restoring volume {restore} ({}%)", restore * 100 / 127);
                    self.controls.volume_request.store(restore, Ordering::Release);
                    self.send_pending_volume(stack);
                }
                let notify = stack.avrcp_enable_notification(cid, AVRCP_NOTIFICATION_EVENT_VOLUME_CHANGED);
                // Target side: buttons arrive as pass-through commands; the
                // playback status lets the headphones pick play or pause
                let support = stack.avrcp_target_support_event(cid, AVRCP_NOTIFICATION_EVENT_PLAYBACK_STATUS_CHANGED);
                tracing::debug!(
                    "AVRCP: volume notification 0x{notify:02X}, playback status event 0x{support:02X}, restore {restore}"
                );
                self.playback_status = AVRCP_PLAYBACK_STATUS_STOPPED;
                self.playback_prev_frames = self.stats.capture_frames.load(Ordering::Relaxed);
                self.playback_idle_ticks = 0;
                self.playback_hold_until = Instant::now();
                stack.timer_start(TIMER_PLAYBACK, PLAYBACK_TICK_MS);
            }
            Some(AVRCP_SUBEVENT_CONNECTION_RELEASED) => {
                tracing::info!("AVRCP disconnected (cid 0x{:04x})", le16(p, 3).unwrap_or(0));
                stack.timer_stop(TIMER_PLAYBACK);
                self.avrcp_cid = 0;
                self.shared.update(|s| s.profiles_closing &= !CLOSING_AVRCP);
                // A reconnect restores the non-zero volume the headphones had last
                // (never save 0 so a muted disconnect never silences reconnects)
                let c = &self.controls;
                let v = c.volume.load(Ordering::Acquire);
                if c.restore_volume.load(Ordering::Acquire) >= 0 && v > 0 {
                    tracing::debug!("AVRCP: restore volume follows the last one, {v}");
                    c.restore_volume.store(v, Ordering::Release);
                }
                c.volume.store(-1, Ordering::Release);
                c.volume_request.store(-1, Ordering::Release);
            }
            Some(AVRCP_SUBEVENT_NOTIFICATION_VOLUME_CHANGED) => {
                let vol = u8_at(p, 6).unwrap_or(0);
                tracing::info!("AVRCP volume changed to {vol} ({}%)", vol as u32 * 100 / 127);
                self.controls.volume.store(vol as i32, Ordering::Release);
                self.controls.remote_volume_seq.fetch_add(1, Ordering::Release);
                self.sync_speaker_gain(stack, Some(vol));
                let _ = self.events.send(HostEvent::Volume(vol));
                // AVRCP needs a new registration after each notification
                stack.avrcp_enable_notification(self.avrcp_cid, AVRCP_NOTIFICATION_EVENT_VOLUME_CHANGED);
                self.send_pending_volume(stack);
            }
            Some(AVRCP_SUBEVENT_SET_ABSOLUTE_VOLUME_RESPONSE) => {
                let vol = u8_at(p, 6).unwrap_or(0);
                tracing::info!("AVRCP absolute volume confirmed: {vol} ({}%)", vol as u32 * 100 / 127);
                self.volume_in_flight = None;
                self.controls.volume.store(vol as i32, Ordering::Release);
                // The UI follows what the headphones took, not only their own changes
                let _ = self.events.send(HostEvent::Volume(vol));
                self.send_pending_volume(stack);
            }
            Some(AVRCP_SUBEVENT_OPERATION) => {
                if le16(p, 3) != Some(self.avrcp_cid) {
                    tracing::debug!(
                        "AVRCP operation on cid {:04X?} ignored (current 0x{:04X})",
                        le16(p, 3),
                        self.avrcp_cid
                    );
                    return;
                }
                let (Some(op), Some(pressed)) = (u8_at(p, 5), u8_at(p, 6)) else { return };
                tracing::debug!("AVRCP operation 0x{op:02X} {}", if pressed != 0 { "pressed" } else { "released" });
                self.on_button(stack, op, pressed != 0);
            }
            Some(AVRCP_SUBEVENT_PLAY_STATUS_QUERY) => {
                // GetPlayStatus: no track length or position to report
                if let Some(cid) = le16(p, 3) {
                    tracing::debug!("AVRCP play status query (cid 0x{cid:04X}), status {}", self.playback_status);
                    stack.avrcp_target_play_status(cid, 0xFFFF_FFFF, 0xFFFF_FFFF, self.playback_status);
                }
            }
            _ => {}
        }
    }

    fn on_button(&mut self, stack: &Stack, op: u8, pressed: bool) {
        // The IPC clients get every known button, press and release, also
        // with the media keys off
        if let Some(button) = avrcp_button(op) {
            let _ = self.events.send(HostEvent::Button { button, pressed, le_audio: false });
        }
        // A button sends a press and then a release; act on the press
        if !pressed {
            return;
        }
        let key = match op {
            // Windows has one Play/Pause key. Headphones send PLAY or PAUSE
            // by what they believe the state is, which may be stale: a
            // toggle always does what the tap meant.
            AVRCP_OPERATION_ID_PLAY | AVRCP_OPERATION_ID_PAUSE => MediaKey::PlayPause,
            AVRCP_OPERATION_ID_STOP => MediaKey::Stop,
            AVRCP_OPERATION_ID_FORWARD => MediaKey::Next,
            AVRCP_OPERATION_ID_BACKWARD => MediaKey::Previous,
            _ => {
                // FAST_FORWARD / REWIND have no Windows media key; VOLUME_UP /
                // DOWN come from headphones without absolute volume, which
                // set their own level
                tracing::info!("AVRCP button 0x{op:02x} ignored");
                return;
            }
        };
        if !self.controls.media_keys.load(Ordering::Acquire) {
            tracing::info!("AVRCP button {key:?} ignored (media keys off)");
            return;
        }
        tracing::info!("AVRCP button {key:?} -> media key");
        let _ = self.events.send(HostEvent::MediaKey(key));
        // Tell the headphones the state the button asked for right away; the
        // capture check takes over once the player had time to react
        let status = match op {
            AVRCP_OPERATION_ID_PLAY => AVRCP_PLAYBACK_STATUS_PLAYING,
            AVRCP_OPERATION_ID_PAUSE => AVRCP_PLAYBACK_STATUS_PAUSED,
            AVRCP_OPERATION_ID_STOP => AVRCP_PLAYBACK_STATUS_STOPPED,
            _ => return,
        };
        self.set_playback_status(stack, status, "button");
        self.playback_hold_until = Instant::now() + PLAYBACK_HOLD;
        self.playback_idle_ticks = 0;
        self.playback_prev_frames = self.stats.capture_frames.load(Ordering::Relaxed);
    }

    fn set_playback_status(&mut self, stack: &Stack, status: u8, why: &str) {
        if self.avrcp_cid == 0 || status == self.playback_status {
            return;
        }
        let name = |s: u8| match s {
            AVRCP_PLAYBACK_STATUS_STOPPED => "stopped",
            AVRCP_PLAYBACK_STATUS_PLAYING => "playing",
            AVRCP_PLAYBACK_STATUS_PAUSED => "paused",
            _ => "other",
        };
        tracing::info!("AVRCP playback status {} -> {} ({why})", name(self.playback_status), name(status));
        self.playback_status = status;
        stack.avrcp_target_set_playback_status(self.avrcp_cid, status);
    }

    /// Adds the media packets the controller dropped since the last call to
    /// stats.controller_flushes (core's loss resync reads it)
    fn count_flushes(&mut self, stack: &Stack) {
        let flushes = stack.flush_occurred_count();
        // The count starts again with a new stack (enable_media_flush)
        let new = if flushes >= self.flushes_seen { flushes - self.flushes_seen } else { flushes };
        self.flushes_seen = flushes;
        if new > 0 {
            self.stats.controller_flushes.fetch_add(u64::from(new), Ordering::Relaxed);
        }
    }

    fn playback_tick(&mut self, stack: &Stack) {
        self.count_flushes(stack);
        // Loopback capture gets no audio while nothing plays: audio arriving
        // means playing, none for a while means paused
        let frames = self.stats.capture_frames.load(Ordering::Relaxed);
        let audio = frames != self.playback_prev_frames;
        self.playback_prev_frames = frames;
        self.playback_idle_ticks = if audio { 0 } else { self.playback_idle_ticks + 1 };
        if Instant::now() < self.playback_hold_until {
            return;
        }
        if audio {
            self.set_playback_status(stack, AVRCP_PLAYBACK_STATUS_PLAYING, "audio");
        } else if self.playback_idle_ticks >= PLAYBACK_IDLE_TICKS
            && self.playback_status == AVRCP_PLAYBACK_STATUS_PLAYING
        {
            self.set_playback_status(stack, AVRCP_PLAYBACK_STATUS_PAUSED, "no audio");
        }
    }

    // ======================================================================
    // AFH classification and radio readings
    // ======================================================================

    /// The next link detail reading, with a deadline for its answer
    fn send_link_reads(&mut self, stack: &Stack) {
        if self.link.send_next(stack) {
            stack.timer_start(TIMER_LINK_COMMAND, link_details::COMMAND_TIMEOUT.as_millis() as u32);
        }
    }

    /// A link detail command went unanswered. BTstack's slot stays taken
    /// until a Command Complete / Status comes, which would stop every later
    /// command (RSSI, AFH, the liveness probe, connects). Releasing it with a
    /// Command Status of our own is the safest way on: BTstack keeps nothing
    /// else for these commands, and a late answer only sets the slot free
    /// again. Not sending them at all would lose the remote chip for every
    /// controller that answers; a stall check would take the whole stack down
    /// for one diagnostics reading.
    fn link_command_timeout(&mut self, stack: &Stack) {
        let now = Instant::now();
        let Some(opcode) = self.link.overdue(now) else {
            // Fired early by the run loop's clock: wait for the rest, or the
            // unanswered command would hold the slot until the link ends
            if let Some(rest) = self.link.due_in(now) {
                stack.timer_start(TIMER_LINK_COMMAND, rest.as_millis() as u32 + 1);
            }
            return;
        };
        // Still held, and only by ours: no answer of any kind came since
        if stack.hci_state() == HciState::Working && !stack.can_send_command_now() {
            stack.release_command_slot(opcode, ERROR_CODE_UNKNOWN_HCI_COMMAND);
        }
    }
    /// Developer > Debug's command once BTstack can send one (HCI ready,
    /// then each AFH tick until it went)
    fn send_debug_command(&mut self, stack: &Stack) {
        if self.debug_command.is_none() || !stack.can_send_command_now() {
            return;
        }
        let Some(packet) = self.debug_command.take() else { return };
        let opcode = u16::from_le_bytes([packet[0], packet[1]]);
        let status = stack.cmd_raw(&packet);
        if packet == crate::debug_command::ISO_SETUP {
            tracing::info!("MediaTek controller: ISO setup command (FD98 56 01) sent: 0x{status:02X}");
        } else {
            tracing::info!("debug command {packet:02X?} sent (MediaTek controller): 0x{status:02X}");
        }
        if status == ERROR_CODE_SUCCESS {
            self.debug_command_sent = Some(opcode);
        }
    }

    fn afh_tick(&mut self, stack: &Stack) {
        if !self.shared.lock().hci_ready {
            return;
        }
        self.send_debug_command(stack);
        // Once an active stream has run long enough for the controller's own
        // baseband AFH assessment to converge, release any temporary warm-seed
        // back to "unknown" so the controller remains fully adaptive to RF changes.
        if self.streaming
            && self.stream_started_at.is_some_and(|t| t.elapsed() >= WARM_SEED_RELEASE_AFTER)
            && self.afh.as_ref().is_some_and(|a| a.warm_seed_active())
        {
            tracing::info!(
                "AFH warm-seed: releasing back to autonomous controller assessment after {} s of streaming",
                WARM_SEED_RELEASE_AFTER.as_secs()
            );
            if let Some(a) = self.afh.as_mut() {
                a.release_warm_seed();
            }
            self.afh_policy_version_seen = None;
        }
        let version = self.controls.afh_version.load(Ordering::Acquire);
        let classify =
            self.afh_policy_version_seen != Some(version) || self.afh_ticks.is_multiple_of(AFH_CLASSIFY_EVERY_TICKS);
        self.afh_ticks += 1;

        // 1. The classification, when it changes (one command per tick)
        if classify {
            let policy = self.controls.afh_policy();
            let c: Option<AfhClassification> = self.afh.as_mut().and_then(|a| a.classify(&policy, &self.afh_history));
            self.stats.with_radio(|r| {
                r.afh_usable = c.as_ref().map(|c| c.usable);
                r.afh_avoided = c.as_ref().map(|c| c.avoided.clone()).unwrap_or_default();
            });
            // Nothing to pass and nothing passed before: leave the controller alone
            let changed = match (&c, &self.afh_sent_map) {
                (Some(c), Some(sent)) => &c.map != sent,
                (Some(_), None) => true,
                (None, sent) => sent.is_some(),
            };
            tracing::debug!(
                "AFH classify: policy {policy:?} (version {version}), result {:?}, changed {changed}",
                c.as_ref().map(|c| (&c.avoided, c.usable, c.map))
            );
            if changed && !self.link.supports_set_afh_classification() {
                tracing::debug!(
                    "AFH: controller does not support HCI_Set_AFH_Host_Channel_Classification (0x0C3F), skipping"
                );
                self.afh_policy_version_seen = Some(version);
            } else if changed && !stack.can_send_command_now() {
                tracing::debug!("AFH: HCI busy, classification sent on a later tick");
            } else if changed && stack.can_send_command_now() {
                // All channels "unknown" clears the host classification
                let map =
                    c.as_ref().map(|c| c.map).unwrap_or([0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x7F]);
                stack.cmd_set_afh_classification(&map);
                tracing::info!(
                    "AFH host classification: {}",
                    match &c {
                        Some(c) if c.avoided.is_empty() =>
                            format!("warm-seed from prior controller RF map ({} of 79 channels usable)", c.usable),
                        Some(c) => format!("avoid Wi-Fi {} ({} of 79 channels usable)", c.avoided, c.usable),
                        None => "cleared".into(),
                    }
                );
                self.afh_sent_map = c.map(|c| c.map);
                self.afh_history.host_changed();
                self.afh_policy_version_seen = Some(version);
                return;
            }
            if !changed {
                self.afh_policy_version_seen = Some(version);
            }
        }

        // 2. Readings of the current link: RSSI, AFH map, and link diagnostics
        let handle = self.shared.lock().a2dp_con_handle;
        let Some(handle) = handle else {
            // An LE Audio stream: the RSSI of its LE link (issue #86: Link
            // Quality showed nothing); the AFH map is BR/EDR only
            let le = self.le.as_ref().and_then(|le| le.streaming_acl());
            self.stats.with_radio(|r| {
                if le.is_none() {
                    r.rssi = None;
                }
                r.afh_in_use = None;
                r.afh_map = None;
            });
            if let Some(acl) = le
                && stack.can_send_command_now()
            {
                stack.cmd_read_rssi(acl);
            }
            self.publish_link();
            return;
        };
        if !stack.can_send_command_now() {
            return;
        }
        if self.streaming {
            // While streaming high-bitrate audio, issue at most ONE HCI diagnostic
            // command per 2.5 s tick (never a 3-command burst onto BTstack's shared
            // packet buffer) while still refreshing AFH every 5 s and RSSI/link
            // metrics within every 10 s stream-health window.
            let phase = self.radio_poll_phase;
            self.radio_poll_phase = (self.radio_poll_phase + 1) % 4;
            match phase {
                0 | 2 => {
                    if self.link.supports_read_afh_channel_map() {
                        stack.cmd_read_afh_channel_map(handle);
                    } else {
                        stack.cmd_read_rssi(handle);
                    }
                }
                1 => {
                    stack.cmd_read_rssi(handle);
                }
                _ => {
                    let fcc = self.poll_fcc_next;
                    self.poll_fcc_next = !self.poll_fcc_next;
                    self.link.poll_single(stack, handle, fcc);
                    self.publish_link();
                    self.send_link_reads(stack);
                }
            }
        } else {
            self.read_rssi_next = !self.read_rssi_next;
            if !self.read_rssi_next || !self.link.supports_read_afh_channel_map() {
                stack.cmd_read_rssi(handle);
                // Failed contacts and link quality follow, one command at a time
                self.link.poll(stack, handle);
                self.publish_link();
            } else {
                stack.cmd_read_afh_channel_map(handle);
            }
        }
    }

    fn on_radio_command_complete(&mut self, opcode: u16, p: &[u8]) {
        let rp = p.get(5..).unwrap_or(&[]);
        // A reading of the A2DP sink tool's source: not the stream's link
        if self.sink.on_radio(opcode, rp) {
            return;
        }
        match opcode {
            HCI_OPCODE_SET_AFH_HOST_CHANNEL_CLASSIFICATION => {
                if let Some(&s) = rp.first()
                    && s != ERROR_CODE_SUCCESS
                {
                    tracing::warn!("AFH host classification refused (0x{s:02x})");
                    self.link.note_command_refused(opcode, s);
                }
            }
            HCI_OPCODE_READ_RSSI if rp.len() >= 4 => {
                let ok = rp[0] == ERROR_CODE_SUCCESS;
                tracing::trace!("radio: RSSI {} (status 0x{:02X})", rp[3] as i8, rp[0]);
                self.stats.with_radio(|r| r.rssi = ok.then_some(rp[3] as i8));
            }
            HCI_OPCODE_READ_AFH_CHANNEL_MAP if rp.len() >= 14 => {
                // status, handle, mode, map[10]
                let map = if rp[0] != ERROR_CODE_SUCCESS {
                    self.link.note_command_refused(opcode, rp[0]);
                    None
                } else if rp[3] == 1 {
                    let mut m = [0u8; 10];
                    m.copy_from_slice(&rp[4..14]);
                    m[9] &= 0x7F; // bit 79 is reserved
                    Some(m)
                } else {
                    Some(crate::afh::Classification::all_usable().map)
                };
                let in_use = map.as_ref().map(|m| crate::afh::count(m) as u32);
                // "blend" learns from the maps of the current link; AFH off
                // (mode 0) says nothing about the channels
                let handle = u16::from_le_bytes([rp[1], rp[2]]) & 0x0FFF;
                if self.afh_history_handle != Some(handle) {
                    self.afh_history.clear();
                    self.afh_history_handle = Some(handle);
                }
                if let (Some(m), 1) = (&map, rp[3]) {
                    self.afh_history.record(m, self.afh_sent_map.as_ref());
                    if let (Some(afh), Some(usable)) = (self.afh.as_mut(), in_use) {
                        afh.observe_controller_map(m, usable as usize, self.streaming, self.afh_sent_map.is_some());
                    }
                }
                tracing::debug!(
                    "radio: AFH mode {}, {in_use:?} channels in use, map {:02X?} (status 0x{:02X})",
                    rp[3],
                    &rp[4..14],
                    rp[0]
                );
                self.stats.with_radio(|r| {
                    r.afh_in_use = in_use;
                    r.afh_map = map;
                });
            }
            _ => {}
        }
    }

    /// Windows' lock keys read; every keyboard that shows other lights is
    /// sent them (also one connected since the last tick whose report could
    /// not go out yet)
    fn hid_leds_tick(&mut self, stack: &Stack) {
        let any = {
            let mut engine = self.setup.hid_engine.borrow_mut();
            engine.poll_leds();
            engine.leds().is_some() && !engine.connected().is_empty()
        };
        if !any {
            return;
        }
        self.hid.sync_leds(stack);
        if let Some(le) = self.le.as_mut().filter(|le| le.initialized()) {
            le.run(stack, crate::le::modules::hogp::HogpModule::sync_leds);
        }
    }
}

impl App for HostApp {
    fn on_packet(&mut self, stack: &Stack, source: Source, packet_type: u8, channel: u16, packet: &[u8]) {
        // RFCOMM's data packets as well as its events
        if source == Source::Rfcomm {
            self.rfcomm.on_packet(stack, packet_type, channel, packet);
            return;
        }
        // Classic L2CAP's data packets as well as its events
        if source == Source::L2capClassic {
            self.l2cap.on_packet(stack, packet_type, channel, packet);
            return;
        }
        // SCO data as well as HCI_EVENT_SCO_CAN_SEND_NOW
        if source == Source::Sco {
            if let Some(e) = self.voice.on_sco(stack, packet_type, packet) {
                let _ = self.events.send(e);
            }
            return;
        }
        // The A2DP sink tool's media packets
        if source == Source::SinkMedia {
            self.sink.on_media(channel as u8, packet);
            return;
        }
        // LE Audio's ISO data (a headset microphone) as well as its events
        if source == Source::Iso {
            if let Some(le) = self.le.as_mut() {
                le.on_iso(stack, packet_type, packet);
            }
            return;
        }
        if packet_type != HCI_EVENT_PACKET {
            return;
        }
        // The audio channels of hearing aids (ASHA)
        if source == Source::L2capCbm {
            if let Some(le) = self.le.as_mut() {
                le.on_l2cap_cbm(stack, packet);
            }
            return;
        }
        match source {
            Source::Hci => {
                if let Some(survey) = self.le_survey.as_mut()
                    && let Some(r) = btstack_sys::events::adv_report(packet)
                {
                    survey.on_report(&r);
                }
                self.handle_hci(stack, packet);
                if let Some(le) = self.le.as_mut() {
                    let found = le.scan_found();
                    le.on_hci(stack, packet);
                    // An LE Audio advertiser listed: a classic scan running
                    // beside the LE one shows it at once (BtHost::scan_with)
                    if le.scan_found() != found {
                        self.shared.update(|s| s.found_rev += 1);
                    }
                }
            }
            Source::A2dp => {
                // A further headphone's connection (more headphones,
                // developer mode): its own handling
                let limit = self.controls.media_payload_limit.load(Ordering::Acquire) as u16;
                if self.outputs.on_a2dp(stack, packet, limit) {
                    return;
                }
                // The A2DP sink tool's connections are not the source role's:
                // every A2DP event has its cid at byte 3. While the tool is
                // on, a connection a device opens is the tool's; the source
                // role's is the one BlueCaster opened (establish)
                let cid = le16(packet, 3).unwrap_or(0);
                if self.sink.on()
                    && subevent(packet) == Some(A2DP_SUBEVENT_SIGNALING_CONNECTION_ESTABLISHED)
                    && cid != self.a2dp_cid
                {
                    self.sink.claim(cid);
                }
                if self.sink.owns(cid) {
                    tracing::trace!("A2DP sink: source role event {:02X?} of its connection ignored", packet.get(2));
                } else {
                    self.handle_a2dp(stack, packet)
                }
            }
            Source::AvdtpSink => {
                if !self.outputs.on_avdtp(packet) && !self.sink.on_avdtp(stack, packet) {
                    self.handle_sep(packet);
                }
            }
            Source::Hfp => {
                // A further headphone's HFP (acl handle at byte 3): the
                // stream's headphones keep battery and voice
                if self.outputs.owns_acl(le16(packet, 3).unwrap_or(0)) {
                    tracing::debug!("more headphones: HFP event {:02X?} of a further headphone ignored", packet.get(2));
                } else if event_type(packet) == Some(HCI_EVENT_HFP_META) {
                    self.handle_hfp(stack, packet)
                }
            }
            Source::SdpClient => self.rfcomm.on_sdp(stack, packet),
            Source::SdpServices => self.sdp_services.on_event(packet),
            Source::Hid => {
                if event_type(packet) == Some(HCI_EVENT_HID_META) {
                    self.hid.on_event(stack, packet)
                }
            }
            Source::Rfcomm | Source::Sco | Source::L2capCbm | Source::L2capClassic | Source::SinkMedia => {}
            Source::Avrcp | Source::AvrcpController | Source::AvrcpTarget => {
                if event_type(packet) == Some(HCI_EVENT_AVRCP_META) {
                    if self.outputs.on_avrcp(stack, packet) {
                        // A further headphone's, closed
                    } else if self.sink.takes_avrcp(packet, self.remote_addr) {
                        self.sink.on_avrcp(stack, source, packet)
                    } else {
                        self.handle_avrcp(stack, packet)
                    }
                }
            }
            // LE (only after Stack::le_init)
            Source::Sm => {
                if let Some(le) = self.le.as_mut() {
                    le.on_sm(stack, packet);
                }
            }
            Source::GattClient => {
                if let Some(le) = self.le.as_mut() {
                    le.on_gatt(stack, packet);
                }
            }
            Source::AttServer => {
                if let Some(le) = self.le.as_mut() {
                    le.on_att_event(packet);
                }
            }
            Source::Iso => {}
        }
    }

    fn on_wake(&mut self, stack: &Stack) {
        while let Ok(job) = self.jobs.try_recv() {
            job(self, stack);
        }
        if stack.transport_failed() {
            let first = self.shared.update(|s| !std::mem::replace(&mut s.stalled, true));
            if first {
                tracing::debug!("transport failed: stack marked stalled (hci {:?})", stack.hci_state());
                let _ = self.events.send(HostEvent::TransportFailed);
            }
        }
        self.drop_stale_media(Instant::now());
        self.kick_media(stack);
        self.outputs.drop_stale(Instant::now());
        self.outputs.kick_all(stack);
    }

    fn on_timer(&mut self, stack: &Stack, id: u32) {
        match id {
            TIMER_AFH => {
                self.afh_tick(stack);
                stack.timer_start(TIMER_AFH, AFH_TICK_MS);
            }
            TIMER_PLAYBACK => {
                self.playback_tick(stack);
                stack.timer_start(TIMER_PLAYBACK, PLAYBACK_TICK_MS);
            }
            TIMER_RTK_VERIFY => self.verify_realtek_download(stack),
            TIMER_LINK_COMMAND => self.link_command_timeout(stack),
            TIMER_ESCO_WATCH => self.esco_tick(stack),
            TIMER_STALL_WATCH => self.stall_tick(stack),
            crate::sink::TIMER_SINK_VISIBLE => self.sink.visible_timeout(stack),
            crate::sink::TIMER_SINK_RADIO => {
                let features = self.sink.acl().and_then(|h| self.link.features(h));
                if self.sink.radio_tick(stack, features) {
                    stack.timer_start(crate::sink::TIMER_SINK_RADIO, crate::sink::RADIO_TICK_MS);
                }
            }
            TIMER_HID_LEDS => {
                self.hid_leds_tick(stack);
                stack.timer_start(TIMER_HID_LEDS, crate::hid::LEDS_TICK_MS);
            }
            TIMER_LOADER => {
                if let Some(loader) = self.loader.as_mut() {
                    let actions = loader.on_timeout();
                    self.run_loader(stack, actions);
                }
            }
            TIMER_RFCOMM => self.rfcomm.on_timer(stack),
            TIMER_LE => {
                if let Some(le) = self.le.as_mut() {
                    le.on_timer(stack);
                }
            }
            TIMER_ISO => {
                if let Some(le) = self.le.as_mut() {
                    le.on_iso_timer(stack);
                }
            }
            _ => {}
        }
    }

    fn on_raw_packet(&mut self, stack: &Stack, packet_type: u8, packet: &[u8]) {
        if packet_type != HCI_EVENT_PACKET {
            return;
        }
        if let Some(loader) = self.loader.as_mut() {
            let actions = loader.on_event(packet);
            self.run_loader(stack, actions);
        }
    }

    fn on_exit(&mut self, stack: &Stack) {
        tracing::debug!("run loop exit (a2dp cid 0x{:04X}, avrcp cid 0x{:04X})", self.a2dp_cid, self.avrcp_cid);
        self.set_streaming(stack, false);
        self.outputs.stop();
        self.rfcomm.stop();
        self.l2cap.stop();
        // Nothing may stay pressed in Windows
        self.hid.stop();
        if let Some(le) = self.le.as_mut() {
            le.stack_deinit(stack);
        }
    }

    fn on_att_read(&mut self, stack: &Stack, con: u16, handle: u16, offset: u16) -> Result<Vec<u8>, u8> {
        match self.le.as_mut() {
            Some(le) => le.att_read(stack, con, handle, offset),
            None => Err(ATT_ERROR_READ_NOT_PERMITTED),
        }
    }

    fn on_att_write(&mut self, stack: &Stack, write: &btstack_sys::AttWriteRequest) -> u8 {
        match self.le.as_mut() {
            Some(le) => le.att_write(stack, write),
            None => ATT_ERROR_WRITE_NOT_PERMITTED,
        }
    }
}

/// Earlier versions copied (hard linked) "${stem}.bin" to "${stem}" for
/// BTstack's Realtek driver, which now opens the .bin itself: delete such a
/// copy. One that differs from the .bin, or has no .bin beside it, is the
/// user's own and stays. The sizes go to the log, for telling why the
/// firmware was not loaded.
fn remove_alias(dir: &Path, stem: &str) {
    if stem.is_empty() {
        return;
    }
    let alias = dir.join(stem);
    let source = dir.join(format!("{stem}.bin"));
    let alias_data = std::fs::read(&alias).ok();
    let Ok(source_data) = std::fs::read(&source) else {
        match alias_data {
            Some(a) => tracing::info!("{stem}.bin missing, using {stem} ({} bytes)", a.len()),
            None => tracing::warn!("firmware file missing in the firmware folder: {stem}.bin"),
        }
        return;
    };
    tracing::info!("{stem}.bin: {} bytes", source_data.len());
    if alias_data.is_some_and(|a| a == source_data) {
        match std::fs::remove_file(&alias) {
            Ok(()) => tracing::info!("deleted {stem}, a copy of {stem}.bin"),
            Err(e) => tracing::warn!("could not delete {stem}: {}", e.kind()),
        }
    }
}

/// A Broadcom .hcd from the firmware folder: linux-firmware brcm/ names them
/// <chip>-<vid>-<pid>.hcd; prefer the one for a present adapter, take a lone
/// .hcd as meant for it
fn find_bcm_hcd(dir: &Path, adapters: &[(u16, u16)]) -> Option<PathBuf> {
    let files: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file() && p.extension().is_some_and(|x| x.eq_ignore_ascii_case("hcd")))
        .collect();
    tracing::debug!(
        "broadcom: .hcd files {:?}",
        files.iter().map(|f| crate::driver_files::file_name(f)).collect::<Vec<_>>()
    );
    for (vid, pid) in adapters {
        let tag = format!("-{vid:04x}-{pid:04x}.");
        if let Some(f) =
            files.iter().find(|f| f.file_name().is_some_and(|n| n.to_string_lossy().to_lowercase().contains(&tag)))
        {
            return Some(f.clone());
        }
    }
    if files.len() == 1 {
        return Some(files[0].clone());
    }
    if !files.is_empty() {
        tracing::info!("{} .hcd files but none named for the adapter's VID:PID - skipping PatchRAM", files.len());
    }
    None
}

/// (handle, count) pairs of a Number Of Completed Packets event
fn completed_counts(p: &[u8]) -> Vec<(u16, u16)> {
    let n = p.get(2).copied().unwrap_or(0) as usize;
    (0..n)
        .filter_map(|i| {
            let at = 3 + 4 * i;
            Some((le16(p, at)? & 0x0FFF, le16(p, at + 2)?))
        })
        .collect()
}

/// The button of an AVRCP pass-through operation; None for one that has
/// no name in the IPC (numbers, channels, menus)
fn avrcp_button(op: u8) -> Option<Button> {
    Some(match op {
        AVRCP_OPERATION_ID_PLAY => Button::Play,
        AVRCP_OPERATION_ID_PAUSE => Button::Pause,
        AVRCP_OPERATION_ID_STOP => Button::Stop,
        AVRCP_OPERATION_ID_FORWARD => Button::Next,
        AVRCP_OPERATION_ID_BACKWARD => Button::Previous,
        AVRCP_OPERATION_ID_FAST_FORWARD => Button::FastForward,
        AVRCP_OPERATION_ID_REWIND => Button::Rewind,
        AVRCP_OPERATION_ID_VOLUME_UP => Button::VolumeUp,
        AVRCP_OPERATION_ID_VOLUME_DOWN => Button::VolumeDown,
        AVRCP_OPERATION_ID_MUTE => Button::Mute,
        _ => return None,
    })
}

/// A debug command's return parameters as hex bytes for the log, the
/// controller's own address (little-endian, as HCI carries it) replaced:
/// the diagnostics mask only addresses written as addresses
fn return_bytes(bytes: &[u8], local_address: Option<&str>) -> String {
    let le: Option<Vec<u8>> = local_address.and_then(crate::parse_addr).map(|a| a.iter().rev().copied().collect());
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if le.as_deref().is_some_and(|le| bytes[i..].starts_with(le)) {
            out.push("<adapter>".to_string());
            i += 6;
        } else {
            out.push(format!("{:02X}", bytes[i]));
            i += 1;
        }
    }
    format!("[{}]", out.join(" "))
}

#[cfg(test)]
mod tests {
    use super::{
        ConnectFailure, avrcp_button, completed_counts, missing_loader_warning, remove_alias, return_bytes,
        signaling_failure,
    };
    use crate::Button;
    use btstack_sys::consts::*;

    #[test]
    fn loader_errors_become_firmware_errors() {
        use super::{loader_failure, rom_without_setup};
        use crate::bringup::LoadError;
        use crate::driver_files::{LoadedFirmware, Rejected};
        use crate::{FirmwareFailure, InitFailure};
        let none = LoadedFirmware::default();
        let missing = LoadError::MissingFile("BT_RAM_CODE_MT7925_1_1_hdr.bin".into());
        // Every vendor's missing file is a firmware error; Intel's go in
        // the folder, the others' come from the driver
        assert_eq!(
            loader_failure("MediaTek", &missing, vec![], &none, "chip ID"),
            (
                InitFailure::FirmwareMissing,
                Some(FirmwareFailure::Missing {
                    vendor: "MediaTek".into(),
                    files: vec!["BT_RAM_CODE_MT7925_1_1_hdr.bin".into()],
                    folder: false,
                    driver_installed: None,
                })
            )
        );
        let sfi = LoadError::MissingFile("ibt-0040-0041.sfi".into());
        let files = vec!["ibt-0040-0041.sfi".to_string(), "ibt-0040-0041.ddc".to_string()];
        assert!(matches!(
            loader_failure("Intel", &sfi, files, &none, "version").1,
            Some(FirmwareFailure::Missing { folder: true, ref files, .. }) if files.len() == 2
        ));
        // Only a broken copy in the firmware folder: delete or replace it
        let broken = LoadedFirmware {
            rejected: vec![Rejected {
                file: "BT_RAM_CODE_MT7925_1_1_hdr.bin".into(),
                folder: true,
                why: "a web page, not firmware".into(),
            }],
            ..LoadedFirmware::default()
        };
        assert_eq!(
            loader_failure("MediaTek", &missing, vec![], &broken, "chip ID").1,
            Some(FirmwareFailure::Invalid { vendor: "MediaTek".into(), file: "BT_RAM_CODE_MT7925_1_1_hdr.bin".into() })
        );
        // A file refused after reading: the folder's is invalid, the
        // driver's means the driver is the wrong one
        let bad = LoadError::BadFile { file: "AthrBT_0x00000302.dfu".into(), why: "made for another ROM version" };
        let from_folder =
            LoadedFirmware { folder_files: vec!["AthrBT_0x00000302.dfu".into()], ..LoadedFirmware::default() };
        assert!(matches!(
            loader_failure("Qualcomm", &bad, vec![], &from_folder, "version").1,
            Some(FirmwareFailure::Invalid { .. })
        ));
        assert!(matches!(
            loader_failure("Qualcomm", &bad, vec![], &none, "version").1,
            Some(FirmwareFailure::Missing { folder: false, .. })
        ));
        // Stopped part way: the step (issue #692)
        assert_eq!(
            loader_failure("MediaTek", &LoadError::Timeout("download"), vec![], &none, "download"),
            (
                InitFailure::FirmwareFailed,
                Some(FirmwareFailure::Download { vendor: "MediaTek".into(), step: "download".into() })
            )
        );
        // Before any step, a chip it does not know, a replug: as before
        assert_eq!(loader_failure("MediaTek", &LoadError::Host("x"), vec![], &none, ""), (InitFailure::Failed, None));
        assert_eq!(
            loader_failure("MediaTek", &LoadError::Unsupported("x"), vec![], &none, "chip ID"),
            (InitFailure::Failed, None)
        );
        let replug = LoadError::Replug(Box::new(LoadError::Timeout("patch download")));
        assert_eq!(loader_failure("Broadcom", &replug, vec![], &none, "download"), (InitFailure::NeedsReplug, None));

        // A Realtek ROM with no setup (issue #808), and the cases that are not
        assert!(rom_without_setup(0x005D, 0x8761, 0, false, false));
        assert!(!rom_without_setup(0x005D, 0x8761, 0x8771, false, false), "the Realtek setup checks its own");
        assert!(!rom_without_setup(0x005D, 0x8852, 0, true, false), "a loader of ours loaded it");
        assert!(!rom_without_setup(0x005D, 0x1234, 0, false, false), "firmware runs");
        assert!(!rom_without_setup(0x000F, 0x8761, 0, false, false), "not Realtek");
        assert!(!rom_without_setup(0x005D, 0x8761, 0, false, true), "the emulator");
    }

    #[test]
    fn avrcp_operations_name_their_buttons() {
        assert_eq!(avrcp_button(AVRCP_OPERATION_ID_PLAY), Some(Button::Play));
        assert_eq!(avrcp_button(AVRCP_OPERATION_ID_PAUSE), Some(Button::Pause));
        assert_eq!(avrcp_button(AVRCP_OPERATION_ID_FORWARD), Some(Button::Next));
        assert_eq!(avrcp_button(AVRCP_OPERATION_ID_BACKWARD), Some(Button::Previous));
        assert_eq!(avrcp_button(AVRCP_OPERATION_ID_FAST_FORWARD), Some(Button::FastForward));
        assert_eq!(avrcp_button(AVRCP_OPERATION_ID_VOLUME_DOWN), Some(Button::VolumeDown));
        // A number key
        assert_eq!(avrcp_button(0x20), None);
    }

    #[test]
    fn counts_completed_packets_by_handle() {
        let p = [0x13, 9, 2, 0x00, 0x04, 1, 0, 0x00, 0x22, 3, 0];
        assert_eq!(completed_counts(&p), vec![(0x0400, 1), (0x0200, 3)]);
    }

    #[test]
    fn hides_the_adapter_address_in_debug_command_returns() {
        let addr = "00:11:22:33:44:55";
        let bytes = [0x01, 0x55, 0x44, 0x33, 0x22, 0x11, 0x00, 0x7F];
        assert_eq!(return_bytes(&bytes, Some(addr)), "[01 <adapter> 7F]");
        assert_eq!(return_bytes(&[0x08, 0x01], Some(addr)), "[08 01]");
        assert_eq!(return_bytes(&[], None), "[]");
    }

    #[test]
    fn no_loader_warning_after_a_loader_ran() {
        // MediaTek with our loader done (#86): no warning
        assert_eq!(missing_loader_warning(0x0046, true, false), None);
        // No loader for the chip, or it failed: the warning stays
        let w = missing_loader_warning(0x0046, false, false).unwrap();
        assert!(w.starts_with("no firmware loader ran for this MediaTek controller"), "{w}");
        assert!(missing_loader_warning(0x001D, false, false).is_some());
        assert!(missing_loader_warning(0x0045, false, false).is_some());
        // Vendors without a download, and the emulator
        assert_eq!(missing_loader_warning(0x005D, false, false), None);
        assert_eq!(missing_loader_warning(0x0046, false, true), None);
    }

    #[test]
    fn a_device_that_never_answered_is_not_told_to_pair() {
        // The ACL page ran out, and an SDP query cut off by a lost link
        assert_eq!(signaling_failure(0x04), ConnectFailure::NoAnswer);
        assert_eq!(signaling_failure(0x10), ConnectFailure::NoAnswer);
        assert_eq!(signaling_failure(0x81), ConnectFailure::LinkLost);
        assert_eq!(signaling_failure(0x05), ConnectFailure::AuthFailed);
        assert_eq!(signaling_failure(0x66), ConnectFailure::AuthFailed);
    }

    #[test]
    fn a_page_refused_for_the_devices_own_is_tried_again() {
        // Headphones that were just turned on page the PC while it pages them
        assert_eq!(signaling_failure(0x0B), ConnectFailure::Crossed);
    }

    #[test]
    fn prefer_2dh5_modulation_matches_codec_acl_packet_sizes() {
        use super::prefer_2dh5_modulation;
        use codec::CodecKind;
        // LDAC 990 on 883-byte sinks (WH-1000XM4, EAH-AZ80): max 2 frames = 677 B ACL <= 679 B -> 2-DH5
        assert!(prefer_2dh5_modulation(Some(CodecKind::Ldac), 883));
        // LDAC on >= 991-byte media MTU can pack 3 frames (1007 B ACL) -> needs 3-DH5
        assert!(!prefer_2dh5_modulation(Some(CodecKind::Ldac), 991));
        assert!(!prefer_2dh5_modulation(Some(CodecKind::Ldac), 1005));
        // Marshall Emberton II SBC-XQ (mtu 660 -> 673 B ACL <= 679 B) -> 2-DH5
        assert!(prefer_2dh5_modulation(Some(CodecKind::SbcXq), 660));
        // WH-1000XM4 SBC-XQ bp43 (mtu 883 -> 753 B ACL > 679 B) -> keep 3-DH5
        assert!(!prefer_2dh5_modulation(Some(CodecKind::SbcXq), 883));
        // WH-1000XM4 AAC VBR 5 (mtu 883 -> peak 853 B > 679 B) -> keep 3-DH5
        assert!(!prefer_2dh5_modulation(Some(CodecKind::Aac), 883));
        // Small-MTU AAC (<= 663 B) -> fits 2-DH5
        assert!(prefer_2dh5_modulation(Some(CodecKind::Aac), 663));
        assert!(!prefer_2dh5_modulation(None, 883));
    }

    #[test]
    fn firmware_alias_is_removed() {
        let dir = std::env::temp_dir().join(format!("bluecaster_alias_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (alias, bin) = (dir.join("rtl8761bu_fw"), dir.join("rtl8761bu_fw.bin"));

        remove_alias(&dir, "rtl8761bu_fw"); // neither there: nothing to do
        std::fs::write(&bin, b"firmware").unwrap();
        remove_alias(&dir, "rtl8761bu_fw");
        assert!(!alias.exists(), "no alias is made");

        // A copy the earlier versions made goes
        std::fs::hard_link(&bin, &alias).unwrap();
        remove_alias(&dir, "rtl8761bu_fw");
        assert!(!alias.exists());
        assert_eq!(std::fs::read(&bin).unwrap(), b"firmware");

        // A different file, or one without a .bin, stays
        std::fs::write(&alias, b"other").unwrap();
        remove_alias(&dir, "rtl8761bu_fw");
        assert!(alias.exists());
        std::fs::remove_file(&bin).unwrap();
        remove_alias(&dir, "rtl8761bu_fw");
        assert!(alias.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
