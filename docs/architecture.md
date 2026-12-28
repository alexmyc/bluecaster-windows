# System Architecture

**BlueCaster for Windows (BlueCaster Hi-Fi)** (`alexmyc/bluecaster-windows`) is a user-mode Bluetooth Classic A2DP audio stack built in Rust & C FFI on top of Microsoft's inbox **`winusb.inf`** driver and **BTstack**. It pairs a **24-bit / 48 kHz PCM input path with no pre-encoding DSP or bit-depth truncation (LDAC encodes at fixed 990 kbps HQ)** alongside **AAC VBR 5** (Afterburner, 20 kHz bandwidth, TPDF dither) and **SBC-XQ** (Dual Channel, ~552 kbps) on Windows without unsigned kernel drivers or disabling Secure Boot, while supporting simultaneous **BLE HID (HOGP)** peripheral coexistence on a single Bluetooth adapter.

> **Compile vs. Runtime Scope Note:** Unused codec crates (`aptx-adaptive`, `openaptx-sys`, `lhdcv5-sys`, `opus-sys`, `ssc-sys`) and the upstream GPUI desktop UI are excluded from `Cargo.toml`. Dormant LE Audio (`le-audio`, `lc3-sys`) and HFP voice (`voice-link`) crates remain **compiled-inert and runtime-disabled** in this A2DP-only build (the tray workflow never initializes LE Audio ISO streams or HFP/SCO telephony profiles).

---

## 1. End-to-End Audio & Radio Pipeline

```mermaid
flowchart LR
    subgraph Apps["Windows Audio Apps"]
        App["Browser / Media Player<br/>(WASAPI Shared or Exclusive)"]
    end

    subgraph Endpoint["Dynamic Virtual Playback Endpoint"]
        VBC["CABLE In 16ch<br/>(24-bit / 48 kHz Stereo, SysFx Off)<br/>Hidden When Idle"]
    end

    subgraph Core["bluecaster-core.exe (Medium Integrity · MMCSS Pro Audio · Zero-Alloc Hot Path)"]
        Cap["WASAPI Event Capture<br/>(AUDCLNT_STREAMFLAGS_EVENTCALLBACK)"]
        Ring["Cache-Line Isolated SPSC Ring<br/>(rtrb · #[repr(align(64))] · VirtualLock)"]
        Conv["AVX2 SIMD TPDF DSP (win-sys::simd_dsp)<br/>(LDAC: 24-bit MSB i32 · 9.43x speedup)<br/>(AAC/SBC-XQ: 16-bit TPDF · 6.96x speedup)"]
        Enc["Lossy A2DP Encoders<br/>(libldac HQ 990 | FDK-AAC VBR 5 | Rust SBC-XQ)"]
        Pkt["EDR Slot-Aligned Packetizer<br/>(2-DH5 679 B / 3-DH5 1021 B · Congestion Coalescing)"]
        BT["BTstack Engine + Closed-Loop RF Telemetry<br/>(A2DP + AVRCP AbsVol + BLE HOGP + ACL RTT EWMA)"]
    end

    subgraph USB["Pre-Allocated Overlapped WinUSB I/O Ring"]
        RingIO["hci-transport (rtrb -> OverlappedBulkTxRing)<br/>VirtualLock Slabs · WinUsb_WritePipe (hEvent|1)"]
        Radio["USB Bluetooth Controller<br/>(e.g. Intel AX200 8087:0029)"]
    end

    App --> VBC
    VBC --> Cap
    Cap --> Ring
    Ring --> Conv
    Conv --> Enc
    Enc --> Pkt
    Pkt --> BT
    BT --> RingIO
    RingIO --> Radio
```

### Key Pipeline Properties (`v2.0.0`)

1. **24-bit / 48 kHz PCM Input Path with AVX2 SIMD TPDF DSP & Physical RAM Locking:**
   - Dynamically unhides and renames `CABLE In 16ch` (`<Headphone> (BlueCaster Hi-Fi)`) at 24-bit / 48,000 Hz stereo with Windows system audio enhancements disabled (`Disable_SysFx`), Exclusive Mode permitted (`AllowExclusive` + `ExclusivePriority`), and a `-0.14 dB` shared-mode session ceiling (`0.984`) to prevent Windows `CAudioLimiter` peak clipping without adding artificial EQ or resampling.
   - Explicit runtime-dispatched `std::arch::x86_64` AVX2 SIMD kernels (`win_sys::simd_dsp`, with portable scalar fallback) run 8-lane SplitMix64-seeded `xorshift32` TPDF dithering directly on capture buffers: **`f32 -> i24` MSB-aligned `i32`** (`-141 dBFS` floor, `0.270 µs`/10 ms round, **`9.43×`** faster than scalar) for `libldac`, and **`f32 -> i16`** (`-93 dBFS` flat floor, `0.289 µs`/10 ms round, **`6.96×`** faster than scalar) for `fdk-aac` and `SBC-XQ`.
   - Real-time scratchpads and Overlapped USB transfer slabs are pinned in physical RAM via `VirtualLock` (`win_sys::mem_lock::PinnedSlab`, gracefully degrading on working-set quota limits) and hot producer/consumer atomics are isolated on 64-byte cache lines (`#[repr(align(64))]`) to prevent false sharing.
   - Built-in laptop speakers (`Speakers (Realtek Audio)`) are never muted or hijacked. When headphones disconnect, Windows restores the pre-session output device and hides the virtual endpoint again.
2. **EDR Packet-Size Boundary Alignment & Closed-Loop RF Link Telemetry:**
   - Aligns AVDTP media payloads within Bluetooth Classic EDR packet-size boundary ceilings (`2-DH5`: `679 B` ACL -> `663 B` media ceiling; `3-DH5`: `1021 B` ACL -> `1005 B` media ceiling) so L2CAP + RTP + media frames fit cleanly inside single multi-slot ACL packets without spilling by a few bytes into an extra split packet.
   - Tracks per-handle `HCI_Number_Of_Completed_Packets` round-trip latency (`acl_rtt_ewma_us`) plus lock-free RSSI / Link Quality gauges in `bt_host::LinkStats` (rendered live in the tray flyout) and engages dynamic congestion coalescing during transient 2.4 GHz stalls.
3. **Pre-Allocated Overlapped WinUSB I/O Descriptor Ring (`win_sys::winusb_ring`):**
   - Replaces heap-allocated `Vec<u8>` channel queues on the ACL TX path with a lock-free `rtrb` SPSC byte ring feeding `OverlappedBulkTxRing`: 8 pre-allocated, `VirtualLock`-pinned slabs with direct `WinUsb_WritePipe` / `WinUsb_GetOverlappedResult` / `WinUsb_AbortPipe` / `WinUsb_ResetPipe` using `hEvent | 1` (bypassing `nusb`'s IOCP cleanly while keeping `hci-transport` 100% `#![forbid(unsafe_code)]`).
4. **Active 3-Codec A2DP Stack:**
   - **LDAC 990 (`libldac`):** Fixed `990 kbps` (`EQMID_HQ`), AVX2 24-bit MSB TPDF / 48 kHz `S32` input, `661 B` media payload (`677 B` ACL `<= 679 B` `2-DH5`, `187.5 pkt/s`).
   - **AAC VBR 5 (`fdk-aac`):** AVX2 16-bit TPDF / 48 kHz, in-band LATM (`TT_MP4_LATM_MCP1`), `AACENC_AFTERBURNER = 1`, explicit `20 kHz` bandwidth override, and `16 B` LATM header reserve subtracted from `AACENC_PEAK_BITRATE`.
   - **SBC-XQ (`codec::sbc`, safe Rust Bluedroid port):** AVX2 16-bit TPDF / 48 kHz, Dual Channel, 16 blocks, 8 subbands, bitpool `43` (`~552 kbps`, safely clamped to peer `max_bitpool`), with `Packetizer::end_round` partial-frame holding (`125 pkt/s`, `569 B` ACL `<= 2-DH5`).

---

## 2. Workspace Crate Dependency Architecture

Out of **24 active workspace crates**, **19 contain zero `unsafe` code** (**16** compiler-enforced via `#![forbid(unsafe_code)]`), isolating all Win32/C/C++ FFI strictly to the bottom layer:

```mermaid
flowchart TD
    subgraph Binaries["Executables (#![forbid(unsafe_code)])"]
        CoreExe["bluecaster-core-exe<br/>(Tray, AutoSwitch, IPC, --benchmark-json)"]
        DrvExe["bluecaster-driver<br/>(Elevated PnP Helper + DriverJournal CLI)"]
    end

    subgraph Logic["Safe Protocol, Audio & Host Crates (#![forbid(unsafe_code)])"]
        CoreLib["bluecaster-core<br/>(Session, VolumeSync, Profiles, StreamHealth)"]
        Pipe["pipeline<br/>(rtrb Ring, TPDF Convert, Packetizer, Measure)"]
        Codec["codec<br/>(LDAC/AAC Wrappers, Rust SBC-XQ, AVDTP Caps)"]
        CapCrate["audio-capture<br/>(WASAPI Loopback, Dynamic Virtual Endpoint)"]
        BtHost["bt-host<br/>(A2DP/AVRCP/HOGP Host, AFH, Loaders)"]
        Hid["hid-input<br/>(Report Descriptor Parser & Decoder)"]
        Hci["hci-transport<br/>(USB Bulk/Int Dispatch)"]
        Ipc["ipc & session-host<br/>(SDDL Named Pipes)"]
        Inert["Compiled-Inert / Runtime-Disabled<br/>(le-audio, voice-link, a2dp-sink, dsp)"]
    end

    subgraph FFI["Isolated unsafe FFI Boundaries (Mandatory // SAFETY: proofs)"]
        WinSys["win-sys<br/>(SetupAPI, DriverJournal, DPAPI, SDDL Pipes, MMCSS, AudioPolicy)"]
        BtSys["btstack-sys (C: BTstack)"]
        LdacSys["ldac-sys (C: libldac)"]
        AacSys["fdkaac-sys (C++: fdk-aac)"]
        Lc3Sys["lc3-sys (C: liblc3, inert)"]
        Nusb["vendored nusb (WinUSB handle patch)"]
    end

    CoreExe --> CoreLib & Pipe & Codec & CapCrate & BtHost & Ipc & WinSys
    DrvExe --> WinSys
    CoreLib --> BtHost & Pipe & CapCrate & Codec & WinSys
    Pipe --> Codec & BtHost
    BtHost --> BtSys & Hci & Hid & Codec & WinSys
    Codec --> LdacSys & AacSys & Lc3Sys
    CapCrate --> WinSys
    Hci --> Nusb & WinSys
```

---

## 3. Threading & Windows MMCSS Real-Time Scheduling Model

| Thread | Ownership | Scheduling / Priority | Blocking / Allocation Policy |
|---|---|---|---|
| **WASAPI Capture Thread** | `audio-capture` | MMCSS `Pro Audio` (`AvSetMmThreadCharacteristicsW`) + Event-driven (`AUDCLNT_STREAMFLAGS_EVENTCALLBACK`) | Lock-free push into `rtrb` SPSC byte ring; zero heap allocation in steady state |
| **Audio Encode & Packetize Thread** | `pipeline` | MMCSS `Pro Audio`, QPC `HighResTimer` (`CREATE_WAITABLE_TIMER_HIGH_RESOLUTION` + `< 50 µs` spin-tail); EcoQoS / timer-throttling suppressed (`PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION`) | Lock-free pop from `#[repr(align(64))]`-isolated `rtrb`, `VirtualLock`-pinned scratchpads, AVX2 TPDF DSP, lock-free push to `bt_host::MediaSink` (zero heap allocation, zero mutexes) |
| **BTstack & Overlapped WinUSB I/O Thread** | `bt-host` / `hci-transport` | High priority; lock-free `rtrb` byte ring into `OverlappedBulkTxRing` (`VirtualLock` slabs, direct `WinUsb_WritePipe` `hEvent \| 1`) + `Number_Of_Completed_Packets` ACL RTT tracking | Zero-alloc pre-allocated overlapped descriptor ring; immediate `WinUsb_AbortPipe` / `WinUsb_ResetPipe` stall & surprise-removal handling |
| **Privileged Driver Broker Service** | `bluecaster-driver` (`BlueCasterDriverBroker`) | `NT AUTHORITY\LocalSystem` SCM service (minimal binary: zero codecs, zero BTstack, zero network stack) | Serialized local-only SDDL named pipe (`5`-verb typed RPC allowlist, server-derived `%ProgramData%` paths, installer SID binding in `broker_allowed_sid.txt`, per-command `authorize_command`, and live PnP/policy verification) enabling **Medium-Integrity (`RunLevel Limited`) `bluecaster-core.exe`** |
| **Tray UI & AutoSwitch Thread** | `bluecaster-core-exe` | Standard interactive thread (Windows message pump, `PowerEvent`, `WM_ENDSESSION`, `NativeBtWatcher`, tray flyout) | Never touches real-time audio path; communicates via channels/atomics |
| **HID Stuck-Input Watchdog** | `win-sys::hid_guard` (child process) | Idle wait on parent process handle (`WaitForMultipleObjects`) | Releases any held BLE mouse/keyboard keys/buttons if `bluecaster-core.exe` crashes |

---

## 4. `AutoSwitchMachine` & `DriverJournal` Lifecycle State Machines

```mermaid
stateDiagram-v2
    state "Standby (Native Windows BTHUSB)" as Standby
    state "Pre-Takeover Burst Shield (SMTC Pause)" as Shield
    state "WAL: PREPARED (Flushed Before DiInstallDevice)" as Prepared
    state "WAL: COMMITTED (Active on winusb.inf)" as Committed
    state "Streaming (A2DP + AVRCP AbsVol + BLE HOGP)" as Streaming
    state "WAL: RESTORING (PnP Restore + Quarantine)" as Restoring
    state "WAL: RESTORED (Native BTHUSB Verified)" as Restored

    [*] --> Standby
    Standby --> Shield : Explicit tray Connect OR\nsustained PC audio (>=250 ms, >-66 dBFS)\nwith target device arrival
    Shield --> Prepared : Write & flush DriverRecord + optional AdapterPin\n(Fails closed on corrupt journal)
    Prepared --> Committed : DiInstallDevice(winusb.inf) OK\n(Unverified controllers blocked fail-closed)
    Prepared --> Restoring : Takeover error / abort
    Committed --> Streaming : HCI Ready + AVDTP START + Dynamic Virtual Endpoint
    Committed --> Restoring : 12 s connect timeout / cancel
    Streaming --> Restoring : Headphone disconnect / tray Disconnect /\nSleep (PowerEvent::Suspend) / Exit / WM_ENDSESSION
    Restoring --> Restored : Native INF + LowerFilters verified OK\n(Hidden virtual endpoint restored)
    Restored --> Standby : Post-restore settle guard + profile quarantine
```

---

## 5. Controller HAL, Fail-Closed Policy & Single-Radio BLE Coexistence

1. **3-Tier Fail-Closed Policy (`win_sys::controller_policy`):** Classifies every USB `VID:PID` into `SupportLevel::Verified` (`ValidationBasis::MaintainerHardwareTested` for Intel AX200 `8087:0029`, `ValidationBasis::UpstreamDriverPath` for other upstream-supported Intel/Realtek/OEM IDs), `Experimental` (refused by default), or `Unknown` (strictly refused). See **[docs/hardware-validation-matrix.md](hardware-validation-matrix.md)**.
2. **Dynamic INF Resolution & Optional Per-Machine Pin (`config/adapter_pin.json`):** By default restores the exact pre-takeover `DriverRecord` snapshotted into `DriverJournal`. Power users can optionally lock a specific built-in adapter to a pinned INF/version/filter via a local `.gitignore`d `config/adapter_pin.json` (template: `config/adapter_pin.example.json`).
3. **Single-Radio BLE HID Coexistence:** Imports Windows BLE LTK/IRK bonds over the memory-only secret pipe (`win_sys::secret_pipe`), connects paired BLE HID peripherals (e.g., Logitech MX Master 3) inside BTstack, paces Classic ACL buffer credits (`4 x 1021 B` on AX200) against BLE connection events, and persists Adaptive Frequency Hopping exclusions (`afh_warm_seed.json`) to avoid active 2.4 GHz Wi-Fi channels.
4. **Anti-Phone-Hijack & Burst Protection:** Silent background Bluetooth probes while the PC is quiet never trigger WinUSB takeover. Active-PC handovers pause playing media via Windows SMTC (`TryPauseAsync`, idempotent pause-only) before native Windows Bluetooth can blast audio, sync volume natively via AVRCP Absolute Volume <-> `IAudioEndpointVolume` (preserving the native Windows top-left Volume OSD), and quarantine post-`Disconnect` native reconnect probes so 1-device phones never cut out.
