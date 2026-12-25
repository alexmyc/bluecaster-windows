//! Physical RAM pinning (`VirtualLock` / `VirtualUnlock`) for real-time audio
//! ring buffers, codec scratchpads, and pre-allocated WinUSB I/O slabs.
//!
//! Pinning hot-path pages prevents the Windows memory manager from paging out
//! active audio buffers under memory pressure, eliminating page-fault stalls
//! on MMCSS `Pro Audio` threads. If the process working-set quota is exceeded
//! (`ERROR_WORKING_SET_QUOTA`), [`LockedRegion::try_lock_slice`] degrades
//! gracefully with a warning rather than failing stream startup.

use std::ffi::c_void;
use std::marker::PhantomData;

use windows::Win32::System::Memory::{VirtualLock, VirtualUnlock};

/// RAII guard for a `VirtualLock`-pinned memory region.
///
/// The caller must ensure the pinned backing allocation outlives this guard
/// (e.g., stored in the same struct with the guard declared BEFORE the backing
/// `Vec`/`Box` so Rust drops the guard and calls `VirtualUnlock` before the
/// allocation is freed).
pub struct LockedRegion {
    ptr: *mut c_void,
    len: usize,
    _not_sync: PhantomData<*mut u8>,
}

// SAFETY: `VirtualLock` / `VirtualUnlock` operate on process-wide virtual
// address ranges and are safe to drop from any thread holding exclusive
// ownership of `LockedRegion`.
unsafe impl Send for LockedRegion {}

impl LockedRegion {
    /// Attempts to pin `slice` in physical RAM via `VirtualLock`.
    ///
    /// Returns `Some(LockedRegion)` on success, or `None` (logging a debug/warn
    /// diagnostic) if the slice is empty or Windows declines due to working-set
    /// quota limits.
    pub fn try_lock_slice<T>(slice: &[T], label: &str) -> Option<Self> {
        let len = std::mem::size_of_val(slice);
        if len == 0 {
            return None;
        }
        let ptr = slice.as_ptr() as *mut c_void;
        // SAFETY: `ptr..ptr+len` is a valid, allocated slice belonging to the
        // caller; `VirtualLock` pins whole pages covering that range and does
        // not mutate memory contents.
        match unsafe { VirtualLock(ptr, len) } {
            Ok(()) => {
                tracing::debug!("mem_lock: VirtualLock pinned {len} bytes for '{label}' in physical RAM");
                Some(Self { ptr, len, _not_sync: PhantomData })
            }
            Err(e) => {
                tracing::warn!("mem_lock: VirtualLock declined {len} bytes for '{label}' ({e}); continuing unlocked");
                None
            }
        }
    }

    /// Number of bytes requested for locking.
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Drop for LockedRegion {
    fn drop(&mut self) {
        if !self.ptr.is_null() && self.len > 0 {
            // SAFETY: Matches the exact `(ptr, len)` pair locked by `VirtualLock`.
            let _ = unsafe { VirtualUnlock(self.ptr, self.len) };
            self.ptr = std::ptr::null_mut();
            self.len = 0;
        }
    }
}

/// Fixed-capacity heap buffer whose backing pages are pinned in physical RAM
/// via [`LockedRegion`] when permitted by Windows' working-set quota.
///
/// Field drop order matters: `_lock` is declared BEFORE `buf` so `VirtualUnlock`
/// always executes before `buf` is deallocated.
pub struct PinnedSlab {
    _lock: Option<LockedRegion>,
    buf: Box<[u8]>,
}

impl PinnedSlab {
    /// Allocates a zeroed `len`-byte slab and attempts to pin it via `VirtualLock`.
    pub fn new(len: usize, label: &str) -> Self {
        let buf = vec![0u8; len].into_boxed_slice();
        let _lock = LockedRegion::try_lock_slice(&buf, label);
        Self { _lock, buf }
    }

    /// True when `VirtualLock` succeeded for this slab.
    pub fn is_locked(&self) -> bool {
        self._lock.is_some()
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        &self.buf
    }

    #[inline]
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.buf
    }

    #[inline]
    pub fn as_mut_ptr(&mut self) -> *mut u8 {
        self.buf.as_mut_ptr()
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_slab_locks_and_unlocks_cleanly() {
        let mut slab = PinnedSlab::new(4096, "unit-test-slab");
        assert_eq!(slab.len(), 4096);
        assert!(slab.is_locked(), "4 KiB VirtualLock should succeed under normal working-set quota");
        slab.as_mut_slice()[0] = 0xAA;
        slab.as_mut_slice()[4095] = 0x55;
        assert_eq!(slab.as_slice()[0], 0xAA);
        assert_eq!(slab.as_slice()[4095], 0x55);
        drop(slab);
    }

    #[test]
    fn zero_length_slice_returns_none_safely() {
        let empty: [u8; 0] = [];
        assert!(LockedRegion::try_lock_slice(&empty, "empty").is_none());
    }
}
