# Security Policy

## Supported Versions

Only the latest release on the `main` branch receives security fixes and hardening updates:

| Version | Supported |
|---|---|
| `3.1.x` (`main`) | Yes |
| `< 3.1.0` / upstream unpatched builds | No |

---

## Security Architecture Highlights

BlueCaster for Windows (`bluecaster-windows`) is engineered around defense-in-depth principles for user-mode USB Bluetooth audio on Windows 10 & 11:

- **Secure Boot & HVCI Intact:** Runs entirely in user mode over Microsoft's inbox, WHQL-signed `winusb.inf` driver — zero unsigned kernel drivers and zero test-signing flags.
- **Ring-3 Protocol Isolation:** Untrusted over-the-air Bluetooth traffic (HCI, L2CAP, SDP, AVDTP, AVRCP, ATT/GATT, BLE HID) is parsed in user mode instead of Ring 0, with **19 of 24** active workspace crates containing zero `unsafe` code (**16** enforced via `#![forbid(unsafe_code)]`) and MSVC Control Flow Guard (`/guard:cf`), 64-bit ASLR, and NX enabled across all Rust and C/C++ FFI translation units.
- **Strict Transactional Driver Recovery (`DriverJournal`):** A 4-state Write-Ahead Log (`PREPARED -> COMMITTED -> RESTORING -> RESTORED`) is flushed durably via `FlushFileBuffers` + `MoveFileExW(MOVEFILE_WRITE_THROUGH)` under `%ProgramData%\BlueCaster\` (resolved strictly via `SHGetKnownFolderPath(FOLDERID_ProgramData)`, never environment variables) *before* any `DiInstallDevice` call. Corrupted, unreadable, or already-dirty journals fail closed (refusing silent overwrite until reconciled) and require valid Bluetooth class/service metadata (or a recognized Bluetooth controller VID:PID) before `restore-dirty` touches PnP.
- **Locked-Down `SYSTEM` Boot Recovery & Mandatory Preflight:** `scripts/Install-AutoStart.ps1` deploys & ACL-locks `%ProgramFiles%\BlueCaster\bluecaster-driver.exe` (`Users: RX`), creates & ACL-locks `%ProgramData%\BlueCaster\` (`Users: R`, write restricted strictly to `SYSTEM` and `Administrators`), and registers + verifies the `AtStartup` `SYSTEM` task *before* creating interactive logon auto-start. `assign_winusb` enforces Boot Recovery installation as a mandatory preflight check (`--skip-recovery-check` to bypass), and `bluecaster-driver.exe` opens recovery logs/journals with `FILE_FLAG_OPEN_REPARSE_POINT` to refuse symlinks/junctions (`FILE_ATTRIBUTE_REPARSE_POINT`).
- **Zero-Plaintext Key Protection:** Classic link keys and BLE LTK/IRK bonds transfer exclusively over one-shot SDDL-restricted memory-only named pipes (`PIPE_REJECT_REMOTE_CLIENTS`, `nMaxInstances = 1`), are scrubbed via volatile zeroization, and rest encrypted under Windows DPAPI (`BCDPAPI1` + domain entropy, never `LOCAL_MACHINE`).
- **Fuzz Harnesses (CI Smoke-Tested + Scheduled Weekly Runs):** Pure-Rust `cargo-fuzz` targets (`fuzz/fuzz_targets/fuzz_avdtp_negotiation.rs` and `fuzz/fuzz_targets/fuzz_hid_descriptor.rs`) exercise untrusted AVDTP capability negotiation (`codec::caps`) and BLE HID report descriptors (`hid-input`), smoke-tested on every push/PR in `.github/workflows/ci.yml` and fuzzed weekly with libFuzzer + ASan in `.github/workflows/fuzz.yml`.

For full threat modeling, trust boundaries, and the Medium-Integrity de-elevation roadmap, see **[docs/security-model.md](docs/security-model.md)**.

---

## Reporting a Vulnerability

**Please do not report security vulnerabilities through public GitHub Issues.**

1. **Preferred Channel (GitHub Private Vulnerability Reporting):**
   Open a private security advisory at:
   <https://github.com/alexmyc/bluecaster-windows/security/advisories/new>
2. **What to Include:**
   - Affected component/file (`win-sys`, `bluecaster-driver.exe`, `codec::caps`, `hid-input`, `Install-AutoStart.ps1`, etc.)
   - Exact reproduction steps or proof-of-concept input (e.g., crafted AVDTP/HID byte sequence or privilege-escalation trace)
   - Windows version/build and impact assessment
3. **Response Targets:**
   - Acknowledgment within **72 hours**
   - Triage and remediation plan within **7 days**
   - Coordinated public disclosure once a verified fix is published on `main`

### In-Scope Security Findings
- Local Privilege Escalation (LPE) in `Install-AutoStart.ps1`, `bluecaster-driver.exe`, named pipe SDDL/DACL handling, or file-system path handling
- Memory safety bugs, panics, or denial-of-service in OTA Bluetooth protocol/descriptor parsing (`codec::caps`, `hid-input`, `bt-host`, `btstack-sys`)
- Exposure of Bluetooth link keys, BLE LTKs/IRKs, or DPAPI blobs
- `DriverJournal` rollback bypasses or controller fail-closed policy bypasses

### Out-of-Scope
- Vulnerabilities already requiring full local `Administrator` or `SYSTEM` privileges prior to exploitation
- Physical USB device attacks or radio-layer jamming
- Upstream patent/licensing inquiries (see [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md))
