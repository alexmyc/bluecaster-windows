# Hardware & OS Validation Matrix — BlueCaster for Windows (BlueCaster Hi-Fi)

This document strictly distinguishes OS builds, controllers, and audio devices **physically tested by this fork's maintainer** from platforms and adapters that rely on **upstream BlueCaster driver/firmware loader paths (hardware-untested in this fork)**.

All controller policy rules below are enforced in code by `win_sys::controller_policy::classify_vid_pid()` (`SupportLevel` + `ValidationBasis`).

---

## 0. Operating System Validation Status

> **Windows 10 (Build 19045): Maintainer Hardware-Tested | Windows 11: Architecturally Compatible (Pending Maintainer Hardware Run)**

| Operating System | Architecture | Status | Verification Evidence |
|---|---|---|---|
| **Windows 10 (Build 19045 / 22H2)** | `x64` (`x86-64-v3`) | **Maintainer Hardware-Tested** | End-to-end daily-use validation: reboot-free `BTHUSB <-> winusb.inf`, `LDAC 990` / `AAC VBR 5` / `SBC-XQ`, simultaneous BLE HOGP mouse, dynamic `CABLE In 16ch` endpoint, AVRCP Volume OSD, SMTC auto-pause, sleep/crash rollback |
| **Windows 11 (`22H2` / `23H2` / `24H2`)** | `x64` (`x86-64-v3`) | **Architecturally Compatible (Pending Maintainer Hardware Run)** | Uses identical documented Win32 SetupAPI, WinUSB, WASAPI `IAudioClient` / `IPolicyConfig`, WinRT SMTC, and Task Scheduler APIs; compiled and unit-tested on GitHub Actions `windows-latest`, pending physical hardware sign-off |

---

## 1. USB Bluetooth Controllers

### Maintainer Hardware-Tested (`ValidationBasis::MaintainerHardwareTested`)

| Controller | USB VID:PID | Driver Takeover (`BTHUSB <-> winusb.inf`) | Firmware Warm-Boot Reuse | A2DP (`LDAC 990` / `AAC VBR 5` / `SBC-XQ`) | Simultaneous BLE HOGP Mouse | Sleep / Crash WAL Rollback |
|---|---|---|---|---|---|---|
| **Intel Wi-Fi 6 AX200 Bluetooth** | `8087:0029` | **Tested — Pass** (reboot-free round-trip + USB port reset fallback) | **Tested — Pass** (`AlreadyRunning` warm handover) | **Tested — Pass** (zero-drop steady streaming) | **Tested — Pass** (Logitech MX Master 3 simultaneous pointer + scroll) | **Tested — Pass** (`DriverJournal` 4-state WAL + `Restore-BluetoothAdapter.ps1`) |

### Tier 1 — Upstream Driver/Loader Path (`ValidationBasis::UpstreamDriverPath` — Hardware-Untested, Explicit Opt-In Required)

Although upstream BlueCaster includes WinUSB + firmware loader paths for these controllers, **they have NOT been physically verified on hardware by this fork's maintainer**. Under `TakeoverPolicy::fail_closed()`, **only `MaintainerHardwareTested` (`Intel AX200 8087:0029`) is allowed without opt-in**; all `UpstreamDriverPath` adapters below are **refused by default** until the operator explicitly passes the interactive CLI flag `--allow-untested` (workspace `ldac_config.json` bypass flags are ignored whenever running elevated or in `--ldac-auto` mode) with a backup mouse/touchpad ready and `scripts\Restore-BluetoothAdapter.ps1` handy:

| Family | USB VID:PIDs | Upstream Loader Basis | Fork Maintainer Hardware Test Status |
|---|---|---|---|
| **Intel Wireless Bluetooth (Other PIDs)** | `8087:0025`, `0026` (AX201), `0032` (AX210), `0033` (AX211), `0036` (BE200), `07DC`, `0A2A`, `0A2B`, `0AAA` | Upstream Intel USB bootloader & warm-boot handler | **Hardware-Untested in this fork** |
| **Realtek USB Bluetooth** | `0BDA:8771`, `A728`, `A729`, `2550`, `876E`, `877C` (RTL8761BU); `B82C`..`B033` (RTL8822BU); `C821`..`C851` (RTL8821CU); `C82C` (RTL8822CU); `D723`/`B010`/`B011` (RTL8723DU); `C852` (RTL8852AU); `B85B`..`B85D` (RTL8852BU/BE); `C85A`..`C803` (RTL8852CU); `B851`..`B85E` (RTL8851BU) | Upstream Realtek firmware downloader / driver-store firmware loader | **Hardware-Untested in this fork** |
| **OEM Realtek / Broadcom / CSR / MediaTek Dongles** | TP-Link UB500 (`2357:0604`), UB600 (`37AD:0600`), ASUS USB-BT500 (`0B05:190E`), CSR8510 (`0A12:0001`), ASUS USB-BT400 (`0B05:17CB`), MediaTek MT7921 (`13D3:3606`), MT7925 (`0E8D:7925`) | Upstream OEM VID:PID loader mapping | **Hardware-Untested in this fork** |

### Tier 2 — Experimental (`SupportLevel::Experimental` — Refused by Default)

Blocked under default fail-closed policy unless the operator explicitly passes the interactive CLI flag `--allow-experimental` (or `--force-unsupported`); workspace `ldac_config.json` bypass booleans are ignored whenever running elevated or in `--ldac-auto` mode:

- **Qualcomm** (`0CF3:*`) — ROME / WCN / AR30xx Windows WinUSB loader is experimental
- **Unlisted Intel / Realtek / MediaTek / Broadcom / CSR PIDs** — bootloader or native restore quirks unverified
- **Barrot** (`33FA:0001`, `0010`, `0012`), **Marvell AVASTAR** (`1286:2044`..`204E`), **Actions ATS2851** (`10D7:B012`)

### Tier 3 — Unknown / Unsupported (`SupportLevel::Unknown` — Strictly Refused)

Any unrecognized USB `VID:PID` is refused by default to avoid stranding native Windows Bluetooth (`--force-unsupported` required to override).

---

## 2. Maintainer Hardware-Tested Audio & HID Peripherals

All devices below were physically tested on **Windows 10 Build 19045 (`x64`) + Intel AX200 (`8087:0029`)**:

| Device | Link / Profile | Tested Codecs & Features | Status |
|---|---|---|---|
| **Technics EAH-AZ80** | Classic A2DP + AVRCP AbsVol | `LDAC 990` (24-bit/48 kHz, `2-DH5` EDR 2 Mbps sink), `AAC VBR 5` (20 kHz BW), `SBC-XQ`, anti-phone-hijack & post-disconnect quarantine | **Tested — Pass** |
| **Sony WH-1000XM4** | Classic A2DP + AVRCP AbsVol | `LDAC 990` (24-bit/48 kHz), `AAC VBR 5`, `SBC-XQ`, native top-left Volume OSD sync | **Tested — Pass** |
| **Marshall Emberton II** | Classic A2DP + AVRCP AbsVol | `SBC-XQ` (Dual Channel bitpool 43, ~552 kbps, `125 pkt/s` MTU-aligned), zero-blast handover, hardware volume sync | **Tested — Pass** |
| **Logitech MX Master 3** | BLE HOGP (`ATT` / `GATT` HID) | Simultaneous pointer, buttons, and wheel alongside active A2DP audio on single Intel AX200 | **Tested — Pass** |

---

## 3. Contributing Hardware Verification Reports

If you test an **Upstream Driver/Loader Path** adapter on physical hardware, please open a GitHub issue on <https://github.com/alexmyc/bluecaster-windows> including:

1. USB `VID:PID` and Windows OS version/build (`bluecaster-core.exe --benchmark-json --no-logs`)
2. Confirming reboot-free `BTHUSB -> winusb.inf -> BTHUSB` round-trip via `scripts\Restore-BluetoothAdapter.ps1 -VerifyOnly`
3. Confirmed codecs (`LDAC 990` / `AAC VBR 5` / `SBC-XQ`) and whether simultaneous BLE HID coexistence was tested
