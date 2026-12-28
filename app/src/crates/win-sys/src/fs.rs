//! Durable, crash-safe atomic file writes on Windows.
//!
//! Writes data to a PID- and sequence-unique temporary sibling file in the
//! destination directory, flushes file buffers to stable storage (`sync_all` /
//! `FlushFileBuffers`), and atomically replaces the target via
//! `MoveFileExW(MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)` with
//! bounded retry for transient antivirus / indexer sharing violations.

use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SHARING_VIOLATION, HANDLE,
    HLOCAL, LocalFree,
};
use windows::Win32::Security::Authorization::{ConvertSidToStringSidW, GetSecurityInfo, SE_FILE_OBJECT};
use windows::Win32::Security::{OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID};
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GetFileAttributesW, GetFileInformationByHandle, INVALID_FILE_ATTRIBUTES, MOVEFILE_REPLACE_EXISTING,
    MOVEFILE_WRITE_THROUGH, MoveFileExW, OPEN_EXISTING, READ_CONTROL,
};
use windows::core::{PCWSTR, PWSTR};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

const REPLACE_RETRIES: usize = 6;
const REPLACE_BACKOFF: Duration = Duration::from_millis(15);

fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

fn temp_sibling(path: &Path) -> PathBuf {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let mut name = path.file_name().map(|n| n.to_os_string()).unwrap_or_else(|| "file".into());
    name.push(format!(".{pid}.{seq}.tmp"));
    match path.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(dir) => dir.join(name),
        None => PathBuf::from(name),
    }
}

/// Returns `Ok(true)` if `path` exists and has `FILE_ATTRIBUTE_REPARSE_POINT`
/// (symlink, NTFS junction, or mount point), or `Ok(false)` if it is a normal
/// file/directory or does not exist.
pub fn is_reparse_point(path: &Path) -> io::Result<bool> {
    let w = wide(path.as_os_str());
    // SAFETY: `w` is a valid NUL-terminated UTF-16 path alive for the call.
    let attrs = unsafe { GetFileAttributesW(PCWSTR(w.as_ptr())) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        let err = io::Error::last_os_error();
        let raw = err.raw_os_error().unwrap_or(0) as u32;
        if raw == ERROR_FILE_NOT_FOUND.0 || raw == ERROR_PATH_NOT_FOUND.0 {
            return Ok(false);
        }
        return Err(err);
    }
    Ok((attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0)
}

fn ensure_parent_not_reparse(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty())
        && is_reparse_point(parent)?
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing to operate inside reparse-point directory {}", parent.display()),
        ));
    }
    Ok(())
}

fn verify_handle_is_regular_file(file: &File, path: &Path) -> io::Result<()> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `file` owns a live Win32 file handle for the duration of the call,
    // and `&mut info` is valid writable storage for `BY_HANDLE_FILE_INFORMATION`.
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }.map_err(io::Error::other)?;
    if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing to access reparse point / symlink {}", path.display()),
        ));
    }
    if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("expected regular file, found directory {}", path.display()),
        ));
    }
    Ok(())
}

/// Opens `path` for append without following NTFS symlinks or junctions.
///
/// Opens the target with `FILE_FLAG_OPEN_REPARSE_POINT` and verifies via
/// `GetFileInformationByHandle` that the opened handle does not carry
/// `FILE_ATTRIBUTE_REPARSE_POINT`, eliminating symlink-swap LPE when running
/// under `NT AUTHORITY\SYSTEM`.
pub fn open_append_no_reparse(path: &Path) -> io::Result<File> {
    ensure_parent_not_reparse(path)?;
    let file = OpenOptions::new().create(true).append(true).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0).open(path)?;
    verify_handle_is_regular_file(&file, path)?;
    Ok(file)
}

struct HandleGuard(HANDLE);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` was returned by `CreateFileW` and is owned uniquely here.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Returns `true` strictly for `NT AUTHORITY\SYSTEM` (`S-1-5-18`) or
/// `BUILTIN\Administrators` (`S-1-5-32-544`).
pub fn is_trusted_owner_sid(sid: &str) -> bool {
    sid.eq_ignore_ascii_case(crate::pipe_peer::SYSTEM_SID)
        || sid.eq_ignore_ascii_case(crate::pipe_peer::ADMINISTRATORS_SID)
}

/// Verifies that `owner_sid` is a trusted administrative/system owner SID.
pub fn check_trusted_owner_sid(path: &Path, owner_sid: &str) -> io::Result<()> {
    if is_trusted_owner_sid(owner_sid) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "refusing untrusted owner SID '{owner_sid}' on {} (expected {} or {})",
                path.display(),
                crate::pipe_peer::SYSTEM_SID,
                crate::pipe_peer::ADMINISTRATORS_SID
            ),
        ))
    }
}

fn handle_owner_sid(handle: HANDLE) -> io::Result<String> {
    let mut owner = PSID::default();
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `handle` is an open Win32 file/directory handle with `READ_CONTROL`;
    // `owner` points inside `sd` allocated by `GetSecurityInfo` and freed below.
    let err = unsafe {
        GetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            None,
            None,
            Some(&mut sd),
        )
    };
    if err.0 != 0 {
        if !sd.0.is_null() {
            // SAFETY: `sd` was allocated by `GetSecurityInfo`.
            unsafe { LocalFree(Some(HLOCAL(sd.0))) };
        }
        return Err(io::Error::from_raw_os_error(err.0 as i32));
    }
    let mut wide_sid = PWSTR::null();
    // SAFETY: `owner` points inside live `sd`; `ConvertSidToStringSidW` allocates `wide_sid`.
    let conv_res = unsafe { ConvertSidToStringSidW(owner, &mut wide_sid) };
    if !sd.0.is_null() {
        // SAFETY: done reading `owner` from `sd`; `sd` was allocated by `GetSecurityInfo`.
        unsafe { LocalFree(Some(HLOCAL(sd.0))) };
    }
    conv_res.map_err(io::Error::other)?;
    // SAFETY: `wide_sid` is a valid NUL-terminated UTF-16 SID allocated via LocalAlloc.
    let sid_out = unsafe { wide_sid.to_string() }.map_err(io::Error::other);
    // SAFETY: `wide_sid` was allocated by `ConvertSidToStringSidW`.
    unsafe { LocalFree(Some(HLOCAL(wide_sid.0.cast()))) };
    sid_out
}

/// Resolves the Windows owner SID (`S-1-...`) of an existing file or directory
/// at `path` without following NTFS reparse points or parent junctions.
/// Preserves `ErrorKind::NotFound` when absent.
pub fn file_owner_sid_no_reparse(path: &Path) -> io::Result<String> {
    ensure_parent_not_reparse(path)?;
    let w = wide(path.as_os_str());
    // SAFETY: `w` is NUL-terminated; requests `READ_CONTROL` only alongside
    // `FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS` so both files
    // and directories open cleanly without traversing reparse targets.
    let raw = unsafe {
        CreateFileW(
            PCWSTR(w.as_ptr()),
            READ_CONTROL.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
    }
    .map_err(|e| io::Error::from_raw_os_error(e.code().0 & 0xFFFF))?;
    let guard = HandleGuard(raw);
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `guard.0` is a live handle and `&mut info` is valid writable storage.
    unsafe { GetFileInformationByHandle(guard.0, &mut info) }.map_err(io::Error::other)?;
    if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing to access reparse point / symlink {}", path.display()),
        ));
    }
    handle_owner_sid(guard.0)
}

/// Verifies without following NTFS reparse points that `path` exists and is
/// owned strictly by `NT AUTHORITY\SYSTEM` (`S-1-5-18`) or
/// `BUILTIN\Administrators` (`S-1-5-32-544`).
pub fn verify_trusted_owner_no_reparse(path: &Path) -> io::Result<String> {
    let sid = file_owner_sid_no_reparse(path)?;
    check_trusted_owner_sid(path, &sid)?;
    Ok(sid)
}

/// Reads a UTF-8 file from `path` without following symlinks or parent
/// directory junctions. Preserves `ErrorKind::NotFound` when absent.
pub fn read_to_string_no_reparse(path: &Path) -> io::Result<String> {
    ensure_parent_not_reparse(path)?;
    let mut file = OpenOptions::new().read(true).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0).open(path)?;
    verify_handle_is_regular_file(&file, path)?;
    let mut buf = String::new();
    file.read_to_string(&mut buf)?;
    Ok(buf)
}

/// Reads a UTF-8 file from `path` without following symlinks/junctions AND
/// enforces on both parent directory and open file handle (`GetSecurityInfo`)
/// that the owner SID is strictly `SYSTEM` (`S-1-5-18`) or
/// `Administrators` (`S-1-5-32-544`). Preserves `ErrorKind::NotFound` when absent.
pub fn read_to_string_trusted_owner_no_reparse(path: &Path) -> io::Result<String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        verify_trusted_owner_no_reparse(parent)?;
    }
    let mut file = OpenOptions::new().read(true).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0).open(path)?;
    verify_handle_is_regular_file(&file, path)?;
    let owner_sid = handle_owner_sid(HANDLE(file.as_raw_handle()))?;
    check_trusted_owner_sid(path, &owner_sid)?;
    let mut buf = String::new();
    file.read_to_string(&mut buf)?;
    Ok(buf)
}

/// Atomically writes `data` to `path` (create parent dirs -> write sibling temp
/// file -> `FlushFileBuffers`/`sync_all` -> atomic `MoveFileExW` replace).
pub fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    ensure_parent_not_reparse(path)?;
    if let Some(dir) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
        if is_reparse_point(dir)? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("refusing to write inside reparse-point directory {}", dir.display()),
            ));
        }
    }
    if is_reparse_point(path)? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing to overwrite reparse point / symlink {}", path.display()),
        ));
    }
    let tmp = temp_sibling(path);
    let write_res = (|| -> io::Result<()> {
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }

    let src = wide(tmp.as_os_str());
    let dst = wide(path.as_os_str());
    let flags = MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH;
    let mut last_err = None;
    for attempt in 0..REPLACE_RETRIES {
        // SAFETY: `src` and `dst` are valid NUL-terminated UTF-16 paths alive for the call.
        match unsafe { MoveFileExW(PCWSTR(src.as_ptr()), PCWSTR(dst.as_ptr()), flags) } {
            Ok(()) => return Ok(()),
            Err(e) => {
                let code = crate::usb_adapters::win32_code(&e);
                let retryable = code == ERROR_SHARING_VIOLATION.0 || code == ERROR_ACCESS_DENIED.0;
                last_err = Some(io::Error::other(e));
                if !retryable || attempt + 1 == REPLACE_RETRIES {
                    break;
                }
                std::thread::sleep(REPLACE_BACKOFF);
            }
        }
    }
    let _ = std::fs::remove_file(&tmp);
    Err(last_err.unwrap_or_else(|| io::Error::other("MoveFileExW failed")))
}

/// Convenience wrapper for UTF-8 text files.
pub fn write_atomic_str(path: &Path, text: &str) -> io::Result<()> {
    write_atomic(path, text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("bluecaster-atomic-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn atomic_write_creates_replaces_and_leaves_no_temp_files() {
        let dir = scratch_dir("basic");
        let file = dir.join("nested").join("state.json");
        write_atomic_str(&file, "{\"v\":1}\n").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{\"v\":1}\n");

        write_atomic_str(&file, "{\"v\":2,\"ok\":true}\n").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{\"v\":2,\"ok\":true}\n");

        let leftovers: Vec<_> = std::fs::read_dir(file.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "leftover tmp files: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_append_and_read_reject_reparse_point_parent_junction() {
        let dir = scratch_dir("reparse");
        let real_target = dir.join("real_target");
        std::fs::create_dir_all(&real_target).unwrap();
        let junction = dir.join("junction_dir");

        // NTFS directory junctions work without Administrator privileges on Windows.
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&real_target)
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed");
        assert!(is_reparse_point(&junction).unwrap());

        let log_via_junction = junction.join("boot-recovery.log");
        let err = open_append_no_reparse(&log_via_junction).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(!real_target.join("boot-recovery.log").exists(), "must not create file through junction");

        let read_err = read_to_string_no_reparse(&log_via_junction).unwrap_err();
        assert_eq!(read_err.kind(), io::ErrorKind::InvalidInput);

        // Regular directory and file still succeed cleanly.
        let regular_log = real_target.join("boot-recovery.log");
        {
            let mut f = open_append_no_reparse(&regular_log).unwrap();
            writeln!(f, "line1").unwrap();
        }
        {
            let mut f = open_append_no_reparse(&regular_log).unwrap();
            writeln!(f, "line2").unwrap();
        }
        let body = read_to_string_no_reparse(&regular_log).unwrap();
        assert!(body.contains("line1") && body.contains("line2"));

        let _ = std::fs::remove_dir(&junction);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_trusted_owner_no_reparse_rejects_untrusted_owner() {
        assert!(is_trusted_owner_sid("S-1-5-18"));
        assert!(is_trusted_owner_sid("S-1-5-32-544"));
        assert!(!is_trusted_owner_sid("S-1-5-32-545"));
        assert!(!is_trusted_owner_sid("S-1-5-21-1000-2000-3000-1001"));
        for bad in ["S-1-5-21-1000-2000-3000-1001", "S-1-5-32-545", "S-1-1-0", ""] {
            let err = check_trusted_owner_sid(Path::new("C:\\ProgramData\\BlueCaster"), bad).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        }

        let dir = scratch_dir("owner");
        let missing = dir.join("does_not_exist.txt");
        assert_eq!(verify_trusted_owner_no_reparse(&missing).unwrap_err().kind(), io::ErrorKind::NotFound);

        let file = dir.join("trusted_test.txt");
        write_atomic_str(&file, "hello").unwrap();
        let owner = file_owner_sid_no_reparse(&file).unwrap();
        assert!(owner.starts_with("S-1-"), "unexpected owner SID: {owner}");

        // Rejects NTFS junction / reparse point before trusting owner
        let junction = dir.join("junction_owner");
        let status =
            std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(&junction).arg(&dir).status().unwrap();
        assert!(status.success(), "mklink /J failed");
        assert_eq!(verify_trusted_owner_no_reparse(&junction).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        let _ = std::fs::remove_dir(&junction);

        if !is_trusted_owner_sid(&owner) {
            // Non-elevated process: temp files are owned by the standard user SID, which MUST be rejected.
            let err = verify_trusted_owner_no_reparse(&file).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
            let rerr = read_to_string_trusted_owner_no_reparse(&file).unwrap_err();
            assert_eq!(rerr.kind(), io::ErrorKind::PermissionDenied);
        } else {
            // Elevated process (e.g. GitHub Actions CI): file is initially Administrators-owned and passes.
            assert!(verify_trusted_owner_no_reparse(&file).is_ok());
            let user_sid = crate::pipe::current_user_sid().unwrap();
            if !is_trusted_owner_sid(&user_sid) {
                let st = std::process::Command::new("icacls")
                    .arg(&file)
                    .args(["/setowner", &format!("*{user_sid}")])
                    .status()
                    .unwrap();
                assert!(st.success(), "icacls /setowner failed");
                assert_eq!(file_owner_sid_no_reparse(&file).unwrap(), user_sid);
                assert_eq!(verify_trusted_owner_no_reparse(&file).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
                assert_eq!(
                    read_to_string_trusted_owner_no_reparse(&file).unwrap_err().kind(),
                    io::ErrorKind::PermissionDenied
                );
            }
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
