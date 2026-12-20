//! bluecaster-core.exe: the resident BlueCaster process (core service, tray, IPC
//! for the UI). `--cli` runs the command line instead (same core, no tray
//! and no IPC). A GUI-subsystem program: the resident process opens no
//! console window; `--cli` attaches to the console it was started from.
//! `--quit` asks a running core to exit (the installer uses it).
//! `--resync` asks a running core to restart its A2DP stream (a shortcut
//! key's target: headphones that grew their buffer drop the delay).
//! `--headless` runs the core without a tray of its own: the session agent
//! shows it (what a Windows service will host).

#![cfg_attr(test, allow(clippy::disallowed_methods))]
#![forbid(unsafe_code)]
#![windows_subsystem = "windows"]

mod agent;
mod agent_shell;
mod benchmark;
mod bundle;
mod cli;
mod crashes;
mod driver;
mod handover;
mod headless;
mod ldac_auto;
mod logging;
mod pairing;
mod quit;
mod request;
mod resident;
mod resync;
mod resync_hotkey;
mod rfcomm;
mod rules;
mod server;
mod service_host;
mod service_setup;
mod state;
mod tray_image;
mod vb_cable;
mod zip;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Apply optional `--workspace <dir>` before any CLI or resident path lookup so
    // an installed `%ProgramFiles%\BlueCaster\bluecaster-core.exe` strictly resolves
    // `config\` (`ldac_config.json`, `adapter_pin.json`) and `data\` inside that
    // explicit workspace without falling back to walking `current_dir()` ancestors.
    if let Some(pos) = args.iter().position(|a| a == "--workspace")
        && let Some(raw) = args.get(pos + 1).filter(|s| !s.trim().is_empty())
    {
        let ws = std::path::PathBuf::from(raw);
        ldac_auto::set_workspace_override(ws.clone());
        win_sys::controller_policy::set_workspace_override(ws.clone());
        bluecaster_core::paths::set_explicit_workspace_data(ws.join("data"));
    }
    // Verify x86-64-v3 CPU features (AVX2/FMA/BMI2) up front so unsupported CPUs
    // receive a clear diagnostic instead of crashing with 0xC000001D.
    let cli_like = args.iter().any(|a| {
        matches!(
            a.as_str(),
            "--cli"
                | "--quit"
                | "--resync"
                | "--benchmark-json"
                | "--ldac-dry-run"
                | "--ldac-list-paired"
                | "--ldac-add-device"
                | "--ldac-setup-virtual-audio"
                | "--service"
                | "--install-service"
                | "--uninstall-service"
        )
    });
    if let Err(_msg) = win_sys::cpu::check_x86_64_v3_or_report(!cli_like) {
        std::process::exit(3);
    }
    // The keyboards and mice guard (win_sys::hid_guard), started by a core
    // that passes their input to Windows: no logs, no settings, no window
    if args.first().map(String::as_str) == Some(win_sys::hid_guard::GUARD_ARG) {
        std::process::exit(win_sys::hid_guard::run(&args[1..]));
    }
    // The input helper (crate input-helper), started by a headless core or
    // the service: no logs, no settings, no window
    if args.first().map(String::as_str) == Some(input_helper::HELPER_ARG) {
        std::process::exit(input_helper::helper::run(&args[1..]));
    }
    // The session agent (session_host::run_agent), started by hand or by a
    // core with --session-agent: logs to that core, no settings, no window
    if args.first().map(String::as_str) == Some(agent::AGENT_ARG) {
        std::process::exit(agent::run(&args[1..]));
    }
    // The A2DP sink tool on a second adapter (developer mode), started by a
    // core: logs to its stderr, which that core writes into its own log
    if args.first().map(String::as_str) == Some(bluecaster_core::sink_child::CHILD_ARG) {
        logging::init_child();
        std::process::exit(bluecaster_core::sink_child::run_child(&args[1..]));
    }
    // Service mode's elevated helper: one request to the service, then
    // exit; neither logs nor the settings folder
    if args.first().map(String::as_str) == Some(request::REQUEST_ARG) {
        std::process::exit(request::run(&args));
    }
    // The Windows service (`--service`, started by the service control
    // manager: the headless core in service mode), and creating or
    // removing it (`--install-service`, `--uninstall-service`)
    if let Some(code) = service_host::dispatch(&args) {
        std::process::exit(code);
    }
    if args.iter().any(|a| a == "--quit") {
        // Neither logs nor the settings folder: only the running core's
        win_sys::console::attach_parent();
        std::process::exit(quit::run());
    }
    if args.iter().any(|a| a == "--resync") {
        // As --quit: the running core logs it
        win_sys::console::attach_parent();
        std::process::exit(resync::run());
    }
    if args.iter().any(|a| a == benchmark::ARG_BENCHMARK_JSON) {
        win_sys::console::attach_parent();
        std::process::exit(benchmark::run(&args));
    }
    if let Some(code) = ldac_auto::dispatch_cli(&args) {
        std::process::exit(code);
    }
    let cli_mode = args.iter().any(|a| a == "--cli");
    if cli_mode {
        win_sys::console::attach_parent();
    }
    // The command line logs to the console only; the resident process to
    // daily files in the settings folder. The folder of 2.0.x is moved only
    // once no 2.0.x core or v1 writes to it any more (resident::run stops
    // them, then calls config_dir again)
    bluecaster_core::paths::set_old_app_check(old_app_runs);
    // Service mode (`--headless --service-data <dir>`): the data root is
    // that folder, before anything reads a path
    if args.iter().any(|a| a == headless::HEADLESS_ARG)
        && let Some(code) = headless::enter_service_mode(&args)
    {
        std::process::exit(code);
    }
    // When launched directly (e.g. Windows Task Scheduler `--background --ldac-auto`
    // without BLUECASTER_CONFIG_DIR in the environment), prefer the portable
    // workspace `data` directory if it exists alongside `config\ldac_config.json`
    // so link keys, LE bonds, and logs stay unified.
    if let Some(ws_data) = ldac_auto::discover_workspace_data_dir() {
        bluecaster_core::paths::set_default_config_dir(ws_data);
    }
    let config = bluecaster_core::paths::config_dir();
    // Developer mode's logging from the first line (the settings are read
    // again, with their log lines, when the service starts)
    let dev = if cli_mode { Default::default() } else { bluecaster_core::settings::Settings::load(&config).log() };
    let log = logging::init(&logging::LogOptions {
        dir: (!cli_mode).then(|| bluecaster_core::paths::log_dir(&config)),
        console: cli_mode,
        crash_dir: Some(bluecaster_core::paths::crash_dir(&config)),
        dev,
        agent: false,
    });
    if let Some(note) = bluecaster_core::paths::take_folder_note() {
        tracing::info!("{note}");
    }
    // The driver packages tell unlisted adapters' chips and every adapter's
    // driver facts: read from the start, on their own thread (the first
    // read after Windows started takes a while; the kept list of the
    // store's USB INFs shortens it while the store is unchanged)
    if !cli_mode {
        bt_host::driver_package::set_kept_file(bluecaster_core::paths::driver_packages_file(&config));
        bt_host::driver_package::start_reading();
    }
    let code = if cli_mode {
        cli::run(&args)
    } else if args.iter().any(|a| a == headless::HEADLESS_ARG) {
        headless::run(&args)
    } else {
        resident::run(&args)
    };
    // process::exit skips destructors: flush the log first
    drop(log);
    std::process::exit(code);
}
/// A 2.0.x core or v1 runs (paths::set_old_app_check). Not when a core of
/// this version runs already: it holds their mutexes itself, and has dealt
/// with their folder.
fn old_app_runs() -> bool {
    use win_sys::single_instance::{V1_MUTEX_NAME, is_held};
    !is_held(&ipc::core_mutex_name()) && (is_held(&ipc::old_core_mutex_name()) || is_held(V1_MUTEX_NAME))
}

fn core_state(s: ipc::StreamState) -> bluecaster_core::StreamState {
    use bluecaster_core::StreamState as S;
    match s {
        ipc::StreamState::Idle => S::Idle,
        ipc::StreamState::Connecting => S::Connecting,
        ipc::StreamState::Streaming => S::Streaming,
        ipc::StreamState::Reconnecting => S::Reconnecting,
        ipc::StreamState::Error => S::Error,
    }
}

/// The connection flow for the diagnostics view (diag.flow)
pub(crate) fn flow_view(state: &state::CoreState) -> ipc::FlowView {
    let flow = logging::hub().flow();
    let now = state.with_snapshot(|s| core_state(s.stream.state));
    flow_view_of(&flow, now, state.rates())
}

fn flow_view_of(
    flow: &bluecaster_core::diag::ConnectionFlow,
    now: bluecaster_core::StreamState,
    rates: Option<bluecaster_core::diag::AudioRates>,
) -> ipc::FlowView {
    let sess = flow.session();
    let steps = flow
        .rows(Some(now), rates)
        .into_iter()
        .map(|r| ipc::FlowStepView {
            step: r.step.key().trim_start_matches("dbgc.step.").into(),
            status: r.status.key().trim_start_matches("dbgc.status.").into(),
            elapsed_ms: r.elapsed_ms,
            detail: r.detail,
            detail_msg: r.detail_msg.map(|m| ipc::Msg { key: m.key.into(), args: m.args }),
            seq: (r.seq != 0).then_some(r.seq),
            time_ms: r.time_ms,
        })
        .collect();
    ipc::FlowView {
        session: sess.id,
        first_seq: (sess.id != 0).then_some(sess.first_seq),
        start_ms: sess.start_ms,
        stop_ms: sess.stop_ms,
        reconnects: sess.reconnects,
        steps,
    }
}

/// The codec details back in the core's types (the same fields)
fn core_codec_details(d: ipc::CodecDetails) -> bluecaster_core::CodecDetails {
    bluecaster_core::CodecDetails {
        mtu: d.mtu,
        rtp: d.rtp,
        media_header: d.media_header,
        frame_samples: d.frame_samples,
        frame_bytes: d.frame_bytes,
        frames_per_packet: d.frames_per_packet,
        sbc: d.sbc.map(|s| bluecaster_core::SbcDetails {
            channel_mode: s.channel_mode,
            blocks: s.blocks,
            subbands: s.subbands,
            allocation: s.allocation,
            bitpool: s.bitpool,
            config_bitpool: s.config_bitpool,
            abr_bitpool: s.abr_bitpool,
            device: s.device.map(|c| bluecaster_core::SbcDeviceCaps {
                sample_rates: c.sample_rates,
                channel_modes: c.channel_modes,
                blocks: c.blocks,
                subbands: c.subbands,
                allocations: c.allocations,
                min_bitpool: c.min_bitpool,
                max_bitpool: c.max_bitpool,
            }),
        }),
        aac: d.aac.map(|a| bluecaster_core::AacDetails {
            object_type: a.object_type,
            bit_rate: a.bit_rate,
            device: a.device.map(|c| bluecaster_core::AacDeviceCaps {
                object_types: c.object_types,
                sample_rates: c.sample_rates,
                channels: c.channels,
                max_bitrate: c.max_bitrate,
                vbr: c.vbr,
            }),
        }),
        device: d.device.map(|c| bluecaster_core::CodecDeviceCaps {
            codec: c.codec,
            sample_rates: c.sample_rates,
            bit_depths: c.bit_depths,
            max_bitrate: c.max_bitrate,
            lhdcv5_low_latency: c.lhdcv5_low_latency,
        }),
        aptx_adaptive: d
            .aptx_adaptive
            .map(|a| bluecaster_core::AptxAdaptiveDetails { r2: a.r2, source_timed: a.source_timed }),
    }
}

/// The PC around the adapter BlueCaster uses (the [Environment] section),
/// read now: Copy Diagnostics, the bundle and reports ask for it, never the
/// window's refresh
pub(crate) fn environment(state: &state::CoreState) -> bluecaster_core::environment::Report {
    let (_, s) = state.snapshot();
    let settings = state.service.settings();
    let winusb: Vec<&ipc::AdapterInfo> =
        s.adapter.adapters.iter().filter(|a| a.driver == ipc::DriverKind::Winusb).collect();
    // The adapter the stack has open, else the one it would open
    let chosen = settings.adapter_id.trim();
    let in_use = s
        .adapter
        .active_instance
        .clone()
        .or_else(|| winusb.iter().find(|a| a.instance_id.eq_ignore_ascii_case(chosen)).map(|a| a.instance_id.clone()))
        .or_else(|| winusb.first().map(|a| a.instance_id.clone()));
    bluecaster_core::environment::gather(&bluecaster_core::environment::Context {
        in_use,
        filter: settings.adapter_filter_on(),
        service: bluecaster_core::paths::service_mode(),
    })
}

/// The diagnostic info with the facts a report is prefilled with (diag.info)
pub(crate) fn diag_info(state: &state::CoreState, mask: bool) -> ipc::DiagInfo {
    let env = environment(state);
    ipc::DiagInfo { text: diag_text(state, mask, &env), facts: Some(env.facts()) }
}

/// The text of "copy diagnostic info", with `env`'s section
pub(crate) fn diag_text(state: &state::CoreState, mask: bool, env: &bluecaster_core::environment::Report) -> String {
    use bluecaster_core::diag;
    let (_, s) = state.snapshot();
    let hub = logging::hub();
    let flow = hub.flow();
    let lines = hub.recent();
    let log: Vec<_> = lines.iter().map(logging::entry).collect();
    // The driver packages: a read that has not finished in a few seconds
    // (the first after Windows started) leaves them out
    let packages = bt_host::driver_package::this_pc_within(std::time::Duration::from_secs(5));
    // One block per adapter: its driver facts, state and firmware, with
    // what the adapter list and the environment read of it
    let adapters: Vec<String> = bluecaster_core::adapter::adapters(false, state.service.settings().adapter_filter_on())
        .iter()
        .map(|a| {
            let id = a.device.instance_id.as_str();
            let info = s.adapter.adapters.iter().find(|i| i.instance_id.eq_ignore_ascii_case(id));
            let radio = env.radios.usb.iter().find(|r| r.instance_id.eq_ignore_ascii_case(id));
            diag::adapter_block(a, packages.as_deref(), info, radio)
        })
        .collect();
    let settings = state.service.settings();
    let profile = s
        .active_profile
        .as_ref()
        .and_then(|n| bluecaster_core::profiles::load(&state.config_dir()).into_iter().find(|p| &p.name == n));
    let stream_state = core_state(s.stream.state);
    let info = s.stream.info.as_ref().map(|i| bluecaster_core::StreamInfo {
        codec: i.codec.clone(),
        bitrate_kbps: i.bitrate_kbps,
        sample_rate: i.sample_rate,
        channels: i.channels,
        bits: i.bits,
        source_sample_rate: i.source_sample_rate,
        source_channels: i.source_channels,
        source_bits: i.source_bits,
        requested_codec: i.requested_codec.clone(),
        requested_in_use: i.requested_in_use,
        abr: i.abr,
        bitrate_capped: i.bitrate_capped,
        hi_res_set: i.hi_res_set,
        low_latency: i.low_latency,
        source: core_source(i.source.as_ref()),
        details: i.details.clone().map(|d| Box::new(core_codec_details(*d))),
    });
    let firmware = bt_host::loaded_firmware().summary();
    // LE Audio (experimental) of the running stack: stream, ISO counters,
    // devices with their TMAP / GMAP roles
    let le_audio = state.service.host().filter(|_| state.service.le_audio_active()).map(|h| {
        let stream = state.service.le_stream().map(|d| d.summary);
        diag::LeAudioDiag { stats: stream.is_some().then(|| h.le_stream_stats()), stream, devices: h.le_devices() }
    });
    let stats = state.service.stats();
    let capture = state.service.capture();
    let capture_path = capture.path();
    let adapter_addresses = adapter_addresses(&s.adapter.adapters);
    let environment = env.section();
    diag::diag_text(&diag::DiagInput {
        env: diag::Environment::current(),
        settings: &settings,
        state: stream_state,
        adapters: &adapters,
        firmware: firmware.as_deref(),
        profile: profile.as_ref(),
        stream: info.as_ref(),
        stats: Some(&stats),
        hci_capture: capture_path.as_deref().map(|p| (p, capture.bytes_written())),
        flow: &flow,
        rates: state.rates(),
        log: &log,
        clock: hub.clock(),
        mask,
        adapter_addresses: &adapter_addresses,
        le_audio: le_audio.as_ref(),
        logging: Some(&logging_line(&state.config_dir())),
        clients: &server::clients(),
        environment: Some(&environment),
    })
}

/// The saved devices' names, for the HCI capture to mask wherever they
/// appear (it learns the others from the packets that name a device)
pub(crate) fn know_saved_names(capture: &bt_host::HciCapture, config: &std::path::Path) {
    let profiles = bluecaster_core::profiles::load(config);
    let devices = bluecaster_core::devices::load(config).into_iter().chain(bluecaster_core::devices::load_le(config));
    let names: Vec<String> = profiles.into_iter().map(|p| p.device_name).chain(devices.map(|d| d.name)).collect();
    capture.know_names(names.iter().map(String::as_str));
}

/// The adapters' own addresses, as remembered (`<adapter>` in masked text)
pub(crate) fn adapter_addresses(adapters: &[ipc::AdapterInfo]) -> Vec<String> {
    adapters.iter().filter_map(|a| a.address.clone()).collect()
}

/// "Logging" of the diagnostic info: verbose logging, and the crash
/// reports and flight recorder files a diagnostic bundle would include
fn logging_line(config: &std::path::Path) -> String {
    use bluecaster_core::paths;
    let count = |dir: std::path::PathBuf, ext: &str| {
        std::fs::read_dir(dir)
            .map_or(0, |d| d.flatten().filter(|e| e.path().extension().is_some_and(|x| x == ext)).count())
    };
    let verbose = match logging::verbose() {
        Some(v) => {
            format!("verbose ({:?}, {} min left)", v.level, v.until_ms.saturating_sub(logging::unix_ms()) / 60_000)
        }
        None => "normal".into(),
    };
    let always = match logging::always_verbose() {
        Some(l) => format!(", always {l:?} (developer mode)"),
        None => String::new(),
    };
    let capped = if logging::file_capped() { " (today's file is full: debug lines stopped)" } else { "" };
    format!(
        "{verbose}{always}{capped}; {} crash report(s); {} HCI flight recording(s)",
        count(paths::crash_dir(config), "txt"),
        count(paths::recorder_dir(config), "pklg")
    )
}

/// The protocol's source back to the core's (for diag_text)
fn core_source(s: Option<&ipc::SourceInfo>) -> bluecaster_core::SourceInfo {
    let kind = match s.map(|s| s.kind.as_str()) {
        Some("virtual") => "virtual",
        Some("output") => "output",
        Some("app") => "app",
        Some("tone") => "tone",
        _ => "loopback",
    };
    bluecaster_core::SourceInfo {
        kind,
        name: s.map(|s| s.name.clone()).unwrap_or_default(),
        waiting: s.is_some_and(|s| s.waiting),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bluecaster_core::diag::{AudioRates, ConnectionFlow};
    use tracing::Level;

    fn streaming_flow() -> ConnectionFlow {
        let mut f = ConnectionFlow::new();
        let lines = [
            (100, "bluecaster_core::stream", "stream: device AA:BB:CC:DD:EE:FF codec None"),
            (200, "bt_host", "connecting to AA:BB:CC:DD:EE:FF"),
            (300, "bt_host::app", "signaling connection established (cid 0x0041)"),
            (400, "bluecaster_core::service", "state Streaming: Streaming"),
        ];
        for (t, target, m) in lines {
            f.feed(t, target, Level::INFO, m);
        }
        f
    }

    #[test]
    fn flow_steps_name_their_lines() {
        let v = flow_view_of(&streaming_flow(), bluecaster_core::StreamState::Streaming, None);
        assert_eq!((v.session, v.first_seq), (1, Some(1)));
        let connect = v.steps.iter().find(|s| s.step == "connect").unwrap();
        assert_eq!((connect.seq, connect.time_ms, connect.elapsed_ms), (Some(3), Some(300), Some(200)));
        let pending = v.steps.iter().find(|s| s.step == "encoder").unwrap();
        assert_eq!((pending.seq, pending.time_ms), (None, None));
        let empty = flow_view_of(&ConnectionFlow::new(), bluecaster_core::StreamState::Idle, None);
        assert_eq!(empty.first_seq, None);
    }

    #[test]
    fn audio_rates_reach_the_audio_step() {
        // The Audio step only reports live rates once it finished
        let mut f = streaming_flow();
        f.feed(500, "bt_host::app", Level::INFO, "streaming started");
        f.feed(600, "audio_capture", Level::INFO, "audio capture started: 48000 Hz");
        let idle = AudioRates::default();
        let stalled = AudioRates { packets_per_second: 0.0, kbps: 0.0, capture_frames_per_second: 48000.0 };
        let live = AudioRates { packets_per_second: 120.0, kbps: 990.0, capture_frames_per_second: 48000.0 };
        for (rates, key) in [(idle, "dbgc.audio_idle"), (stalled, "dbgc.audio_stalled"), (live, "dbgc.audio_live")] {
            let v = flow_view_of(&f, bluecaster_core::StreamState::Streaming, Some(rates));
            let audio = v.steps.iter().find(|s| s.step == "audio").unwrap();
            assert_eq!(audio.detail_msg.as_ref().map(|m| m.key.as_str()), Some(key));
        }
        // Without rates the log's detail stays
        let v = flow_view_of(&f, bluecaster_core::StreamState::Streaming, None);
        let audio = v.steps.iter().find(|s| s.step == "audio").unwrap();
        assert!(audio.detail_msg.is_none());
    }

    #[test]
    fn firmware_status_per_adapter() {
        let a = ipc::AdapterInfo {
            instance_id: String::new(),
            vid: 0x2357,
            pid: 0x0604,
            display_name: "RTL8761BU".into(),
            device_name: String::new(),
            vendor: "Realtek".into(),
            driver: ipc::DriverKind::Winusb,
            driver_service: "WinUSB".into(),
            realtek_chip: Some("RTL8761BU".into()),
            firmware_present: Some(false),
            firmware_files: vec!["rtl8761bu_fw.bin".into(), "rtl8761bu_config.bin".into()],
            firmware_invalid: None,
            firmware_download: true,
            firmware_from_driver: false,
            firmware_driver: false,
            vendor_note: None,
            restart_needed: false,
            le_audio: None,
            address: None,
            bt_version: None,
            windows_name: None,
            driver_firmware: None,
            problem_code: None,
            health: None,
            driver_packages: None,
            firmware_source: None,
        };
        let csr = ipc::AdapterInfo { display_name: "CSR8510".into(), firmware_present: None, ..a.clone() };
        let intel = ipc::AdapterInfo {
            display_name: "Intel".into(),
            firmware_present: None,
            vendor_note: Some(ipc::Msg::new("firmware.vendor_intel")),
            ..a.clone()
        };
        let page = ipc::AdapterInfo { firmware_invalid: Some("rtl8761bu_fw.bin".into()), ..a.clone() };
        let mediatek = ipc::AdapterInfo {
            display_name: "MT7925".into(),
            firmware_present: None,
            vendor_note: Some(ipc::Msg::new("firmware.vendor_mediatek")),
            firmware_source: Some(ipc::FirmwareSource {
                available: true,
                summary: "driver BT_RAM_CODE_MT7925_1_1_hdr.bin (mtkbtfilterx.inf 26.40.3.69)".into(),
                ..ipc::FirmwareSource::default()
            }),
            ..a.clone()
        };
        let status = bluecaster_core::diag::firmware_status;
        assert_eq!(
            status(&mediatek),
            "loaded at start (vendor's driver or firmware folder); found before the start: driver \
             BT_RAM_CODE_MT7925_1_1_hdr.bin (mtkbtfilterx.inf 26.40.3.69)"
        );
        assert_eq!(status(&a), "MISSING (rtl8761bu_fw.bin, rtl8761bu_config.bin)");
        assert_eq!(status(&csr), "none needed");
        assert_eq!(
            status(&page),
            "INVALID: rtl8761bu_fw.bin is not a valid file (rtl8761bu_fw.bin, rtl8761bu_config.bin)"
        );
        assert_eq!(status(&intel), "loaded at start when needed (firmware folder or Intel's driver)");
    }

    #[test]
    fn sources_go_back_to_the_core() {
        let s = ipc::SourceInfo { kind: "app".into(), name: "x.exe".into(), waiting: true };
        let c = core_source(Some(&s));
        assert_eq!((c.kind, c.name.as_str(), c.waiting), ("app", "x.exe", true));
        assert_eq!(core_source(None).kind, "loopback");
    }
}
