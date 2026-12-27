//! Startup CPU capability preflight for `x86-64-v3` binaries (AVX2, FMA, BMI2).
//!
//! Invoked at the very beginning of `main()` so unsupported older x86-64 CPUs
//! receive a clear human-readable error message and exit cleanly instead of
//! terminating with `0xC000001D` (`STATUS_ILLEGAL_INSTRUCTION`).

use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
use windows::core::PCWSTR;

/// Result of inspecting the host CPU against the `x86-64-v3` ISA baseline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpuSupport {
    pub avx2: bool,
    pub fma: bool,
    pub bmi2: bool,
}

impl CpuSupport {
    pub fn supported(&self) -> bool {
        self.avx2 && self.fma && self.bmi2
    }

    pub fn missing_features(&self) -> Vec<&'static str> {
        let mut missing = Vec::new();
        if !self.avx2 {
            missing.push("AVX2");
        }
        if !self.fma {
            missing.push("FMA");
        }
        if !self.bmi2 {
            missing.push("BMI2");
        }
        missing
    }

    pub fn error_message(&self) -> String {
        format!(
            "BlueCaster Hi-Fi requires an x86-64-v3 compatible CPU (Intel 4th Gen Core / Haswell or newer, or AMD Ryzen / Zen 1 or newer).\n\nMissing CPU instruction sets: {}.\n\nTo run on older CPUs, build from source without AVX2.",
            self.missing_features().join(", ")
        )
    }
}

/// Probes host CPU features via CPUID without executing AVX2 instructions.
#[inline(never)]
pub fn detect_x86_64_v3() -> CpuSupport {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        CpuSupport {
            avx2: std::arch::is_x86_feature_detected!("avx2"),
            fma: std::arch::is_x86_feature_detected!("fma"),
            bmi2: std::arch::is_x86_feature_detected!("bmi2"),
        }
    }
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
    {
        CpuSupport { avx2: true, fma: true, bmi2: true }
    }
}

/// Checks `x86-64-v3` support at process startup. Returns `Ok(())` on supported
/// CPUs, or displays an error (`MessageBoxW` when `gui_dialog == true` plus
/// stderr) and returns `Err(message)` so `main()` can exit cleanly.
#[inline(never)]
pub fn check_x86_64_v3_or_report(gui_dialog: bool) -> Result<(), String> {
    let support = detect_x86_64_v3();
    if support.supported() {
        return Ok(());
    }
    let msg = support.error_message();
    eprintln!("ERROR: {msg}");
    if gui_dialog {
        let title: Vec<u16> = "BlueCaster Hi-Fi — Unsupported CPU\0".encode_utf16().collect();
        let body: Vec<u16> = msg.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: both pointers are valid NUL-terminated UTF-16 strings alive for the call.
        let _ = unsafe { MessageBoxW(None, PCWSTR(body.as_ptr()), PCWSTR(title.as_ptr()), MB_OK | MB_ICONERROR) };
    }
    Err(msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_support_formats_missing_features_cleanly() {
        let ok = CpuSupport { avx2: true, fma: true, bmi2: true };
        assert!(ok.supported());
        assert!(ok.missing_features().is_empty());

        let old = CpuSupport { avx2: false, fma: false, bmi2: true };
        assert!(!old.supported());
        assert_eq!(old.missing_features(), vec!["AVX2", "FMA"]);
        let msg = old.error_message();
        assert!(msg.contains("x86-64-v3") && msg.contains("AVX2, FMA"));
    }

    #[test]
    fn host_cpu_check_runs_cleanly() {
        let s = detect_x86_64_v3();
        assert!(s.supported(), "test machine should satisfy x86-64-v3: {s:?}");
    }
}
