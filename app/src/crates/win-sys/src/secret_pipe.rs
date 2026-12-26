//! One-shot, memory-only Windows Named Pipe transport for secret material
//! (such as Bluetooth Classic link keys, BLE LTKs/IRKs, and helper JSON output).
//!
//! Unlike temporary files in `%TEMP%` or `data\pairing\`, bytes handed over a
//! named pipe stay strictly in kernel memory, never touch NTFS, and enforce a
//! protected DACL (`D:P(A;;GA;;;{user_sid})(A;;GA;;;SY)(A;;GA;;;BA)`) with
//! `PIPE_REJECT_REMOTE_CLIENTS` and `max_instances = 1`. This works both when
//! already elevated and across `ShellExecuteExW("runas")` UAC elevation.

use std::ffi::c_void;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::{
    CloseHandle, ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE, HANDLE, HLOCAL, LocalFree,
};
use windows::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_NONE, FlushFileBuffers, OPEN_EXISTING, PIPE_ACCESS_INBOUND, PIPE_ACCESS_OUTBOUND, ReadFile,
    SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, WriteFile,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
    PIPE_TYPE_BYTE, PIPE_WAIT, WaitNamedPipeW,
};
use windows::core::PCWSTR;

static PIPE_SEQ: AtomicU64 = AtomicU64::new(1);

const PIPE_BUF_SIZE: u32 = 64 * 1024;
/// Maximum payload accepted over a secret pipe (4 MiB).
const MAX_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;

/// Overwrites `buf` with zeroes using volatile writes so the compiler does not
/// elide scrubbing of secret key material.
pub fn zeroize_bytes(buf: &mut [u8]) {
    if buf.is_empty() {
        return;
    }
    // SAFETY: `buf` is a valid mutable slice; writing zeroes across its full length is safe.
    unsafe {
        std::ptr::write_volatile(buf.as_mut_ptr(), 0);
        for b in buf.iter_mut() {
            std::ptr::write_volatile(b, 0);
        }
    }
    std::sync::atomic::compiler_fence(Ordering::SeqCst);
}

fn wide_str(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn unique_pipe_name(tag: &str) -> String {
    let pid = std::process::id();
    let seq = PIPE_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0u128, |d| d.as_nanos());
    // Mix wall-clock entropy with PID + sequence to prevent pipe squatting.
    let mix = (nanos as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ seq.rotate_left(17) ^ u64::from(pid);
    format!(r"\\.\pipe\BluetoothHiFi-{tag}-{pid}-{mix:016x}")
}

/// Validates that a CLI-supplied pipe name strictly targets our local named-pipe namespace.
pub fn is_valid_pipe_name(name: &str) -> bool {
    name.starts_with(r"\\.\pipe\BluetoothHiFi-")
        && name.len() <= 160
        && name[r"\\.\pipe\".len()..].chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Owned Win32 `HANDLE` closed on drop; `Send` so a dedicated server thread can own it.
struct OwnedPipeHandle(HANDLE);
// SAFETY: Named pipe handles are process-wide kernel handles and may be moved between threads.
unsafe impl Send for OwnedPipeHandle {}
impl Drop for OwnedPipeHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: handle owned exclusively by this wrapper.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

fn create_protected_pipe(name: &str, outbound: bool) -> io::Result<OwnedPipeHandle> {
    let sid = crate::pipe::current_user_sid()?;
    // Protected DACL: current user, SYSTEM, and Built-in Administrators (for UAC across admin accounts).
    let sddl = wide_str(&format!("D:P(A;;GA;;;{sid})(A;;GA;;;SY)(A;;GA;;;BA)"));
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `sddl` is NUL-terminated; `sd` receives a LocalAlloc'd descriptor freed below.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(PCWSTR(sddl.as_ptr()), SDDL_REVISION_1, &mut sd, None)
    }
    .map_err(io::Error::other)?;
    let attrs = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: false.into(),
    };
    let wide_name = wide_str(name);
    let open_mode = if outbound { PIPE_ACCESS_OUTBOUND } else { PIPE_ACCESS_INBOUND };
    let pipe_mode = PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
    // SAFETY: `wide_name` is NUL-terminated and `attrs` holds a valid security descriptor for the call.
    let handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(wide_name.as_ptr()),
            open_mode,
            pipe_mode,
            1,
            PIPE_BUF_SIZE,
            PIPE_BUF_SIZE,
            5_000,
            Some(&attrs),
        )
    };
    // SAFETY: `sd` was allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
    unsafe { LocalFree(Some(HLOCAL(sd.0))) };
    if handle.is_invalid() {
        return Err(io::Error::last_os_error());
    }
    Ok(OwnedPipeHandle(handle))
}

fn connect_client(h: HANDLE) -> io::Result<()> {
    // SAFETY: `h` is a valid synchronous server pipe handle.
    match unsafe { ConnectNamedPipe(h, None) } {
        Ok(()) => Ok(()),
        Err(e) if crate::usb_adapters::win32_code(&e) == ERROR_PIPE_CONNECTED.0 => Ok(()),
        Err(e) => Err(io::Error::other(e)),
    }
}

fn write_all_handle(h: HANDLE, data: &[u8]) -> io::Result<()> {
    let mut offset = 0;
    while offset < data.len() {
        let mut written = 0u32;
        // SAFETY: `h` is open for write and `data[offset..]` is valid for the call.
        unsafe { WriteFile(h, Some(&data[offset..]), Some(&mut written), None) }.map_err(io::Error::other)?;
        if written == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "pipe write returned 0 bytes"));
        }
        offset += written as usize;
    }
    // SAFETY: valid open pipe handle.
    let _ = unsafe { FlushFileBuffers(h) };
    Ok(())
}

fn read_all_handle(h: HANDLE) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let mut read = 0u32;
        // SAFETY: `h` is open for read and `chunk` is valid for the call.
        match unsafe { ReadFile(h, Some(&mut chunk), Some(&mut read), None) } {
            Ok(()) => {
                if read == 0 {
                    break;
                }
                if out.len().saturating_add(read as usize) > MAX_PAYLOAD_BYTES {
                    zeroize_bytes(&mut chunk);
                    zeroize_bytes(&mut out);
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "pipe payload exceeded limit"));
                }
                out.extend_from_slice(&chunk[..read as usize]);
            }
            Err(_) => {
                // ERROR_BROKEN_PIPE (109) marks clean EOF from the client writer.
                break;
            }
        }
    }
    zeroize_bytes(&mut chunk);
    Ok(out)
}

fn poke_cancel_client(name: &str, outbound_server: bool) {
    let wide_name = wide_str(name);
    let access = if outbound_server { GENERIC_READ.0 } else { GENERIC_WRITE.0 };
    // SAFETY: `wide_name` is a valid NUL-terminated pipe path;
    // `SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION` prevents server-side
    // token impersonation even when a privileged caller connects.
    if let Ok(h) = unsafe {
        CreateFileW(
            PCWSTR(wide_name.as_ptr()),
            access,
            FILE_SHARE_NONE,
            None,
            OPEN_EXISTING,
            SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
            None,
        )
    } && !h.is_invalid()
    {
        // SAFETY: valid handle returned by CreateFileW.
        let _ = unsafe { CloseHandle(h) };
    }
}

/// One-shot memory-only sender: serves a single secret payload to an elevated
/// child (`--keys-pipe`) and scrubs the payload from memory upon completion/drop.
pub struct OneShotSender {
    name: String,
    cancelled: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    thread: Option<JoinHandle<io::Result<()>>>,
}

impl OneShotSender {
    pub fn spawn(mut payload: Vec<u8>) -> io::Result<Self> {
        let name = unique_pipe_name("Keys");
        let pipe = create_protected_pipe(&name, true)?;
        let cancelled = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let c = Arc::clone(&cancelled);
        let d = Arc::clone(&done);
        let thread = std::thread::Builder::new()
            .name("secret-pipe-tx".into())
            .spawn(move || {
                let pipe = pipe;
                let res = (|| -> io::Result<()> {
                    if let Err(e) = connect_client(pipe.0) {
                        if c.load(Ordering::Acquire) {
                            return Ok(());
                        }
                        return Err(e);
                    }
                    if !c.load(Ordering::Acquire) {
                        write_all_handle(pipe.0, &payload)?;
                    }
                    // SAFETY: valid connected server pipe handle.
                    let _ = unsafe { DisconnectNamedPipe(pipe.0) };
                    Ok(())
                })();
                zeroize_bytes(&mut payload);
                d.store(true, Ordering::Release);
                res
            })
            .map_err(io::Error::other)?;
        Ok(Self { name, cancelled, done, thread: Some(thread) })
    }

    pub fn pipe_name(&self) -> &str {
        &self.name
    }

    pub fn finish(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        if !self.done.load(Ordering::Acquire) {
            poke_cancel_client(&self.name, true);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for OneShotSender {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

/// One-shot memory-only receiver: collects a single JSON payload from an
/// elevated child (`--out-pipe`) without ever creating a file on disk.
pub struct OneShotReceiver {
    name: String,
    cancelled: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    thread: Option<JoinHandle<io::Result<Vec<u8>>>>,
}

impl OneShotReceiver {
    pub fn spawn() -> io::Result<Self> {
        let name = unique_pipe_name("Out");
        let pipe = create_protected_pipe(&name, false)?;
        let cancelled = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let c = Arc::clone(&cancelled);
        let d = Arc::clone(&done);
        let thread = std::thread::Builder::new()
            .name("secret-pipe-rx".into())
            .spawn(move || {
                let pipe = pipe;
                let res = (|| -> io::Result<Vec<u8>> {
                    if let Err(e) = connect_client(pipe.0) {
                        if c.load(Ordering::Acquire) {
                            return Ok(Vec::new());
                        }
                        return Err(e);
                    }
                    // Always drain any bytes written by a real client (a cancel
                    // poke writes 0 bytes and closes, returning Ok(Vec::new())).
                    let bytes = read_all_handle(pipe.0)?;
                    // SAFETY: valid connected server pipe handle.
                    let _ = unsafe { DisconnectNamedPipe(pipe.0) };
                    Ok(bytes)
                })();
                d.store(true, Ordering::Release);
                res
            })
            .map_err(io::Error::other)?;
        Ok(Self { name, cancelled, done, thread: Some(thread) })
    }

    pub fn pipe_name(&self) -> &str {
        &self.name
    }

    pub fn finish(mut self) -> io::Result<Vec<u8>> {
        self.cancelled.store(true, Ordering::Release);
        if !self.done.load(Ordering::Acquire) {
            poke_cancel_client(&self.name, false);
        }
        match self.thread.take() {
            Some(t) => t.join().unwrap_or_else(|_| Err(io::Error::other("pipe receiver thread panicked"))),
            None => Ok(Vec::new()),
        }
    }
}

impl Drop for OneShotReceiver {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        if !self.done.load(Ordering::Acquire) {
            poke_cancel_client(&self.name, false);
        }
        if let Some(t) = self.thread.take()
            && let Ok(Ok(mut leftover)) = t.join()
        {
            zeroize_bytes(&mut leftover);
        }
    }
}

/// Client side: reads the one-shot secret payload from `pipe_name`.
///
/// Opens the pipe with `SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION` so a
/// privileged reader connecting to a caller-created pipe can never be impersonated.
pub fn read_pipe(pipe_name: &str) -> io::Result<Vec<u8>> {
    if !is_valid_pipe_name(pipe_name) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid secret pipe name"));
    }
    let wide_name = wide_str(pipe_name);
    // SAFETY: `wide_name` is a valid NUL-terminated pipe path.
    let _ = unsafe { WaitNamedPipeW(PCWSTR(wide_name.as_ptr()), 5_000) };
    // SAFETY: `wide_name` is a valid NUL-terminated pipe path with explicit SQOS.
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide_name.as_ptr()),
            GENERIC_READ.0,
            FILE_SHARE_NONE,
            None,
            OPEN_EXISTING,
            SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
            None,
        )
    }
    .map_err(io::Error::other)?;
    let owned = OwnedPipeHandle(handle);
    read_all_handle(owned.0)
}

/// Client side: writes a one-shot payload to `pipe_name` without touching disk.
///
/// Opens the pipe with `SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION` so a
/// privileged writer connecting to a caller-created pipe can never be impersonated.
pub fn write_pipe(pipe_name: &str, data: &[u8]) -> io::Result<()> {
    if !is_valid_pipe_name(pipe_name) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid secret pipe name"));
    }
    let wide_name = wide_str(pipe_name);
    // SAFETY: `wide_name` is a valid NUL-terminated pipe path.
    let _ = unsafe { WaitNamedPipeW(PCWSTR(wide_name.as_ptr()), 5_000) };
    // SAFETY: `wide_name` is a valid NUL-terminated pipe path with explicit SQOS.
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide_name.as_ptr()),
            GENERIC_WRITE.0,
            FILE_SHARE_NONE,
            None,
            OPEN_EXISTING,
            SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
            None,
        )
    }
    .map_err(io::Error::other)?;
    let owned = OwnedPipeHandle(handle);
    write_all_handle(owned.0, data)
}

#[allow(dead_code)]
fn _keep_c_void_unused(_: *const c_void) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sender_and_receiver_round_trip_in_memory() {
        let tx = OneShotSender::spawn(b"{\"radio\":\"00:11:22:33:44:55\",\"keys\":[]}".to_vec()).unwrap();
        assert!(is_valid_pipe_name(tx.pipe_name()));
        let got = read_pipe(tx.pipe_name()).unwrap();
        tx.finish();
        assert_eq!(got, b"{\"radio\":\"00:11:22:33:44:55\",\"keys\":[]}");

        let rx = OneShotReceiver::spawn().unwrap();
        write_pipe(rx.pipe_name(), b"{\"ok\":true}").unwrap();
        let out = rx.finish().unwrap();
        assert_eq!(out, b"{\"ok\":true}");
    }

    #[test]
    fn drop_without_client_cancels_cleanly() {
        let tx = OneShotSender::spawn(b"secret".to_vec()).unwrap();
        drop(tx);
        let rx = OneShotReceiver::spawn().unwrap();
        let bytes = rx.finish().unwrap();
        assert!(bytes.is_empty());
    }

    #[test]
    fn invalid_pipe_names_are_rejected() {
        assert!(!is_valid_pipe_name(r"C:\temp\keys.json"));
        assert!(!is_valid_pipe_name(r"\\.\pipe\OtherApp"));
        assert!(!is_valid_pipe_name(r"\\.\pipe\BluetoothHiFi-..\evil"));
        assert!(read_pipe(r"C:\temp\keys.json").is_err());
        assert!(write_pipe(r"\\.\pipe\Other", b"x").is_err());
    }
}
