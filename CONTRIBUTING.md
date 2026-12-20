# Contributing to BlueCaster for Windows (`bluecaster-windows`)

Thank you for your interest in contributing to **BlueCaster for Windows** (`alexmyc/bluecaster-windows`), a lean systems-hardened Windows fork of [BlueCaster](https://github.com/SeiyaFunaokaJP/BlueCaster).

## Prerequisites

- **OS:** Windows 10 (1903+) or Windows 11 (`x64`)
- **CPU:** `x86-64-v3` compatible processor (Intel 4th-Gen Haswell+ or AMD Ryzen Zen 1+)
- **Toolchain:** Rust (`rust-toolchain.toml`), Visual Studio 2022+ with the C++ Desktop Workload (`MSVC`), Git, Windows PowerShell 5.1+

## Building & Verification

```powershell
git clone --recursive https://github.com/alexmyc/bluecaster-windows.git
cd bluecaster-windows

# 1. Check formatting and Clippy lints (warnings denied, raw std::fs::write banned in production)
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings

# 2. Run all non-destructive workspace unit, protocol & security tests (zero driver changes)
.\scripts\build.ps1 -Test

# 3. Smoke-test pure-Rust fuzz harnesses
cargo check --manifest-path fuzz/Cargo.toml
cargo test --manifest-path fuzz/Cargo.toml

# 4. Build portable x86-64-v3 + Control Flow Guard release binaries
.\scripts\build.ps1 -Release

# 5. Run non-destructive codec & pipeline telemetry benchmark
.\target\release\bluecaster-core.exe --benchmark-json
```

## Security, Privacy & Safety Standards

- **Zero Personal Artifacts:** Never commit `config/ldac_config.json`, `config/adapter_pin.json`, `data/`, logs, `.pklg` captures, or personal MAC addresses / PnP bus IDs.
- **No Unaudited `unsafe`:** Keep `#![forbid(unsafe_code)]` intact across all logic crates; isolate any required Win32/C FFI inside `win-sys` or `*-sys` with explicit `// SAFETY:` comments (`unsafe_op_in_unsafe_fn = "deny"` and `clippy::undocumented_unsafe_blocks = "deny"`).
- **Crash-Safe Persistence:** Always use `win_sys::fs::write_atomic` / `write_atomic_str` for production state files (`clippy.toml` disallows raw `std::fs::write`).
- **Fail-Safe Driver Transitions:** Any change touching SetupAPI / `DiInstallDevice` must preserve the strict fail-closed 4-state Write-Ahead Log (`win_sys::driver_journal::DriverJournal`) and 3-tier fail-closed `SupportLevel` policy.
- **License Hygiene:** Do not introduce `GPL` or `AGPL` dependencies (incompatible with `fdk-aac`).
- **Vulnerability Reports:** Follow [SECURITY.md](SECURITY.md) — never disclose security issues in public PRs or issues.

## License

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this repository is dual-licensed under **Apache-2.0 OR MIT** (see [LICENSE](LICENSE) and [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)), without any additional terms or conditions.
