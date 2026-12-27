//! The process's power throttling (Windows' quality of service).
//!
//! Windows decides how fast each process may run. A process it takes for
//! background work gets a low quality of service: on a CPU with performance
//! and efficiency cores, its normal-priority threads then wait for a core
//! although the PC is idle. The Windows service is such a process (session
//! 0, no window): on a Core i9-13900K its USB completion callbacks and
//! reader threads waited 50 to 130 ms at a time, the controller ran out of
//! audio, and 1 to 5 % of the LDAC packets were dropped as stale. The same
//! core in the user's session ran without a single drop.
//!
//! [`run_at_full_speed`] tells Windows not to throttle this process
//! (ProcessPowerThrottling with the control bits set and the state bits
//! clear), which also keeps the timer resolution it asks for.

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Power::{
    POWER_REQUEST_TYPE, PowerClearRequest, PowerCreateRequest, PowerRequestExecutionRequired,
    PowerRequestSystemRequired, PowerSetRequest,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetProcessInformation, POWER_REQUEST_CONTEXT_SIMPLE_STRING,
    PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
    PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling,
    REASON_CONTEXT, REASON_CONTEXT_0, SetProcessInformation,
};
use windows::core::PWSTR;

/// The throttling kinds this process opts out of
const CONTROL: u32 = PROCESS_POWER_THROTTLING_EXECUTION_SPEED | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION;

const STATE_SIZE: u32 = std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32;

/// Opts the calling process out of Windows' power throttling, for as long
/// as it runs. Windows 10 before 1709 does not know the call, and Windows
/// 10 does not know the timer bit: the execution speed alone is tried then.
pub fn run_at_full_speed() -> windows::core::Result<()> {
    set(CONTROL).or_else(|_| set(PROCESS_POWER_THROTTLING_EXECUTION_SPEED))
}

fn set(control: u32) -> windows::core::Result<()> {
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: control,
        StateMask: 0,
    };
    // SAFETY: `state` is a PROCESS_POWER_THROTTLING_STATE of STATE_SIZE
    // bytes that outlives the call; the pseudo handle needs no closing.
    unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            std::ptr::from_ref(&state).cast(),
            STATE_SIZE,
        )
    }
}

/// (control bits, state bits) as set for the calling process; (0, 0) while
/// Windows decides by itself
pub fn power_throttling() -> windows::core::Result<(u32, u32)> {
    let mut state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: 0,
        StateMask: 0,
    };
    // SAFETY: as in `set`; Windows writes at most STATE_SIZE bytes.
    unsafe {
        GetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            std::ptr::from_mut(&mut state).cast(),
            STATE_SIZE,
        )?;
    }
    Ok((state.ControlMask, state.StateMask))
}

/// RAII Windows power request held while actively streaming high-bitrate
/// BlueCaster Hi-Fi audio (`PowerRequestExecutionRequired`, falling back to
/// `PowerRequestSystemRequired`), preventing background USB/CPU idle
/// throttling during unattended listening and releasing automatically on drop.
pub struct StreamingPowerGuard {
    handle: HANDLE,
    request_type: POWER_REQUEST_TYPE,
}

// SAFETY: Windows kernel power request handles are process-wide and safe to
// release/close from any thread.
unsafe impl Send for StreamingPowerGuard {}

impl StreamingPowerGuard {
    pub fn acquire(reason: &str) -> Option<Self> {
        let mut wide: Vec<u16> = reason.encode_utf16().chain(Some(0)).collect();
        let ctx = REASON_CONTEXT {
            Version: 0, // POWER_REQUEST_CONTEXT_VERSION
            Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
            Reason: REASON_CONTEXT_0 { SimpleReasonString: PWSTR(wide.as_mut_ptr()) },
        };
        // SAFETY: `wide` outlives `PowerCreateRequest`; kernel copies the string.
        let handle = match unsafe { PowerCreateRequest(&ctx) } {
            Ok(h) => h,
            Err(e) => {
                tracing::debug!("power guard: PowerCreateRequest failed: {e}");
                return None;
            }
        };
        for req_type in [PowerRequestExecutionRequired, PowerRequestSystemRequired] {
            // SAFETY: `handle` is a live power request handle from PowerCreateRequest.
            if unsafe { PowerSetRequest(handle, req_type) }.is_ok() {
                tracing::info!("power guard: active ({req_type:?}) for stable high-bitrate audio streaming");
                return Some(Self { handle, request_type: req_type });
            }
        }
        // SAFETY: failed to set any request; close handle once.
        let _ = unsafe { CloseHandle(handle) };
        tracing::debug!("power guard: PowerSetRequest unavailable");
        None
    }
}

impl Drop for StreamingPowerGuard {
    fn drop(&mut self) {
        // SAFETY: balances the successful PowerSetRequest + PowerCreateRequest once.
        let _ = unsafe { PowerClearRequest(self.handle, self.request_type) };
        // SAFETY: `self.handle` is owned by `self` and closed once in Drop.
        let _ = unsafe { CloseHandle(self.handle) };
        tracing::debug!("power guard: released ({:?})", self.request_type);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_power_guard_acquires_and_releases_cleanly() {
        let guard = StreamingPowerGuard::acquire("BlueCaster Hi-Fi unit test");
        assert!(guard.is_some(), "Windows 10 should grant PowerRequestExecutionRequired/SystemRequired");
        drop(guard);
    }

    #[test]
    fn the_process_opts_out_and_windows_keeps_it() {
        run_at_full_speed().expect("ProcessPowerThrottling is set");
        match power_throttling() {
            Ok((control, state)) => {
                assert_ne!(
                    control & PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
                    0,
                    "the execution speed is under our control"
                );
                assert_eq!(state, 0, "nothing is throttled");
            }
            // Windows 10 (build < 22000) supports SetProcessInformation(ProcessPowerThrottling)
            // for ExecutionSpeed, but GetProcessInformation returns ERROR_INVALID_PARAMETER.
            Err(e)
                if crate::process::windows_build() < 22000
                    && e.code() == windows::core::HRESULT(0x8007_0057_u32 as i32) => {}
            Err(e) => panic!("ProcessPowerThrottling is read: {e:?}"),
        }
    }
}
