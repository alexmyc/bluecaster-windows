//! [`Stack`]: the safe BTstack API, usable on the run loop thread only

use std::cell::{Cell, RefCell};
use std::ffi::{CString, c_int};
use std::marker::PhantomData;

use crate::{LINK_KEYS, LOGGER, LinkKeyStore, PacketLogger, ffi, transport};

/// HCI power state (BTstack's HCI_STATE)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HciState {
    Off,
    Initializing,
    Working,
    Halting,
    Sleeping,
    FallingAsleep,
}

/// State of the ACL link to a device
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AclState {
    None,
    /// Create Connection not finished (no connection handle yet)
    Paging,
    Open(u16),
    /// HCI Disconnect asked for, Disconnection Complete not in yet
    Closing,
    Other,
}

/// State of the AVDTP connection to a device
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AvdtpState {
    None,
    /// Signaling channel open: a disconnect is answered by
    /// A2DP_SUBEVENT_SIGNALING_CONNECTION_RELEASED
    Open,
    /// Not open yet: a disconnect frees it at once
    Pending,
}

pub(crate) const INIT_HCI: u32 = 1;
const INIT_L2CAP: u32 = 2;
const INIT_SDP: u32 = 4;
const INIT_A2DP: u32 = 8;
const INIT_AVRCP: u32 = 16;
/// LE: SM, GATT client, TLV store (Stack::le_init)
pub(crate) const INIT_LE: u32 = 32;
/// LE: the ATT server (Stack::att_server_init)
pub(crate) const INIT_ATT: u32 = 64;
/// HFP audio gateway (Stack::hfp_ag_init)
const INIT_HFP: u32 = 128;
/// RFCOMM (Stack::rfcomm_init: for HFP, or the first client channel)
const INIT_RFCOMM: u32 = 256;
/// HID host (Stack::hid_host_init)
const INIT_HID: u32 = 512;

/// Largest codec information of a stream endpoint or a SET_CONFIGURATION
/// (shim.c BLUECASTER_CODEC_INFO_MAX): aptX Adaptive's 40 bytes
pub const CODEC_INFO_MAX: usize = 40;

thread_local! {
    static INITIALIZED: Cell<u32> = const { Cell::new(0) };
    /// Paths handed to BTstack, which keeps the pointers
    static PATHS: RefCell<Vec<CString>> = const { RefCell::new(Vec::new()) };
}

/// Proof of being on the BTstack thread inside [`crate::run`]. Not `Send`:
/// it cannot reach another thread.
pub struct Stack {
    _not_send: PhantomData<*mut ()>,
}

fn keep_path(path: &str) -> *const std::ffi::c_char {
    let c = CString::new(path.replace('\0', "")).unwrap_or_default();
    let p = c.as_ptr();
    PATHS.with(|v| v.borrow_mut().push(c));
    p
}

pub(crate) fn mark(flag: u32) {
    INITIALIZED.with(|i| i.set(i.get() | flag));
}

pub(crate) fn initialized(flag: u32) -> bool {
    INITIALIZED.with(|i| i.get() & flag != 0)
}

impl Stack {
    pub(crate) fn new() -> Stack {
        Stack { _not_send: PhantomData }
    }

    // ---- Setup (in the init closure of `run`) ----

    /// Installs the HCI transport and initializes HCI on it
    pub fn hci_init(&self, backend: Box<dyn crate::HciBackend>) {
        let kind = transport::install(backend);
        log_le_hidden();
        tracing::debug!(target: "btstack", "hci_init (transport {kind:?})");
        // SAFETY: on the BTstack thread; the backend is installed, so the
        // transport table's callbacks have something to call.
        unsafe { ffi::bluecaster_hci_init(kind as c_int) };
        mark(INIT_HCI);
    }

    /// Installs the transport without initializing HCI (for a firmware
    /// loader that runs first, see [`Stack::raw_begin`])
    pub fn install_transport(&self, backend: Box<dyn crate::HciBackend>) {
        transport::install(backend);
        log_le_hidden();
    }

    /// Initializes HCI on the transport installed with
    /// [`Stack::install_transport`]
    pub fn hci_init_installed(&self) {
        let kind = transport::kind();
        tracing::debug!(target: "btstack", "hci_init on the installed transport ({kind:?})");
        // SAFETY: on the BTstack thread.
        unsafe { ffi::bluecaster_hci_init(kind as c_int) };
        mark(INIT_HCI);
    }

    /// Link keys in `store` (None: in memory only)
    pub fn set_link_key_store(&self, store: Option<Box<dyn LinkKeyStore>>) {
        let rust = store.is_some();
        tracing::debug!(target: "btstack", "link key store: {}", if rust { "file" } else { "memory" });
        LINK_KEYS.with(|s| *s.borrow_mut() = store);
        // SAFETY: on the BTstack thread, after hci_init.
        unsafe { ffi::bluecaster_set_link_key_db(rust as c_int) };
    }

    pub fn set_packet_logger(&self, logger: Option<PacketLogger>) {
        LOGGER.with(|l| *l.borrow_mut() = logger);
    }

    /// SSP Just Works, General Bonding, the local name (UTF-8, at most 248
    /// bytes; empty: "BlueCaster"), role switch and sniff allowed
    pub fn gap_setup(&self, class_of_device: u32, page_timeout: u16, name: &str) {
        tracing::debug!(target: "btstack", "gap setup: CoD 0x{class_of_device:06X}, page timeout 0x{page_timeout:04X}");
        let name = CString::new(name.replace('\0', "")).unwrap_or_default();
        // SAFETY: on the BTstack thread, after hci_init; the shim copies the
        // name.
        unsafe { ffi::bluecaster_gap_setup(class_of_device, page_timeout, name.as_ptr()) };
    }

    pub fn l2cap_init(&self) {
        // SAFETY: on the BTstack thread, after hci_init.
        unsafe { ffi::l2cap_init() };
        mark(INIT_L2CAP);
    }

    /// The controller drops an A2DP media packet it could not deliver
    /// within `timeout_ms` (0: never, BTstack's default) instead of sending
    /// it late; only the media channel's packets (build.rs
    /// patch_hci_media_flush). Applies to the links opened afterwards.
    pub fn enable_media_flush(&self, timeout_ms: u16) {
        // SAFETY: on the BTstack thread, after hci_init; sets two statics
        // of hci.c read when a link opens and when a packet is sent.
        unsafe { ffi::bluecaster_enable_media_flush(timeout_ms) };
    }

    /// Media packets the controller dropped since [`Stack::enable_media_flush`]
    /// (its Flush Occurred events; starts again at 0 there)
    pub fn flush_occurred_count(&self) -> u32 {
        // SAFETY: on the BTstack thread, which alone writes the counter.
        unsafe { ffi::bluecaster_flush_occurred_count() }
    }

    pub fn sdp_init(&self) {
        // SAFETY: on the BTstack thread, after l2cap_init.
        unsafe { ffi::sdp_init() };
        mark(INIT_SDP);
    }

    /// HCI events go to the app ([`crate::Source::Hci`])
    pub fn add_hci_event_handler(&self) {
        // SAFETY: on the BTstack thread; the registration is static in C.
        unsafe { ffi::bluecaster_add_hci_event_handler() };
    }

    pub fn a2dp_source_init(&self) {
        // SAFETY: on the BTstack thread, after l2cap / sdp init.
        unsafe { ffi::bluecaster_a2dp_source_init() };
        mark(INIT_A2DP);
    }

    pub fn avrcp_init(&self) {
        // SAFETY: on the BTstack thread, after l2cap / sdp init.
        unsafe { ffi::bluecaster_avrcp_init() };
        mark(INIT_AVRCP);
    }

    /// HFP audio gateway (after sdp_init); events come as
    /// [`crate::Source::Hfp`]. Without `voice` only the service level
    /// connection is made, for the headphones' battery level (CVSD only, no
    /// codec negotiation). With `voice` the AG also offers codec negotiation
    /// with LC3-SWB, mSBC and CVSD and eSCO S4, for
    /// [`Stack::hfp_ag_audio_connect`].
    pub fn hfp_ag_init(&self, voice: bool) {
        self.rfcomm_init();
        tracing::debug!(target: "btstack", "hfp_ag_init (voice {voice})");
        // SAFETY: on the BTstack thread, after l2cap / sdp / rfcomm init.
        unsafe { ffi::bluecaster_hfp_ag_init(voice as c_int) };
        mark(INIT_HFP);
    }

    /// HID host (after l2cap_init and sdp_init): keyboards and mice can
    /// then open their two channels; events come as [`crate::Source::Hid`]
    pub fn hid_host_init(&self) {
        tracing::debug!(target: "btstack", "hid host init");
        // SAFETY: on the BTstack thread, after l2cap / sdp init; the
        // descriptor storage is static in C.
        unsafe { ffi::bluecaster_hid_host_init() };
        mark(INIT_HID);
    }

    /// Opens the HID channels to `addr` in report mode. The result comes as
    /// HID_SUBEVENT_CONNECTION_OPENED for the returned hid_cid.
    pub fn hid_host_connect(&self, addr: &[u8; 6]) -> Result<u16, u8> {
        let mut cid = 0u16;
        // SAFETY: on the BTstack thread after hid_host_init; addr is 6
        // bytes, cid writable.
        let status = unsafe { ffi::bluecaster_hid_host_connect(addr.as_ptr(), &mut cid) };
        tracing::debug!(target: "btstack", "hid host connect: 0x{status:02X}, cid 0x{cid:04X}");
        if status == 0 { Ok(cid) } else { Err(status) }
    }

    /// Classic pairing of a keyboard that shows a passkey: `addr` is
    /// answered as a display (HCI_EVENT_USER_PASSKEY_NOTIFICATION follows
    /// when the device can type), every other device as before (no input,
    /// no output). None: no such device any more.
    pub fn hid_pairing_target(&self, addr: Option<&[u8; 6]>) {
        // SAFETY: on the BTstack thread; addr is 6 bytes (C copies it) or null.
        unsafe { ffi::bluecaster_hid_pairing_target(addr.map_or(std::ptr::null(), |a| a.as_ptr())) };
    }

    /// LE: the pairings SM starts from now on offer a display (true) or no
    /// input, no output (false, the usual one)
    pub fn sm_passkey_display(&self, display: bool) {
        // SAFETY: on the BTstack thread; sets SM's IO capability only.
        unsafe { ffi::bluecaster_sm_passkey_display(std::ffi::c_int::from(display)) };
    }

    /// Answers HID_SUBEVENT_INCOMING_CONNECTION
    pub fn hid_host_accept(&self, hid_cid: u16, accept: bool) -> u8 {
        // SAFETY: on the BTstack thread after hid_host_init.
        unsafe {
            if accept { ffi::bluecaster_hid_host_accept(hid_cid) } else { ffi::bluecaster_hid_host_decline(hid_cid) }
        }
    }

    pub fn hid_host_disconnect(&self, hid_cid: u16) {
        // SAFETY: on the BTstack thread after hid_host_init.
        unsafe { ffi::bluecaster_hid_host_disconnect(hid_cid) };
    }

    /// The report descriptor of a connected device (after
    /// HID_SUBEVENT_DESCRIPTOR_AVAILABLE)
    pub fn hid_host_descriptor(&self, hid_cid: u16) -> Option<Vec<u8>> {
        let mut buf = vec![0u8; 4096];
        // SAFETY: on the BTstack thread after hid_host_init; buf is
        // writable for the length passed.
        let len = unsafe { ffi::bluecaster_hid_host_descriptor(hid_cid, buf.as_mut_ptr(), buf.len() as u16) };
        buf.truncate(len as usize);
        (len > 0).then_some(buf)
    }

    /// Sends an output report (DATA | Output) on the interrupt channel, the
    /// report ID byte first when `report_id` is Some. At most 64 bytes; the
    /// shim keeps its own copy until BTstack sends it.
    pub fn hid_host_send_output(&self, hid_cid: u16, report_id: Option<u8>, data: &[u8]) -> u8 {
        let Ok(len) = u16::try_from(data.len()) else {
            return crate::consts::ERROR_CODE_INVALID_HCI_COMMAND_PARAMETERS;
        };
        let id = report_id.map_or(0xFFFF, u16::from);
        // SAFETY: on the BTstack thread after hid_host_init; data is valid
        // for len bytes and copied by the shim before this returns.
        unsafe { ffi::bluecaster_hid_host_send_output(hid_cid, id, data.as_ptr(), len) }
    }

    /// The HID link `hid_cid` closed: the shim's output copy of it is free
    pub fn hid_host_output_closed(&self, hid_cid: u16) {
        // SAFETY: on the BTstack thread; only clears the shim's table.
        unsafe { ffi::bluecaster_hid_host_output_closed(hid_cid) };
    }

    /// RFCOMM, once (after l2cap_init): by [`Stack::hfp_ag_init`], or
    /// before the first client channel, so that without either nothing
    /// answers on RFCOMM's PSM
    pub fn rfcomm_init(&self) {
        if initialized(INIT_RFCOMM) {
            return;
        }
        tracing::debug!(target: "btstack", "rfcomm init");
        // SAFETY: on the BTstack thread, after l2cap_init.
        unsafe { ffi::bluecaster_rfcomm_init() };
        mark(INIT_RFCOMM);
    }

    /// Asks the device's SDP server for the RFCOMM server channel of the
    /// service `uuid128` (big endian, as printed). Queued behind other SDP
    /// queries; one at a time (else ERROR_CODE_COMMAND_DISALLOWED). The
    /// result comes as [`crate::Source::SdpClient`] events:
    /// SDP_EVENT_QUERY_RFCOMM_SERVICE per channel found, then
    /// SDP_EVENT_QUERY_COMPLETE.
    pub fn sdp_query_rfcomm(&self, addr: &[u8; 6], uuid128: &[u8; 16]) -> u8 {
        // SAFETY: on the BTstack thread after sdp_init; the shim copies
        // both (6 and 16 bytes).
        let status = unsafe { ffi::bluecaster_sdp_query_rfcomm(addr.as_ptr(), uuid128.as_ptr()) };
        tracing::debug!(target: "btstack", "sdp query rfcomm {} {uuid128:02X?}: 0x{status:02X}", addr_str(addr));
        status
    }

    /// Asks the device's SDP server for the service class UUIDs and names
    /// of all its records. Queued like [`Stack::sdp_query_rfcomm`], one at a
    /// time. The result comes as [`crate::Source::SdpServices`] events:
    /// SDP_EVENT_QUERY_ATTRIBUTE_VALUE per attribute byte, then
    /// SDP_EVENT_QUERY_COMPLETE.
    pub fn sdp_query_services(&self, addr: &[u8; 6]) -> u8 {
        // SAFETY: on the BTstack thread after sdp_init; the shim copies the
        // 6 bytes.
        let status = unsafe { ffi::bluecaster_sdp_query_services(addr.as_ptr()) };
        tracing::debug!(target: "btstack", "sdp query services {}: 0x{status:02X}", addr_str(addr));
        status
    }

    /// Opens an RFCOMM channel to the device's `server_channel` (after
    /// [`Stack::rfcomm_init`]); its events and data come as
    /// [`crate::Source::Rfcomm`]. Returns the RFCOMM cid, or BTstack's status.
    pub fn rfcomm_create_channel(&self, addr: &[u8; 6], server_channel: u8) -> Result<u16, u8> {
        let mut cid = 0u16;
        // SAFETY: on the BTstack thread after rfcomm_init; addr is 6 bytes,
        // cid writable.
        let status = unsafe { ffi::bluecaster_rfcomm_create_channel(addr.as_ptr(), server_channel, &mut cid) };
        tracing::debug!(target: "btstack", "rfcomm create channel {} #{server_channel}: 0x{status:02X}, cid 0x{cid:04X}", addr_str(addr));
        if status == 0 { Ok(cid) } else { Err(status) }
    }

    pub fn rfcomm_disconnect(&self, rfcomm_cid: u16) -> u8 {
        // SAFETY: on the BTstack thread.
        let status = unsafe { ffi::rfcomm_disconnect(rfcomm_cid) };
        tracing::debug!(target: "btstack", "rfcomm disconnect cid 0x{rfcomm_cid:04X}: 0x{status:02X}");
        status
    }

    /// RFCOMM_EVENT_CAN_SEND_NOW follows once the channel can take a frame
    pub fn rfcomm_request_can_send_now(&self, rfcomm_cid: u16) -> u8 {
        // SAFETY: on the BTstack thread.
        unsafe { ffi::rfcomm_request_can_send_now_event(rfcomm_cid) }
    }

    /// One frame of at most the channel's max frame size (after
    /// RFCOMM_EVENT_CAN_SEND_NOW)
    pub fn rfcomm_send(&self, rfcomm_cid: u16, data: &[u8]) -> u8 {
        if data.len() > u16::MAX as usize {
            return crate::consts::ERROR_CODE_INVALID_HCI_COMMAND_PARAMETERS;
        }
        // SAFETY: on the BTstack thread; BTstack only reads `data` (copied
        // into its outgoing buffer) during the call.
        unsafe { ffi::rfcomm_send(rfcomm_cid, data.as_ptr() as *mut u8, data.len() as u16) }
    }

    // ---- classic L2CAP channels (after l2cap_init) ----

    /// Opens a basic-mode channel to `psm` of the device, over its ACL link;
    /// its events and data come as [`crate::Source::L2capClassic`]
    /// (L2CAP_EVENT_CHANNEL_OPENED first). Returns the local cid, or
    /// BTstack's status.
    pub fn l2cap_create_channel(&self, addr: &[u8; 6], psm: u16, mtu: u16) -> Result<u16, u8> {
        let mut cid = 0u16;
        // SAFETY: on the BTstack thread after l2cap_init; the shim copies the
        // 6 bytes; cid writable.
        let status = unsafe { ffi::bluecaster_l2cap_create_channel(addr.as_ptr(), psm, mtu, &mut cid) };
        tracing::debug!(target: "btstack", "l2cap create channel psm 0x{psm:04X}: 0x{status:02X}, cid 0x{cid:04X}");
        if status == 0 { Ok(cid) } else { Err(status) }
    }

    /// Channels a device opens to `psm` come as
    /// L2CAP_EVENT_INCOMING_CONNECTION ([`crate::Source::L2capClassic`]),
    /// to [`Stack::l2cap_accept`] or [`Stack::l2cap_decline`]
    pub fn l2cap_register_service(&self, psm: u16, mtu: u16) -> u8 {
        // SAFETY: on the BTstack thread after l2cap_init.
        let status = unsafe { ffi::bluecaster_l2cap_register_service(psm, mtu) };
        tracing::debug!(target: "btstack", "l2cap register service psm 0x{psm:04X}: 0x{status:02X}");
        status
    }

    pub fn l2cap_unregister_service(&self, psm: u16) -> u8 {
        // SAFETY: on the BTstack thread after l2cap_init.
        unsafe { ffi::l2cap_unregister_service(psm) }
    }

    pub fn l2cap_accept(&self, local_cid: u16) {
        // SAFETY: on the BTstack thread, for a cid of an incoming connection.
        unsafe { ffi::l2cap_accept_connection(local_cid) }
    }

    pub fn l2cap_decline(&self, local_cid: u16) {
        // SAFETY: on the BTstack thread, for a cid of an incoming connection.
        unsafe { ffi::l2cap_decline_connection(local_cid) }
    }

    /// L2CAP_EVENT_CAN_SEND_NOW follows once the channel can take a packet
    pub fn l2cap_request_can_send_now(&self, local_cid: u16) -> u8 {
        // SAFETY: on the BTstack thread.
        unsafe { ffi::l2cap_request_can_send_now_event(local_cid) }
    }

    /// One packet of at most the peer's MTU; BTSTACK_ACL_BUFFERS_FULL: not
    /// taken, ask for [`Stack::l2cap_request_can_send_now`]
    pub fn l2cap_send(&self, local_cid: u16, data: &[u8]) -> u8 {
        if data.len() > u16::MAX as usize {
            return crate::consts::ERROR_CODE_INVALID_HCI_COMMAND_PARAMETERS;
        }
        // SAFETY: on the BTstack thread; a basic-mode channel copies the
        // packet into its outgoing buffer during the call.
        unsafe { ffi::l2cap_send(local_cid, data.as_ptr(), data.len() as u16) }
    }

    pub fn l2cap_disconnect(&self, local_cid: u16) -> u8 {
        // SAFETY: on the BTstack thread.
        let status = unsafe { ffi::l2cap_disconnect(local_cid) };
        tracing::debug!(target: "btstack", "l2cap disconnect cid 0x{local_cid:04X}: 0x{status:02X}");
        status
    }

    /// Opens the service level connection to the headphones' HFP
    pub fn hfp_ag_connect(&self, addr: &[u8; 6]) -> u8 {
        // SAFETY: on the BTstack thread after hfp_ag_init; 6 bytes.
        let status = unsafe { ffi::bluecaster_hfp_ag_connect(addr.as_ptr()) };
        tracing::debug!(target: "btstack", "hfp_ag_connect {}: 0x{status:02X}", addr_str(addr));
        status
    }

    pub fn hfp_ag_release(&self, acl_handle: u16) -> u8 {
        // SAFETY: on the BTstack thread after hfp_ag_init.
        let status = unsafe { ffi::bluecaster_hfp_ag_release(acl_handle) };
        tracing::debug!(target: "btstack", "hfp_ag_release acl 0x{acl_handle:04X}: 0x{status:02X}");
        status
    }

    /// Opens the HFP audio connection (eSCO / SCO) on the service level
    /// connection of `acl`: codec negotiation first when both sides support
    /// it. The result comes as HFP_SUBEVENT_AUDIO_CONNECTION_ESTABLISHED
    /// ([`crate::Source::Hfp`]).
    pub fn hfp_ag_audio_connect(&self, acl: u16) -> u8 {
        // SAFETY: on the BTstack thread after hfp_ag_init.
        let status = unsafe { ffi::bluecaster_hfp_ag_audio_connect(acl) };
        tracing::debug!(target: "btstack", "hfp_ag_audio_connect acl 0x{acl:04X}: 0x{status:02X}");
        status
    }

    /// Why the HFP AG on `acl` sends nothing, for the log: its state,
    /// codecs state, command, OK pending, audio connection asked for,
    /// RFCOMM / ACL can send, HCI packet buffer taken, response pending.
    /// None without a service level connection.
    pub fn hfp_ag_send_state(&self, acl: u16) -> Option<[u8; 9]> {
        let mut out = [0u8; 9];
        // SAFETY: on the BTstack thread after hfp_ag_init; `out` holds 9.
        let n = unsafe { ffi::bluecaster_hfp_ag_send_state(acl, out.as_mut_ptr(), out.len() as u8) };
        (n as usize == out.len()).then_some(out)
    }

    /// Closes the HFP audio connection; HFP_SUBEVENT_AUDIO_CONNECTION_RELEASED
    /// follows
    pub fn hfp_ag_audio_release(&self, acl: u16) -> u8 {
        // SAFETY: on the BTstack thread after hfp_ag_init.
        let status = unsafe { ffi::bluecaster_hfp_ag_audio_release(acl) };
        tracing::debug!(target: "btstack", "hfp_ag_audio_release acl 0x{acl:04X}: 0x{status:02X}");
        status
    }

    /// The voice codecs the headphones listed on the service level
    /// connection of `acl` (1 CVSD, 2 mSBC, 3 LC3-SWB; CVSD alone without
    /// codec negotiation); empty without such a connection
    pub fn hfp_ag_remote_codecs(&self, acl: u16) -> Vec<u8> {
        let mut out = [0u8; 8];
        // SAFETY: on the BTstack thread after hfp_ag_init; at most out.len() written.
        let n = unsafe { ffi::bluecaster_hfp_ag_remote_codecs(acl, out.as_mut_ptr(), out.len() as u8) };
        out[..usize::from(n).min(out.len())].to_vec()
    }

    /// The voice codecs the AG offers from now on (HFP codec ids, best
    /// first, at most 3); `acl`'s service level connection negotiates again
    /// on its next audio connection. False when not applied (no voice, an
    /// empty or too long list).
    pub fn hfp_ag_set_codecs(&self, acl: u16, codecs: &[u8]) -> bool {
        let Ok(n) = u8::try_from(codecs.len()) else { return false };
        // SAFETY: on the BTstack thread after hfp_ag_init; `n` bytes read
        // from `codecs` (the C side refuses more than it holds).
        let status = unsafe { ffi::bluecaster_hfp_ag_set_codecs(acl, codecs.as_ptr(), n) };
        tracing::debug!(target: "btstack", "hfp_ag_set_codecs acl 0x{acl:04X} {codecs:?}: {status}");
        status == 0
    }

    /// Sets the headphones' HFP speaker gain (+VGS, 0..15, clamped)
    pub fn hfp_ag_set_speaker_gain(&self, acl: u16, gain: u8) -> u8 {
        // SAFETY: on the BTstack thread after hfp_ag_init.
        let status = unsafe { ffi::bluecaster_hfp_ag_set_speaker_gain(acl, gain.min(15)) };
        tracing::debug!(target: "btstack", "hfp_ag_set_speaker_gain acl 0x{acl:04X} {gain}: 0x{status:02X}");
        status
    }

    /// Sets the headphones' HFP microphone gain (+VGM, 0..15, clamped)
    pub fn hfp_ag_set_microphone_gain(&self, acl: u16, gain: u8) -> u8 {
        // SAFETY: on the BTstack thread after hfp_ag_init.
        let status = unsafe { ffi::bluecaster_hfp_ag_set_microphone_gain(acl, gain.min(15)) };
        tracing::debug!(target: "btstack", "hfp_ag_set_microphone_gain acl 0x{acl:04X} {gain}: 0x{status:02X}");
        status
    }

    /// Sends one SCO packet with this payload (at most 255 bytes; use
    /// [`Stack::sco_packet_length`] minus the 3 header bytes). Only after
    /// HCI_EVENT_SCO_CAN_SEND_NOW ([`crate::Source::Sco`]); 0 = sent,
    /// otherwise BTstack's status (BTSTACK_ACL_BUFFERS_FULL: not now).
    pub fn sco_send(&self, handle: u16, payload: &[u8]) -> u8 {
        let Ok(len) = u8::try_from(payload.len()) else {
            return crate::consts::ERROR_CODE_INVALID_HCI_COMMAND_PARAMETERS;
        };
        // SAFETY: on the BTstack thread; the shim copies `payload` (len
        // bytes) into HCI's outgoing buffer during the call.
        unsafe { ffi::bluecaster_sco_send(handle, payload.as_ptr(), len as u16) }
    }

    /// Asks for HCI_EVENT_SCO_CAN_SEND_NOW for this SCO connection
    pub fn sco_request_can_send_now(&self, handle: u16) {
        // SAFETY: on the BTstack thread; unknown handles are ignored.
        unsafe { ffi::bluecaster_sco_request_can_send_now(handle) };
    }

    /// The SCO packet length (3 header bytes included) BTstack wants for
    /// this connection; 0 for an unknown handle. On an H2 transport
    /// ([`Stack::transport_is_h2`]) BTstack asserts that the controller's SCO
    /// data packet length holds 3 ms of audio (48 bytes CVSD, 24
    /// transparent): check that first.
    pub fn sco_packet_length(&self, handle: u16) -> u16 {
        // SAFETY: on the BTstack thread; unknown handles give 0.
        unsafe { ffi::bluecaster_sco_packet_length(handle) }
    }

    /// The installed transport is an H2 one (SCO over USB isochronous,
    /// [`crate::HciBackend::is_h2`])
    pub fn transport_is_h2(&self) -> bool {
        transport::kind() == transport::TransportKind::H2
    }

    /// Whether the transport can carry SCO data now
    /// ([`crate::HciBackend::sco_ready`])
    pub fn sco_ready(&self) -> bool {
        transport::sco_ready()
    }

    /// Hides the SCO commands of HCI init from BTstack (the default of every
    /// run; see crate::transport): off when the stack offers voice. Takes
    /// effect only before [`Stack::hci_init`] / [`Stack::install_transport`]:
    /// false afterwards.
    pub fn set_sco_hidden(&self, hidden: bool) -> bool {
        let ok = transport::set_sco_hidden(hidden);
        if !ok {
            tracing::warn!(target: "hci", "SCO hidden: can only be changed before hci_init");
        }
        ok
    }

    /// SDP records: A2DP source (player), AVRCP controller and target with
    /// these supported features
    pub fn sdp_register_records(&self, controller_features: u16, target_features: u16) {
        tracing::debug!(target: "btstack", "sdp records: AVRCP controller features 0x{controller_features:04X}, target 0x{target_features:04X}");
        // SAFETY: on the BTstack thread after sdp_init; buffers are static in C.
        unsafe { ffi::bluecaster_sdp_register_records(controller_features, target_features) };
    }

    /// A2DP source stream endpoint in slot 0..MAX_NR_AVDTP_STREAM_ENDPOINTS.
    /// Returns the local SEID.
    pub fn create_stream_endpoint(&self, slot: usize, codec_type: u8, caps: &[u8], config: &[u8]) -> Option<u8> {
        if caps.len() > CODEC_INFO_MAX || config.len() > CODEC_INFO_MAX {
            tracing::debug!(target: "btstack", "stream endpoint slot {slot}: caps {} / config {} bytes over {CODEC_INFO_MAX}", caps.len(), config.len());
            return None;
        }
        // SAFETY: on the BTstack thread after a2dp_source_init; the shim
        // copies caps / config into static buffers of CODEC_INFO_MAX bytes.
        let seid = unsafe {
            ffi::bluecaster_create_stream_endpoint(
                slot as c_int,
                codec_type,
                caps.as_ptr(),
                caps.len() as u16,
                config.as_ptr(),
                config.len() as u16,
            )
        };
        tracing::debug!(target: "btstack", "stream endpoint slot {slot}: codec type 0x{codec_type:02X}, caps {caps:02X?}, SEID {seid}");
        (seid != 0).then_some(seid)
    }

    // ---- A2DP sink tool (developer mode) ----

    /// The sink's media handler and configuration check: once per stack,
    /// before the first [`Stack::sink_endpoint`]
    pub fn sink_init(&self) {
        // SAFETY: on the BTstack thread after a2dp_source_init (AVDTP is up).
        unsafe { ffi::bluecaster_sink_init() };
    }

    /// The tool is on: devices may open an AVDTP connection beside an open
    /// one (otherwise only when none is open, as with one connection)
    pub fn sink_set_on(&self, on: bool) {
        // SAFETY: on the BTstack thread.
        unsafe { ffi::bluecaster_sink_set_on(on as c_int) };
    }

    /// The sink stream endpoint in `slot` (after the source's), created the
    /// first time in this stack. Returns the local SEID.
    pub fn sink_endpoint(&self, slot: usize, codec_type: u8, caps: &[u8]) -> Option<u8> {
        if caps.len() > CODEC_INFO_MAX {
            return None;
        }
        // SAFETY: on the BTstack thread after sink_init; the shim copies caps
        // into a static buffer of CODEC_INFO_MAX bytes.
        let seid =
            unsafe { ffi::bluecaster_sink_endpoint(slot as c_int, codec_type, caps.as_ptr(), caps.len() as u16) };
        tracing::debug!(target: "btstack", "sink endpoint slot {slot}: codec type 0x{codec_type:02X}, caps {caps:02X?}, SEID {seid}");
        (seid != 0).then_some(seid)
    }

    /// The sink endpoint in `slot` in BTstack's list (a remote's DISCOVER
    /// sees it) or out of it (only while no AVDTP connection uses it)
    pub fn sink_endpoint_listed(&self, slot: usize, listed: bool) {
        // SAFETY: on the BTstack thread; the shim checks the slot.
        unsafe { ffi::bluecaster_sink_endpoint_listed(slot as c_int, listed as c_int) };
    }

    /// The source endpoint in `slot` in BTstack's list or out of it (one an
    /// AVDTP connection uses stays listed). Returns whether it is listed.
    pub fn source_endpoint_listed(&self, slot: usize, listed: bool) -> bool {
        // SAFETY: on the BTstack thread.
        unsafe { ffi::bluecaster_source_endpoint_listed(slot as c_int, listed as c_int) != 0 }
    }

    /// The A2DP sink SDP record on or off
    pub fn sdp_a2dp_sink_record(&self, on: bool) {
        // SAFETY: on the BTstack thread after sdp_init; the record is static in C.
        unsafe { ffi::bluecaster_sdp_a2dp_sink_record(on as c_int) };
    }

    /// Registers the AVRCP target record again with these features
    pub fn sdp_avrcp_target_features(&self, target_features: u16) {
        // SAFETY: on the BTstack thread after sdp_register_records.
        unsafe { ffi::bluecaster_sdp_avrcp_target_features(target_features) };
    }

    /// Inquiry scan (other devices find the PC) on or off
    pub fn gap_discoverable(&self, on: bool) {
        tracing::debug!(target: "btstack", "discoverable {on}");
        // SAFETY: on the BTstack thread after hci_init.
        unsafe { ffi::bluecaster_gap_discoverable(on as c_int) };
    }

    /// Classic BR/EDR Page Scan on or off (paused while actively streaming A2DP
    /// to eliminate periodic 11.25 ms radio listen interruptions, restored on stop)
    pub fn gap_connectable(&self, on: bool) {
        tracing::debug!(target: "btstack", "connectable (page scan) {on}");
        // SAFETY: on the BTstack thread after hci_init.
        unsafe { ffi::bluecaster_gap_connectable(on as c_int) };
    }

    /// Classic ACL HCI QoS Setup (`HCI_SERVICE_TYPE_BEST_EFFORT = 1` with tight
    /// latency gives active A2DP higher baseband slot priority / tighter Tpoll
    /// without risking Guaranteed-mode LMP rejection on headsets)
    pub fn gap_qos_set_a2dp_best_effort(&self, con_handle: u16, latency_us: u32) -> u8 {
        const HCI_SERVICE_TYPE_BEST_EFFORT: u8 = 1;
        const DONT_CARE: u32 = 0xFFFF_FFFF;
        // SAFETY: on the BTstack thread after hci_init.
        let status = unsafe {
            ffi::bluecaster_gap_qos_set(con_handle, HCI_SERVICE_TYPE_BEST_EFFORT, 0, 0, latency_us, DONT_CARE)
        };
        tracing::debug!(
            target: "btstack",
            "QoS setup 0x{con_handle:04X} (best effort, latency {latency_us} us): 0x{status:02X}"
        );
        status
    }

    pub fn gap_class_of_device(&self, class_of_device: u32) {
        tracing::debug!(target: "btstack", "class of device 0x{class_of_device:06X}");
        // SAFETY: on the BTstack thread after hci_init.
        unsafe { ffi::bluecaster_gap_class_of_device(class_of_device) };
    }

    /// Closes an AVDTP connection whatever role it has
    pub fn avdtp_disconnect(&self, avdtp_cid: u16) -> u8 {
        // SAFETY: on the BTstack thread.
        unsafe { ffi::bluecaster_avdtp_disconnect(avdtp_cid) }
    }

    /// The target's absolute volume (0..127), notified to a controller that
    /// registered for it
    pub fn avrcp_target_volume_changed(&self, avrcp_cid: u16, volume: u8) -> u8 {
        // SAFETY: on the BTstack thread.
        unsafe { ffi::bluecaster_avrcp_target_volume_changed(avrcp_cid, volume) }
    }

    /// Realtek vendor commands before HCI Reset (firmware download)
    pub fn enable_custom_pre_init(&self) {
        // SAFETY: on the BTstack thread, after hci_init.
        unsafe { ffi::hci_enable_custom_pre_init() };
    }

    /// The Realtek download's product ID and folder; `firmware_file` loads
    /// that file instead of the folder's firmware (the config stays the
    /// folder's)
    pub fn realtek_setup(&self, product_id: u16, folder: &str, firmware_file: Option<&str>) {
        tracing::debug!(
            target: "btstack",
            "realtek setup: product ID 0x{product_id:04X}, folder {folder}, firmware file of its own {}",
            firmware_file.is_some()
        );
        let p = keep_path(folder);
        let f = firmware_file.map_or(std::ptr::null(), keep_path);
        // SAFETY: on the BTstack thread; the paths outlive BTstack (PATHS,
        // cleared only after deinit); BTstack copies nothing and keeps p,
        // csrc/realtek.c keeps f (or NULL, clearing an earlier one).
        unsafe {
            ffi::btstack_chipset_realtek_set_product_id(product_id);
            ffi::btstack_chipset_realtek_set_firmware_folder_path(p);
            ffi::btstack_chipset_realtek_set_config_folder_path(p);
            ffi::bluecaster_realtek_set_firmware_file(f);
        }
    }

    /// Registers the Realtek chipset driver (runs its init at once); it
    /// opens "<name>.bin", else "<name>" (csrc/realtek.c)
    pub fn set_chipset_realtek(&self) {
        tracing::debug!(target: "btstack", "chipset: Realtek driver registered");
        // SAFETY: on the BTstack thread after hci_init; the instance is static.
        unsafe { ffi::hci_set_chipset(ffi::bluecaster_realtek_instance()) };
    }

    /// Registers the Broadcom chipset driver with a PatchRAM (.hcd) file
    pub fn set_chipset_bcm(&self, hcd_path: &str) {
        tracing::debug!(target: "btstack", "chipset: Broadcom driver registered, PatchRAM {hcd_path}");
        let p = keep_path(hcd_path);
        // SAFETY: on the BTstack thread after hci_init; p outlives BTstack.
        unsafe {
            ffi::btstack_chipset_bcm_set_hcd_file_path(p);
            ffi::hci_set_chipset(ffi::btstack_chipset_bcm_instance());
        }
    }

    // ---- Raw transport: a firmware loader before HCI init ----

    /// Opens the transport installed with [`Stack::install_transport`] for a
    /// firmware loader in the app: until [`Stack::raw_end`], the
    /// controller's packets go to [`crate::App::on_raw_packet`], not to
    /// BTstack. False if the transport could not be opened.
    pub fn raw_begin(&self) -> bool {
        transport::set_raw(true);
        let opened = transport::open();
        if !opened {
            transport::set_raw(false);
        }
        tracing::debug!(target: "hci", "raw transport begin: opened {opened}");
        opened
    }

    /// Sends a packet as it is (H4 packet type, packet without type byte):
    /// no LE hidden. Logged to the HCI capture.
    pub fn raw_send(&self, packet_type: u8, packet: &[u8]) -> bool {
        crate::callbacks::log_packet(packet_type, false, packet);
        transport::send_raw(packet_type, packet)
    }

    /// Sends an HCI command on the ACL data pipe, where an Intel bootloader
    /// takes Secure Send; logged to the HCI capture as the command it is
    pub fn raw_send_bulk_command(&self, command: &[u8]) -> bool {
        crate::callbacks::log_packet(crate::consts::HCI_COMMAND_DATA_PACKET, false, command);
        transport::send_raw(crate::consts::HCI_ACL_DATA_PACKET, command)
    }

    /// A USB control transfer for a chip loader
    /// ([`crate::HciBackend::control`]). Not an HCI packet: logged to the
    /// HCI capture as a log line with its result, so the capture keeps the
    /// whole sequence in order.
    pub fn raw_control(&self, request: &crate::ControlRequest) -> Result<Vec<u8>, String> {
        let result = transport::control(request);
        let outcome = match &result {
            Ok(data) if data.is_empty() => "ok".to_owned(),
            Ok(data) => data.iter().map(|b| format!("{b:02x}")).collect::<String>(),
            Err(e) => format!("failed: {e}"),
        };
        let line = format!("USB control {} -> {outcome}", request.describe());
        tracing::debug!(target: "hci", "{line}");
        crate::callbacks::log_packet(crate::consts::LOG_MESSAGE_PACKET, false, line.as_bytes());
        result
    }

    /// The open USB device's descriptors ([`crate::HciBackend::usb_descriptors`])
    pub fn usb_descriptors(&self) -> Option<crate::UsbDescriptors> {
        transport::usb_descriptors()
    }

    /// The controller runs its bootloader, see
    /// [`crate::HciBackend::set_bootloader`]
    pub fn set_bootloader(&self, on: bool) {
        transport::set_bootloader(on);
    }

    /// Ends raw mode: packets go to BTstack again. The transport stays open;
    /// [`Stack::hci_init_installed`] and [`Stack::power_on`] follow.
    pub fn raw_end(&self) {
        tracing::debug!(target: "hci", "raw transport end");
        transport::set_raw(false);
    }

    /// Release the physical USB handle before opening the shared transport after firmware bring-up.
    pub fn close_installed_transport(&self) {
        transport::close();
    }

    // ---- HCI ----

    /// HCI_POWER_ON: opens the transport. Err if it could not be opened.
    pub fn power_on(&self) -> Result<(), i32> {
        // SAFETY: on the BTstack thread, after hci_init.
        let r = unsafe { ffi::hci_power_control(1) };
        tracing::debug!(target: "btstack", "hci power on: {r}");
        if r == 0 { Ok(()) } else { Err(r) }
    }

    pub fn power_off(&self) {
        // SAFETY: on the BTstack thread, after hci_init.
        let r = unsafe { ffi::hci_power_control(0) };
        tracing::debug!(target: "btstack", "hci power off: {r}");
    }

    pub fn hci_initialized(&self) -> bool {
        INITIALIZED.with(|i| i.get() & INIT_HCI != 0)
    }

    pub fn hci_state(&self) -> HciState {
        if !self.hci_initialized() {
            return HciState::Off;
        }
        // SAFETY: on the BTstack thread, after hci_init.
        match unsafe { ffi::bluecaster_hci_get_state() } {
            1 => HciState::Initializing,
            2 => HciState::Working,
            3 => HciState::Halting,
            4 => HciState::Sleeping,
            5 => HciState::FallingAsleep,
            _ => HciState::Off,
        }
    }

    pub fn can_send_command_now(&self) -> bool {
        // SAFETY: on the BTstack thread, after hci_init.
        unsafe { ffi::bluecaster_hci_can_send_command_now() != 0 }
    }

    /// The HCI transport reported a permanent failure ([`crate::Upstream::fail`])
    pub fn transport_failed(&self) -> bool {
        transport::failed()
    }

    /// A command given whole (opcode, parameter length, parameters), for
    /// Developer > Debug's vendor command; its answer comes as any other
    pub fn cmd_raw(&self, packet: &[u8]) -> u8 {
        let mut copy = packet.to_vec();
        // SAFETY: on the BTstack thread, after hci_init; the buffer lives for
        // the call and the transport copies it.
        let status = unsafe { ffi::hci_send_cmd_packet(copy.as_mut_ptr(), copy.len() as c_int) };
        tracing::debug!(target: "btstack", "raw command {packet:02X?}: 0x{status:02X}");
        status
    }

    pub fn cmd_set_afh_classification(&self, map: &[u8; 10]) -> u8 {
        // SAFETY: on the BTstack thread; map has the 10 bytes the shim reads.
        let status = unsafe { ffi::bluecaster_cmd_set_afh_classification(map.as_ptr()) };
        tracing::debug!(target: "btstack", "set AFH host classification {map:02X?}: 0x{status:02X}");
        status
    }

    pub fn cmd_read_afh_channel_map(&self, con_handle: u16) -> u8 {
        // SAFETY: on the BTstack thread.
        let status = unsafe { ffi::bluecaster_cmd_read_afh_channel_map(con_handle) };
        tracing::trace!(target: "btstack", "read AFH channel map 0x{con_handle:04X}: 0x{status:02X}");
        status
    }

    pub fn cmd_read_rssi(&self, con_handle: u16) -> u8 {
        // SAFETY: on the BTstack thread.
        let status = unsafe { ffi::bluecaster_cmd_read_rssi(con_handle) };
        tracing::trace!(target: "btstack", "read RSSI 0x{con_handle:04X}: 0x{status:02X}");
        status
    }

    pub fn cmd_read_failed_contact_counter(&self, con_handle: u16) -> u8 {
        // SAFETY: on the BTstack thread.
        let status = unsafe { ffi::bluecaster_cmd_read_failed_contact_counter(con_handle) };
        tracing::trace!(target: "btstack", "read failed contact counter 0x{con_handle:04X}: 0x{status:02X}");
        status
    }

    pub fn cmd_read_clock(&self, handle: u16) -> u8 {
        // SAFETY: called on the BTstack thread.
        unsafe { ffi::bluecaster_cmd_read_clock(handle) }
    }

    pub fn cmd_read_link_quality(&self, con_handle: u16) -> u8 {
        // SAFETY: on the BTstack thread.
        let status = unsafe { ffi::bluecaster_cmd_read_link_quality(con_handle) };
        tracing::trace!(target: "btstack", "read link quality 0x{con_handle:04X}: 0x{status:02X}");
        status
    }

    /// LE Read ISO Link Quality of a CIS (answered by Command Complete)
    pub fn cmd_le_read_iso_link_quality(&self, cis_handle: u16) -> u8 {
        // SAFETY: on the BTstack thread.
        let status = unsafe { ffi::bluecaster_cmd_le_read_iso_link_quality(cis_handle) };
        tracing::trace!(target: "btstack", "LE read ISO link quality 0x{cis_handle:04X}: 0x{status:02X}");
        status
    }

    /// Answered by a Read Remote Version Information Complete event
    pub fn cmd_read_remote_version(&self, con_handle: u16) -> u8 {
        // SAFETY: on the BTstack thread.
        let status = unsafe { ffi::bluecaster_cmd_read_remote_version(con_handle) };
        tracing::trace!(target: "btstack", "read remote version 0x{con_handle:04X}: 0x{status:02X}");
        status
    }

    pub fn cmd_read_link_supervision_timeout(&self, con_handle: u16) -> u8 {
        // SAFETY: on the BTstack thread.
        let status = unsafe { ffi::bluecaster_cmd_read_link_supervision_timeout(con_handle) };
        tracing::trace!(target: "btstack", "read link supervision timeout 0x{con_handle:04X}: 0x{status:02X}");
        status
    }

    /// Asks the controller to use again every ACL packet type BTstack asks
    /// for at connection set-up; answered by a Command Status, then a
    /// Connection Packet Type Changed event
    pub fn cmd_restore_acl_packet_types(&self, con_handle: u16) -> u8 {
        // SAFETY: on the BTstack thread, after hci_init.
        let types = unsafe { ffi::bluecaster_usable_acl_packet_types() };
        // SAFETY: on the BTstack thread.
        let status = unsafe { ffi::bluecaster_cmd_change_connection_packet_type(con_handle, types) };
        tracing::debug!(target: "btstack", "change packet type 0x{con_handle:04X} to 0x{types:04X}: 0x{status:02X}");
        status
    }

    /// Restricts Classic ACL packet types on `con_handle` to EDR 2 Mbps
    /// (`2-DH5`/`2-DH3`/`2-DH1`, π/4-DQPSK) by setting the inverted "may NOT be
    /// used" bits (`0x2204`) for fragile 8-DPSK `3-DH5`/`3-DH3`/`3-DH1` packets.
    ///
    /// For streams whose max ACL payload is `<= 679 B` (e.g. `LDAC 990` at 677 B
    /// on 883-byte MTU or `SBC-XQ bp38` at 673 B on 660-byte MTU), `2-DH5` uses
    /// the exact same 6 baseband slots (`3.75 ms`) as `3-DH5` while providing
    /// ~4 dB better SNR / 2.4 GHz interference resilience.
    pub fn cmd_set_acl_packet_types_2dh5(&self, con_handle: u16) -> u8 {
        /// Bluetooth Core Vol 4 Part E §7.1.14: bit 2 (`3-DH1`), bit 9 (`3-DH3`),
        /// bit 13 (`3-DH5`) = "SHALL NOT BE USED".
        const DISABLE_EDR_3M_MASK: u16 = 0x2204;
        // SAFETY: on the BTstack thread, after hci_init.
        let full = unsafe { ffi::bluecaster_usable_acl_packet_types() };
        let types = full | DISABLE_EDR_3M_MASK;
        // SAFETY: on the BTstack thread.
        let status = unsafe { ffi::bluecaster_cmd_change_connection_packet_type(con_handle, types) };
        tracing::debug!(
            target: "btstack",
            "change packet type 0x{con_handle:04X} to 2-DH5 preferred 0x{types:04X} (full 0x{full:04X}): 0x{status:02X}"
        );
        status
    }

    /// Lets the remote put the link into sniff mode or not (role switch
    /// stays allowed); answered by a Command Complete
    pub fn cmd_allow_sniff(&self, con_handle: u16, allow: bool) -> u8 {
        // SAFETY: on the BTstack thread.
        let status = unsafe { ffi::bluecaster_cmd_write_link_policy(con_handle, i32::from(allow)) };
        tracing::debug!(target: "btstack", "link policy 0x{con_handle:04X}, sniff {allow}: 0x{status:02X}");
        status
    }

    /// Frees BTstack's command slot held by `opcode`, a command the
    /// controller never answered: BTstack gets a Command Status with
    /// `status` as if from the controller. Only for commands BTstack does not
    /// wait on itself, and only while it cannot send another command.
    pub fn release_command_slot(&self, opcode: u16, status: u8) {
        tracing::debug!(target: "btstack", "command slot of 0x{opcode:04X} released (status 0x{status:02X})");
        // SAFETY: on the BTstack thread, after hci_init; the shim builds the
        // event in its own buffer.
        unsafe { ffi::bluecaster_hci_command_status_inject(opcode, status) }
    }

    /// ACL packets of the link handed to the controller and not yet reported
    /// sent by Number Of Completed Packets (None: no such link)
    pub fn acl_packets_in_controller(&self, con_handle: u16) -> Option<u32> {
        // SAFETY: on the BTstack thread.
        let n = unsafe { ffi::bluecaster_acl_packets_in_controller(con_handle) };
        u32::try_from(n).ok()
    }

    /// The link's role as BTstack keeps it: Some(true) central, Some(false)
    /// peripheral, None without the link
    pub fn acl_role_central(&self, con_handle: u16) -> Option<bool> {
        // SAFETY: on the BTstack thread.
        match unsafe { ffi::bluecaster_acl_role(con_handle) } {
            0 => Some(true),
            1 => Some(false),
            _ => None,
        }
    }

    /// Requests an LMP role switch to Central (Master, `role = 0`) on an
    /// active Classic ACL link so single-radio dual-mode adapters keep piconet
    /// ownership for concurrent BLE HID peripherals.
    pub fn gap_request_central_role(&self, addr: &[u8; 6]) -> u8 {
        // SAFETY: on the BTstack thread; `addr` points to 6 valid bytes.
        unsafe { ffi::bluecaster_gap_request_role(addr.as_ptr(), 0) }
    }

    /// The encryption key size BTstack read for the link (None: no link or
    /// not encrypted yet)
    pub fn acl_encryption_key_size(&self, con_handle: u16) -> Option<u8> {
        // SAFETY: on the BTstack thread.
        let n = unsafe { ffi::bluecaster_acl_encryption_key_size(con_handle) };
        u8::try_from(n).ok().filter(|&n| n > 0)
    }

    /// Asks BTstack for the remote features unless it has them (its own
    /// query, once per link); the answer is an HCI event
    pub fn remote_features_query(&self, con_handle: u16) {
        // SAFETY: on the BTstack thread.
        unsafe { ffi::bluecaster_remote_features_query(con_handle) }
    }

    /// The controller's ACL buffer: longer L2CAP packets go out in several
    pub fn max_acl_data_packet_length(&self) -> u16 {
        // SAFETY: on the BTstack thread, after hci_init.
        unsafe { ffi::bluecaster_max_acl_data_packet_length() }
    }

    /// The next SDP channel to `addr` asks for authentication and encryption
    /// before it opens (None: none does)
    pub fn secure_next_sdp(&self, addr: Option<&[u8; 6]>) {
        // SAFETY: on the BTstack thread; addr is 6 bytes or null.
        unsafe { ffi::bluecaster_secure_next_sdp(addr.map_or(std::ptr::null(), |a| a.as_ptr())) }
    }

    /// Ends a page still running: its Connection Complete follows at once
    pub fn cmd_create_connection_cancel(&self, addr: &[u8; 6]) -> u8 {
        // SAFETY: on the BTstack thread; addr is 6 bytes.
        let status = unsafe { ffi::bluecaster_cmd_create_connection_cancel(addr.as_ptr()) };
        tracing::debug!(target: "btstack", "create connection cancel: 0x{status:02X}");
        status
    }

    pub fn cmd_read_bd_addr(&self) -> u8 {
        // SAFETY: on the BTstack thread.
        unsafe { ffi::bluecaster_cmd_read_bd_addr() }
    }

    pub fn cmd_read_local_version(&self) -> u8 {
        // SAFETY: on the BTstack thread.
        let status = unsafe { ffi::bluecaster_cmd_read_local_version() };
        tracing::debug!(target: "btstack", "read local version: 0x{status:02X}");
        status
    }

    pub fn acl_state(&self, addr: &[u8; 6]) -> AclState {
        let mut handle = 0u16;
        // SAFETY: on the BTstack thread; addr is 6 bytes, handle writable.
        match unsafe { ffi::bluecaster_acl_state(addr.as_ptr(), &mut handle) } {
            -1 => AclState::None,
            0 => AclState::Paging,
            1 => AclState::Open(handle),
            3 => AclState::Closing,
            _ => AclState::Other,
        }
    }

    // ---- GAP ----

    pub fn inquiry_start(&self, duration_1280ms_units: u8) -> i32 {
        // SAFETY: on the BTstack thread.
        let r = unsafe { ffi::gap_inquiry_start(duration_1280ms_units) };
        tracing::debug!(target: "btstack", "inquiry start ({duration_1280ms_units} x 1.28 s): {r}");
        r
    }

    pub fn inquiry_stop(&self) -> i32 {
        // SAFETY: on the BTstack thread.
        let r = unsafe { ffi::gap_inquiry_stop() };
        tracing::debug!(target: "btstack", "inquiry stop: {r}");
        r
    }

    /// Asks a device found by an inquiry for its name (`clock_offset` with
    /// bit 15 set when known)
    pub fn remote_name_request(&self, addr: &[u8; 6], page_scan_repetition_mode: u8, clock_offset: u16) -> i32 {
        // SAFETY: on the BTstack thread; addr is 6 bytes.
        let r = unsafe { ffi::gap_remote_name_request(addr.as_ptr(), page_scan_repetition_mode, clock_offset) };
        tracing::debug!(target: "btstack", "remote name request {}: {r}", addr_str(addr));
        r
    }

    /// A remote name request to a connected device, sent at once (0) or not
    /// (the controller takes no command now)
    pub fn cmd_remote_name_request(&self, addr: &[u8; 6]) -> u8 {
        // SAFETY: on the BTstack thread; addr is 6 bytes.
        let status = unsafe { ffi::bluecaster_cmd_remote_name_request(addr.as_ptr()) };
        tracing::debug!(target: "btstack", "remote name request (connected) {}: 0x{status:02X}", addr_str(addr));
        status
    }

    /// Ends a remote name request early (BTstack has no call for it): the
    /// controller then completes it with an error status
    pub fn cmd_remote_name_request_cancel(&self, addr: &[u8; 6]) -> u8 {
        // SAFETY: on the BTstack thread; addr is 6 bytes.
        let status = unsafe { ffi::bluecaster_cmd_remote_name_request_cancel(addr.as_ptr()) };
        tracing::debug!(target: "btstack", "remote name request cancel {}: 0x{status:02X}", addr_str(addr));
        status
    }

    pub fn ssp_confirmation_response(&self, addr: &[u8; 6]) {
        tracing::debug!(target: "btstack", "SSP confirmation response to {}", addr_str(addr));
        // SAFETY: on the BTstack thread; addr is 6 bytes.
        unsafe { ffi::gap_ssp_confirmation_response(addr.as_ptr()) };
    }

    /// Legacy pairing PIN (BTstack copies it)
    pub fn pin_code_response(&self, addr: &[u8; 6], pin: &str) {
        let pin = CString::new(pin).unwrap_or_default();
        // SAFETY: on the BTstack thread; both pointers valid during the call.
        unsafe { ffi::gap_pin_code_response(addr.as_ptr(), pin.as_ptr()) };
    }

    pub fn disconnect(&self, con_handle: u16) -> u8 {
        // SAFETY: on the BTstack thread.
        let status = unsafe { ffi::gap_disconnect(con_handle) };
        tracing::debug!(target: "btstack", "gap disconnect 0x{con_handle:04X}: 0x{status:02X}");
        status
    }

    pub fn drop_link_key(&self, addr: &[u8; 6]) {
        tracing::debug!(target: "btstack", "dropping the link key of {}", addr_str(addr));
        let mut a = *addr;
        // SAFETY: on the BTstack thread; a is a writable copy of 6 bytes.
        unsafe { ffi::gap_drop_link_key_for_bd_addr(a.as_mut_ptr()) };
    }

    /// The stored link key of `addr` and its type (None also without a
    /// [`LinkKeyStore`])
    pub fn link_key(&self, addr: &[u8; 6]) -> Option<([u8; 16], i32)> {
        LINK_KEYS.with(|s| s.borrow_mut().as_mut().and_then(|s| s.get(addr)))
    }

    /// Stores a link key again, e.g. one dropped by [`Stack::drop_link_key`]
    pub fn store_link_key(&self, addr: &[u8; 6], key: &[u8; 16], key_type: i32) {
        tracing::debug!(target: "btstack", "storing the link key of {} again", addr_str(addr));
        LINK_KEYS.with(|s| {
            if let Some(s) = s.borrow_mut().as_mut() {
                s.put(addr, key, key_type);
            }
        });
    }

    /// After a failed classic authentication: when `addr`'s stored key is
    /// one an LE pairing derived, the device is remembered as turning such
    /// keys down (JBL Tour Pro 3 agree to it over LE, then refuse it over
    /// BR/EDR) and true is returned
    pub fn refuse_link_key_from_le(&self, addr: &[u8; 6]) -> bool {
        LINK_KEYS.with(|s| {
            let mut s = s.borrow_mut();
            let Some(s) = s.as_mut() else { return false };
            let from_le = s.is_from_le(addr);
            if from_le {
                s.refuse_from_le(addr);
            }
            from_le
        })
    }

    /// Puts back the classic key an LE pairing replaced for `addr`
    /// ([`LinkKeyStore::keep_replaced`]); false when none was kept
    pub fn restore_replaced_link_key(&self, addr: &[u8; 6]) -> bool {
        LINK_KEYS.with(|s| {
            let mut s = s.borrow_mut();
            let Some(s) = s.as_mut() else { return false };
            let Some((key, key_type)) = s.take_replaced(addr) else { return false };
            s.put(addr, &key, key_type);
            true
        })
    }

    // ---- A2DP source ----

    /// Returns the A2DP connection id, or BTstack's status
    pub fn a2dp_establish_stream(&self, addr: &[u8; 6]) -> Result<u16, u8> {
        let mut a = *addr;
        let mut cid = 0u16;
        // SAFETY: on the BTstack thread; pointers valid during the call.
        let status = unsafe { ffi::a2dp_source_establish_stream(a.as_mut_ptr(), &mut cid) };
        if status == 0 { Ok(cid) } else { Err(status) }
    }

    pub fn a2dp_disconnect(&self, a2dp_cid: u16) -> u8 {
        // SAFETY: on the BTstack thread.
        let status = unsafe { ffi::a2dp_source_disconnect(a2dp_cid) };
        tracing::debug!(target: "btstack", "a2dp disconnect cid 0x{a2dp_cid:04X}: 0x{status:02X}");
        status
    }

    #[allow(clippy::too_many_arguments)]
    pub fn a2dp_set_config_sbc(
        &self,
        a2dp_cid: u16,
        local_seid: u8,
        remote_seid: u8,
        sampling_frequency: u16,
        channel_mode: i32,
        block_length: i32,
        subbands: i32,
        allocation_method: i32,
        min_bitpool: u8,
        max_bitpool: u8,
    ) -> u8 {
        // SAFETY: on the BTstack thread; plain values.
        unsafe {
            ffi::bluecaster_set_config_sbc(
                a2dp_cid,
                local_seid,
                remote_seid,
                sampling_frequency,
                channel_mode,
                block_length,
                subbands,
                allocation_method,
                min_bitpool,
                max_bitpool,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn a2dp_set_config_aac(
        &self,
        a2dp_cid: u16,
        local_seid: u8,
        remote_seid: u8,
        object_type: i32,
        sampling_frequency: u32,
        channels: u8,
        bit_rate: u32,
        vbr: bool,
    ) -> u8 {
        // SAFETY: on the BTstack thread; plain values.
        unsafe {
            ffi::bluecaster_set_config_aac(
                a2dp_cid,
                local_seid,
                remote_seid,
                object_type,
                sampling_frequency,
                channels,
                bit_rate,
                vbr as u8,
            )
        }
    }

    pub fn a2dp_set_config_other(&self, a2dp_cid: u16, local_seid: u8, remote_seid: u8, info: &[u8]) -> u8 {
        if info.len() > CODEC_INFO_MAX {
            tracing::debug!(target: "btstack", "set config other: {} bytes of codec info, over {CODEC_INFO_MAX}", info.len());
            return crate::consts::ERROR_CODE_INVALID_HCI_COMMAND_PARAMETERS;
        }
        // SAFETY: on the BTstack thread; the shim copies info (<=
        // CODEC_INFO_MAX bytes) into a persistent buffer.
        unsafe { ffi::bluecaster_set_config_other(a2dp_cid, local_seid, remote_seid, info.as_ptr(), info.len() as u8) }
    }

    pub fn a2dp_start_stream(&self, a2dp_cid: u16, local_seid: u8) -> u8 {
        // SAFETY: on the BTstack thread.
        unsafe { ffi::a2dp_source_start_stream(a2dp_cid, local_seid) }
    }

    pub fn a2dp_pause_stream(&self, a2dp_cid: u16, local_seid: u8) -> u8 {
        // SAFETY: on the BTstack thread.
        unsafe { ffi::a2dp_source_pause_stream(a2dp_cid, local_seid) }
    }

    pub fn a2dp_request_can_send_now(&self, a2dp_cid: u16, local_seid: u8) {
        // SAFETY: on the BTstack thread.
        unsafe { ffi::a2dp_source_stream_endpoint_request_can_send_now(a2dp_cid, local_seid) }
    }

    /// Largest media payload after the 12-byte RTP header, or None
    pub fn a2dp_max_media_payload_size(&self, a2dp_cid: u16, local_seid: u8) -> Option<u16> {
        // SAFETY: on the BTstack thread.
        let n = unsafe { ffi::a2dp_max_media_payload_size(a2dp_cid, local_seid) };
        (n > 0).then_some(n as u16)
    }

    pub fn a2dp_send_media_payload_rtp(
        &self,
        a2dp_cid: u16,
        local_seid: u8,
        marker: u8,
        timestamp: u32,
        payload: &[u8],
    ) -> u8 {
        if payload.len() > u16::MAX as usize {
            return crate::consts::ERROR_CODE_INVALID_HCI_COMMAND_PARAMETERS;
        }
        // SAFETY: on the BTstack thread; payload valid during the call
        // (BTstack copies it into its outgoing buffer).
        unsafe {
            ffi::a2dp_source_stream_send_media_payload_rtp(
                a2dp_cid,
                local_seid,
                marker,
                timestamp,
                payload.as_ptr(),
                payload.len() as u16,
            )
        }
    }

    /// Media packet sent as is (no RTP header: aptX, aptX LL)
    pub fn a2dp_send_media_packet(&self, a2dp_cid: u16, local_seid: u8, packet: &[u8]) -> u8 {
        if packet.len() > u16::MAX as usize {
            return crate::consts::ERROR_CODE_INVALID_HCI_COMMAND_PARAMETERS;
        }
        // SAFETY: on the BTstack thread; packet valid during the call.
        unsafe { ffi::a2dp_source_stream_send_media_packet(a2dp_cid, local_seid, packet.as_ptr(), packet.len() as u16) }
    }

    pub fn avdtp_state_for_addr(&self, addr: &[u8; 6]) -> (AvdtpState, u16) {
        let mut cid = 0u16;
        // SAFETY: on the BTstack thread; addr 6 bytes, cid writable.
        let s = unsafe { ffi::bluecaster_avdtp_state_for_addr(addr.as_ptr(), &mut cid) };
        (avdtp_state(s), cid)
    }

    pub fn avdtp_state_for_cid(&self, avdtp_cid: u16) -> AvdtpState {
        // SAFETY: on the BTstack thread.
        avdtp_state(unsafe { ffi::bluecaster_avdtp_state_for_cid(avdtp_cid) })
    }

    // ---- AVRCP ----

    pub fn avrcp_connect(&self, addr: &[u8; 6]) -> Result<u16, u8> {
        let mut a = *addr;
        let mut cid = 0u16;
        // SAFETY: on the BTstack thread; pointers valid during the call.
        let status = unsafe { ffi::avrcp_connect(a.as_mut_ptr(), &mut cid) };
        tracing::debug!(target: "btstack", "avrcp connect {}: 0x{status:02X}, cid 0x{cid:04X}", addr_str(addr));
        if status == 0 { Ok(cid) } else { Err(status) }
    }

    pub fn avrcp_disconnect(&self, avrcp_cid: u16) -> u8 {
        // SAFETY: on the BTstack thread.
        let status = unsafe { ffi::avrcp_disconnect(avrcp_cid) };
        tracing::debug!(target: "btstack", "avrcp disconnect cid 0x{avrcp_cid:04X}: 0x{status:02X}");
        status
    }

    pub fn avrcp_set_absolute_volume(&self, avrcp_cid: u16, volume: u8) -> u8 {
        // SAFETY: on the BTstack thread.
        unsafe { ffi::avrcp_controller_set_absolute_volume(avrcp_cid, volume) }
    }

    pub fn avrcp_enable_notification(&self, avrcp_cid: u16, event_id: u8) -> u8 {
        // SAFETY: on the BTstack thread.
        unsafe { ffi::avrcp_controller_enable_notification(avrcp_cid, event_id as c_int) }
    }

    pub fn avrcp_target_support_event(&self, avrcp_cid: u16, event_id: u8) -> u8 {
        // SAFETY: on the BTstack thread.
        unsafe { ffi::avrcp_target_support_event(avrcp_cid, event_id as c_int) }
    }

    pub fn avrcp_target_set_playback_status(&self, avrcp_cid: u16, status: u8) -> u8 {
        // SAFETY: on the BTstack thread.
        let r = unsafe { ffi::avrcp_target_set_playback_status(avrcp_cid, status as c_int) };
        tracing::debug!(target: "btstack", "avrcp playback status {status} on cid 0x{avrcp_cid:04X}: 0x{r:02X}");
        r
    }

    pub fn avrcp_target_play_status(&self, avrcp_cid: u16, length_ms: u32, position_ms: u32, status: u8) -> u8 {
        // SAFETY: on the BTstack thread.
        unsafe { ffi::avrcp_target_play_status(avrcp_cid, length_ms, position_ms, status as c_int) }
    }

    // ---- Run loop ----

    /// Timer `id` (0..16) fires once after `timeout_ms` ([`crate::App::on_timer`]);
    /// starting a running timer restarts it
    pub fn timer_start(&self, id: u32, timeout_ms: u32) -> bool {
        // SAFETY: on the BTstack thread; timers are static in C.
        unsafe { ffi::bluecaster_timer_start(id, timeout_ms) != 0 }
    }

    pub fn timer_stop(&self, id: u32) {
        // SAFETY: on the BTstack thread.
        unsafe { ffi::bluecaster_timer_stop(id) }
    }

    // ---- Teardown (crate::run) ----

    /// Closes what HCI left open and deinitializes every profile and HCI
    pub(crate) fn deinit(&self) {
        let init = INITIALIZED.with(|i| i.replace(0));
        tracing::debug!(target: "btstack", "deinit (initialized 0x{init:02X})");
        // SAFETY: on the BTstack thread after the run loop has stopped; each
        // deinit only for what was initialized.
        unsafe {
            if init & INIT_HCI != 0 && ffi::bluecaster_hci_get_state() != 0 {
                // Power off did not finish (or was skipped for an adapter
                // that went away): release the device anyway, or the next
                // open in this process finds it busy
                if transport::loss_expected() {
                    tracing::info!(target: "btstack", "HCI not off at exit, closing the transport");
                } else {
                    tracing::warn!(target: "btstack", "HCI not off at exit, closing the transport");
                }
                transport::close();
            }
            if init & INIT_LE != 0 {
                self.le_deinit(init & INIT_ATT != 0);
            }
            if init & INIT_AVRCP != 0 {
                ffi::avrcp_target_deinit();
                ffi::avrcp_controller_deinit();
                ffi::avrcp_deinit();
            }
            if init & INIT_A2DP != 0 {
                ffi::a2dp_source_deinit();
            }
            if init & INIT_HFP != 0 {
                ffi::bluecaster_hfp_ag_deinit();
            }
            if init & INIT_HID != 0 {
                ffi::bluecaster_hid_host_deinit();
            }
            if init & INIT_RFCOMM != 0 {
                ffi::bluecaster_rfcomm_deinit();
            }
            if init & INIT_SDP != 0 {
                ffi::bluecaster_sdp_client_deinit();
                ffi::sdp_deinit();
            }
            if init & INIT_L2CAP != 0 {
                ffi::l2cap_deinit();
            }
            if init & INIT_HCI != 0 {
                ffi::hci_deinit();
            }
        }
        transport::uninstall();
        PATHS.with(|p| p.borrow_mut().clear());
    }
}

fn log_le_hidden() {
    if transport::le_hidden() {
        tracing::info!(target: "hci", "LE hidden: not using the controller's LE support (LE Audio off)");
    }
    if transport::sco_hidden() {
        tracing::debug!(target: "hci", "SCO hidden: no SCO flow control / erroneous data reporting at init (no voice)");
    }
}

pub(crate) fn addr_str(a: &[u8; 6]) -> String {
    a.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":")
}

fn avdtp_state(raw: c_int) -> AvdtpState {
    match raw {
        -1 => AvdtpState::None,
        1 => AvdtpState::Open,
        _ => AvdtpState::Pending,
    }
}
