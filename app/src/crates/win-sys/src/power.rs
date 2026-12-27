//! Sleep, resume, and OS session-shutdown / console-close notifications.
//!
//! - [`PowerNotifier`] subscribes via `PowerRegisterSuspendResumeNotification`
//!   (`DEVICE_NOTIFY_CALLBACK`) so callers can cleanly restore native `BTHUSB`
//!   before sleep/hibernate and re-verify state on wake.
//! - [`SessionShutdownNotifier`] runs a hidden top-level `WS_OVERLAPPED` window
//!   (receiving `WM_QUERYENDSESSION` / `WM_ENDSESSION`, which `HWND_MESSAGE`
//!   windows do not receive) plus `SetConsoleCtrlHandler` (`CTRL_C_EVENT`,
//!   `CTRL_CLOSE_EVENT`, `CTRL_LOGOFF_EVENT`, `CTRL_SHUTDOWN_EVENT`) so graceful
//!   OS shutdown, user logoff, or console termination triggers a synchronous
//!   native Bluetooth driver restore before the process exits.

use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread::JoinHandle;

use windows::Win32::Foundation::{ERROR_SUCCESS, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Console::{
    CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT, SetConsoleCtrlHandler,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{
    DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, HPOWERNOTIFY, PowerRegisterSuspendResumeNotification,
    PowerUnregisterSuspendResumeNotification,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DEVICE_NOTIFY_CALLBACK, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA,
    GetMessageW, GetWindowLongPtrW, MSG, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND, PostMessageW,
    PostQuitMessage, RegisterClassW, SetWindowLongPtrW, TranslateMessage, WM_CLOSE, WM_DESTROY, WM_ENDSESSION,
    WM_QUERYENDSESSION, WNDCLASSW, WS_EX_TOOLWINDOW, WS_OVERLAPPED,
};
use windows::core::{BOOL, PCWSTR, w};

/// A change of the PC's power state
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerEvent {
    /// The PC is about to sleep or hibernate
    Suspend,
    /// The PC woke up. Windows sends two notifications for one resume
    /// (PBT_APMRESUMEAUTOMATIC, and PBT_APMRESUMESUSPEND when a user is
    /// present); both arrive as `Resume`, and the caller keeps only the
    /// first, as v1 does.
    Resume,
}

/// Reason a graceful process/session shutdown notification fired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownReason {
    /// Windows is logging off or shutting down (`WM_ENDSESSION`).
    EndSession,
    /// Console received `Ctrl+C`, close, logoff, or shutdown control event.
    ConsoleCtrl(u32),
}

type Callback = Box<dyn Fn(PowerEvent) + Send + Sync + 'static>;

/// A registration for sleep / resume notifications; unregisters on drop
pub struct PowerNotifier {
    handle: *mut c_void,
    // Boxed twice so the context pointer handed to Windows stays the same
    // wherever the PowerNotifier moves. Freed only after unregistering.
    callback: *mut Callback,
}

// SAFETY: the registration handle is process-wide (not tied to a thread)
// and may be unregistered from any thread; the callback it points to is
// Send + Sync.
unsafe impl Send for PowerNotifier {}
// SAFETY: PowerNotifier has no methods taking &self that touch its fields.
unsafe impl Sync for PowerNotifier {}

impl PowerNotifier {
    /// Registers `callback`. It runs on a thread of Windows' power manager,
    /// so it should return quickly (set a flag, send on a channel).
    pub fn new(callback: impl Fn(PowerEvent) + Send + Sync + 'static) -> windows::core::Result<PowerNotifier> {
        let callback: *mut Callback = Box::into_raw(Box::new(Box::new(callback)));
        let params = DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS { Callback: Some(on_power_event), Context: callback.cast() };
        let mut handle: *mut c_void = std::ptr::null_mut();
        // SAFETY: with DEVICE_NOTIFY_CALLBACK the recipient is a pointer to
        // the subscribe parameters, valid for the call; the context stays
        // valid until Drop has unregistered.
        let err = unsafe {
            PowerRegisterSuspendResumeNotification(
                DEVICE_NOTIFY_CALLBACK,
                HANDLE(std::ptr::from_ref(&params).cast_mut().cast()),
                &mut handle,
            )
        };
        if err != ERROR_SUCCESS {
            tracing::debug!("power: PowerRegisterSuspendResumeNotification failed (error {})", err.0);
            // SAFETY: registration failed, so Windows holds no copy of the
            // pointer; it came from Box::into_raw above.
            drop(unsafe { Box::from_raw(callback) });
            return Err(err.into());
        }
        tracing::debug!("power: sleep / resume notifications registered");
        Ok(PowerNotifier { handle, callback })
    }
}

impl Drop for PowerNotifier {
    fn drop(&mut self) {
        // SAFETY: `handle` came from a successful registration and is
        // unregistered only here.
        let err = unsafe { PowerUnregisterSuspendResumeNotification(HPOWERNOTIFY(self.handle as isize)) };
        if err != ERROR_SUCCESS {
            // A callback might still come: leak the closure rather than
            // free memory Windows may call into
            tracing::warn!("power: unregistering sleep / resume notifications failed ({err:?})");
            return;
        }
        tracing::debug!("power: sleep / resume notifications unregistered");
        // SAFETY: unregistered, so Windows no longer calls with this
        // context (the unregister call waits for a running callback, which
        // v1 relied on as well); the pointer came from Box::into_raw.
        drop(unsafe { Box::from_raw(self.callback) });
    }
}

unsafe extern "system" fn on_power_event(context: *const c_void, kind: u32, _setting: *const c_void) -> u32 {
    let event = match kind {
        PBT_APMSUSPEND => PowerEvent::Suspend,
        PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND => PowerEvent::Resume,
        _ => {
            tracing::debug!("power: notification 0x{kind:04X} ignored");
            return 0;
        }
    };
    tracing::debug!("power: notification 0x{kind:04X} -> {event:?}");
    // SAFETY: the context is the Callback box registered in
    // PowerNotifier::new, alive until it is unregistered.
    let callback = unsafe { &*context.cast::<Callback>() };
    // A panic must not unwind into Windows (it would abort the process)
    if catch_unwind(AssertUnwindSafe(|| callback(event))).is_err() {
        tracing::error!("power: the sleep / resume callback panicked");
    }
    0
}

// ---------------------------------------------------------------------------
// Session shutdown (WM_QUERYENDSESSION / WM_ENDSESSION) + console control
// ---------------------------------------------------------------------------

struct ShutdownShared {
    fired: AtomicBool,
    callback: Box<dyn Fn(ShutdownReason) + Send + Sync + 'static>,
}

impl ShutdownShared {
    fn fire_once(&self, reason: ShutdownReason) {
        if self.fired.swap(true, Ordering::SeqCst) {
            return;
        }
        tracing::info!("power: session shutdown triggered ({reason:?})");
        if catch_unwind(AssertUnwindSafe(|| (self.callback)(reason))).is_err() {
            tracing::error!("power: session shutdown callback panicked");
        }
    }
}

static CONSOLE_SHUTDOWN_SLOT: OnceLock<Mutex<Option<Arc<ShutdownShared>>>> = OnceLock::new();

fn console_slot() -> &'static Mutex<Option<Arc<ShutdownShared>>> {
    CONSOLE_SHUTDOWN_SLOT.get_or_init(|| Mutex::new(None))
}

unsafe extern "system" fn on_console_ctrl(ctrl_type: u32) -> BOOL {
    match ctrl_type {
        CTRL_C_EVENT | CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT => {
            let shared = console_slot().lock().ok().and_then(|g| g.clone());
            if let Some(shared) = shared {
                shared.fire_once(ShutdownReason::ConsoleCtrl(ctrl_type));
                return BOOL(1);
            }
            BOOL(0)
        }
        _ => BOOL(0),
    }
}

const SHUTDOWN_CLASS: PCWSTR = w!("BluetoothHiFiSessionShutdownClass");

unsafe extern "system" fn shutdown_wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_QUERYENDSESSION => {
            tracing::info!("power: WM_QUERYENDSESSION received — allowing shutdown after cleanup");
            LRESULT(1)
        }
        WM_ENDSESSION => {
            if wparam.0 != 0 {
                // SAFETY: GWLP_USERDATA stores the leaked Arc<ShutdownShared>
                // installed after CreateWindowExW and cleared in WM_DESTROY.
                let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const ShutdownShared;
                if !ptr.is_null() {
                    // SAFETY: `ptr` is non-null and valid until `WM_DESTROY` reclaims the `Arc`.
                    let shared = unsafe { &*ptr };
                    shared.fire_once(ShutdownReason::EndSession);
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            // SAFETY: `hwnd` is the live watcher window on this GUI thread.
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: clear GWLP_USERDATA before dropping the Arc reference held by the window.
            let prev = unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) } as *const ShutdownShared;
            if !prev.is_null() {
                // SAFETY: balances the single `Arc::into_raw` installed on window creation.
                drop(unsafe { Arc::from_raw(prev) });
            }
            // SAFETY: terminates this thread's Win32 message loop cleanly.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        // SAFETY: standard Win32 default window procedure fallback.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// Registers process-wide handlers for Windows session end (`WM_ENDSESSION` via
/// a hidden top-level `WS_OVERLAPPED` window) and console close/Ctrl+C/logoff
/// events (`SetConsoleCtrlHandler`).
///
/// The supplied callback runs at most once and synchronously so callers can
/// block until native `BTHUSB` is restored before Windows terminates the app.
pub struct SessionShutdownNotifier {
    hwnd_raw: usize,
    console_registered: bool,
    thread: Option<JoinHandle<()>>,
}

impl SessionShutdownNotifier {
    pub fn new(callback: impl Fn(ShutdownReason) + Send + Sync + 'static) -> std::io::Result<Self> {
        let shared = Arc::new(ShutdownShared { fired: AtomicBool::new(false), callback: Box::new(callback) });

        let mut console_registered = false;
        if let Ok(mut guard) = console_slot().lock() {
            *guard = Some(Arc::clone(&shared));
            // SAFETY: `on_console_ctrl` is a valid extern "system" handler
            // that accesses only the global Mutex-guarded Arc.
            if unsafe { SetConsoleCtrlHandler(Some(on_console_ctrl), true) }.is_ok() {
                console_registered = true;
            }
        }

        let (ready_tx, ready_rx) = mpsc::channel::<Result<usize, String>>();
        let thread_shared = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("session-shutdown-watch".into())
            .spawn(move || {
                // SAFETY: Win32 window registration and message loop live
                // entirely on this dedicated thread.
                let hinstance: HINSTANCE = unsafe { GetModuleHandleW(None) }.map(HINSTANCE::from).unwrap_or_default();
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(shutdown_wnd_proc),
                    hInstance: hinstance,
                    lpszClassName: SHUTDOWN_CLASS,
                    ..Default::default()
                };
                // SAFETY: `wc` is a valid initialized `WNDCLASSW` with static class name.
                let _ = unsafe { RegisterClassW(&wc) };

                // Must be a top-level WS_OVERLAPPED window (NOT HWND_MESSAGE)
                // so Windows delivers WM_QUERYENDSESSION and WM_ENDSESSION.
                // SAFETY: `SHUTDOWN_CLASS` is registered above on this thread.
                let hwnd = match unsafe {
                    CreateWindowExW(
                        WS_EX_TOOLWINDOW,
                        SHUTDOWN_CLASS,
                        w!("BlueCaster Hi-Fi Session Watcher"),
                        WS_OVERLAPPED,
                        0,
                        0,
                        0,
                        0,
                        None,
                        None,
                        Some(hinstance),
                        None,
                    )
                } {
                    Ok(h) => h,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e.to_string()));
                        return;
                    }
                };

                let raw_shared = Arc::into_raw(thread_shared) as isize;
                // SAFETY: `hwnd` is valid; `raw_shared` is reclaimed once in `WM_DESTROY`.
                unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, raw_shared) };
                let _ = ready_tx.send(Ok(hwnd.0 as usize));

                let mut msg = MSG::default();
                // SAFETY: standard Win32 message pump for this thread's hidden window.
                while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
                    // SAFETY: `msg` was populated by `GetMessageW`.
                    let _ = unsafe { TranslateMessage(&msg) };
                    // SAFETY: `msg` was populated by `GetMessageW`.
                    unsafe { DispatchMessageW(&msg) };
                }
            })
            .map_err(std::io::Error::other)?;

        let hwnd_raw = match ready_rx.recv() {
            Ok(Ok(raw)) => raw,
            Ok(Err(e)) => {
                if console_registered {
                    // SAFETY: balances the successful `SetConsoleCtrlHandler(..., true)`.
                    let _ = unsafe { SetConsoleCtrlHandler(Some(on_console_ctrl), false) };
                }
                if let Ok(mut guard) = console_slot().lock() {
                    *guard = None;
                }
                let _ = thread.join();
                return Err(std::io::Error::other(e));
            }
            Err(_) => {
                if console_registered {
                    // SAFETY: balances the successful `SetConsoleCtrlHandler(..., true)`.
                    let _ = unsafe { SetConsoleCtrlHandler(Some(on_console_ctrl), false) };
                }
                if let Ok(mut guard) = console_slot().lock() {
                    *guard = None;
                }
                let _ = thread.join();
                return Err(std::io::Error::other("session shutdown watcher exited early"));
            }
        };

        tracing::debug!("power: WM_ENDSESSION + console shutdown watcher registered");
        Ok(SessionShutdownNotifier { hwnd_raw, console_registered, thread: Some(thread) })
    }
}

impl Drop for SessionShutdownNotifier {
    fn drop(&mut self) {
        if self.console_registered {
            // SAFETY: balances the successful `SetConsoleCtrlHandler(..., true)`.
            let _ = unsafe { SetConsoleCtrlHandler(Some(on_console_ctrl), false) };
        }
        if let Ok(mut guard) = console_slot().lock() {
            *guard = None;
        }
        if self.hwnd_raw != 0 {
            let hwnd = HWND(self.hwnd_raw as *mut c_void);
            // SAFETY: posting `WM_CLOSE` asynchronously to our watcher window is thread-safe.
            let _ = unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registers_and_unregisters() {
        let notifier = PowerNotifier::new(|_| {}).expect("register");
        // Moving it must not invalidate the registered context
        let moved = std::thread::spawn(move || notifier).join().unwrap();
        drop(moved);
    }

    #[test]
    fn session_shutdown_watcher_starts_and_stops_cleanly() {
        let watcher = SessionShutdownNotifier::new(|_| {}).expect("register shutdown watcher");
        drop(watcher);
    }
}
