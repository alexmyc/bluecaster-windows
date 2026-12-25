//! Pre-allocated Overlapped WinUSB bulk/ACL TX I/O descriptor ring with
//! `VirtualLock`-pinned slab buffers and zero per-packet heap allocations.
//!
//! Because `nusb` binds the underlying WinUSB file handle to a thread-pool I/O
//! completion port (IOCP), every `OVERLAPPED` submitted here sets bit 0 of
//! `OVERLAPPED.hEvent` (`hEvent | 1`) per Microsoft's `GetQueuedCompletionStatus`
//! contract: Windows signals the slot's manual-reset event directly without
//! queuing a completion packet to `nusb`'s IOCP.
//!
//! Safety guarantees:
//! - Every `OVERLAPPED` descriptor and its `PinnedSlab` (`VirtualLock`-pinned
//!   fixed buffer) lives in a heap-boxed slot at an immovable address for the
//!   lifetime of the ring.
//! - `Drop` / `abort_and_drain()` calls `WinUsb_AbortPipe` and waits for every
//!   pending kernel I/O request to complete before releasing memory. If a buggy
//!   host controller fails to complete an aborted transfer within 1 s, that slot
//!   is intentionally leaked (`Box::leak`) rather than freed while the kernel
//!   still holds its `OVERLAPPED` / buffer pointer.

use std::ffi::c_void;
use std::time::Duration;

use nusb::Interface;
use windows::Win32::Devices::Usb::{
    WINUSB_INTERFACE_HANDLE, WinUsb_AbortPipe, WinUsb_GetOverlappedResult, WinUsb_ResetPipe, WinUsb_WritePipe,
};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_IO_INCOMPLETE, ERROR_IO_PENDING, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::System::IO::OVERLAPPED;
use windows::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForMultipleObjects, WaitForSingleObject};
use windows::core::PCWSTR;

use crate::hires_timer::QpcClock;
use crate::mem_lock::PinnedSlab;
use crate::usb_isoch::{Event, Win32Error, code, millis};

/// Maximum wait while draining aborted transfers on shutdown/stall.
const ABORT_WAIT: Duration = Duration::from_millis(1000);

/// Win32 errors indicating the USB Bluetooth controller was physically removed,
/// reset, or lost its device interface (`ERROR_FILE_NOT_FOUND`, `ERROR_INVALID_HANDLE`,
/// `ERROR_BAD_COMMAND`, `ERROR_NO_SUCH_DEVICE`, `ERROR_DEVICE_NOT_CONNECTED`).
pub fn is_device_gone(err: Win32Error) -> bool {
    matches!(err, 2 | 6 | 22 | 433 | 1167)
}

/// Win32 errors indicating a bulk pipe halt/stall that can be recovered via
/// `WinUsb_ResetPipe` (`ERROR_GEN_FAILURE` / `ERROR_SEM_TIMEOUT` / `ERROR_IO_DEVICE`).
pub fn is_pipe_stall(err: Win32Error) -> bool {
    matches!(err, 31 | 121 | 1117)
}

/// Outcome of submitting one packet into [`OverlappedBulkTxRing`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitOutcome {
    /// Transfer is pending asynchronously in `winusb.sys` (`ERROR_IO_PENDING`).
    Pending,
    /// Transfer completed synchronously before `WinUsb_WritePipe` returned.
    CompletedImmediately(TxCompletion),
}

/// Completion record for one WinUSB bulk OUT transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TxCompletion {
    pub acl_handle: u16,
    pub actual_len: usize,
    pub latency_us: u64,
    pub status: Result<(), Win32Error>,
}

/// Pure ring-index state machine shared by production I/O and deterministic
/// hardware-free unit tests.
#[derive(Debug, Clone)]
pub struct TxRingTracker {
    cap: usize,
    head: usize,
    tail: usize,
    pending: usize,
    peak_pending: usize,
}

impl TxRingTracker {
    pub fn new(cap: usize) -> Self {
        Self { cap: cap.max(1), head: 0, tail: 0, pending: 0, peak_pending: 0 }
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        self.cap
    }

    #[inline]
    pub fn pending(&self) -> usize {
        self.pending
    }

    #[inline]
    pub fn has_free_slot(&self) -> bool {
        self.pending < self.cap
    }

    #[inline]
    pub fn next_submit_slot(&self) -> Option<usize> {
        self.has_free_slot().then_some(self.tail)
    }

    #[inline]
    pub fn oldest_pending_slot(&self) -> Option<usize> {
        (self.pending > 0).then_some(self.head)
    }

    pub fn mark_submitted(&mut self) -> usize {
        debug_assert!(self.pending < self.cap);
        let slot = self.tail;
        self.tail = (self.tail + 1) % self.cap;
        self.pending += 1;
        self.peak_pending = self.peak_pending.max(self.pending);
        slot
    }

    pub fn mark_completed(&mut self) -> usize {
        debug_assert!(self.pending > 0);
        let slot = self.head;
        self.head = (self.head + 1) % self.cap;
        self.pending -= 1;
        slot
    }

    pub fn peak_pending(&self) -> usize {
        self.peak_pending
    }

    pub fn reset(&mut self) {
        self.head = 0;
        self.tail = 0;
        self.pending = 0;
    }
}

struct OverlappedTxSlot {
    overlapped: OVERLAPPED,
    event: HANDLE,
    slab: PinnedSlab,
    in_flight: bool,
    payload_len: usize,
    acl_handle: u16,
    submitted_ns: u64,
}

impl OverlappedTxSlot {
    fn new(slot_bytes: usize, idx: usize) -> Result<Box<Self>, Win32Error> {
        // SAFETY: Anonymous manual-reset event, initially non-signaled.
        let event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.map_err(|e| code(&e))?;
        let label = format!("winusb.acl_tx_slot[{idx}]");
        let slab = PinnedSlab::new(slot_bytes, &label);
        Ok(Box::new(Self {
            overlapped: OVERLAPPED::default(),
            event,
            slab,
            in_flight: false,
            payload_len: 0,
            acl_handle: 0,
            submitted_ns: 0,
        }))
    }

    fn prepare_overlapped(&mut self) -> Result<(), Win32Error> {
        // SAFETY: `self.event` is a valid manual-reset event owned by this slot.
        unsafe { ResetEvent(self.event) }.map_err(|e| code(&e))?;
        self.overlapped = OVERLAPPED::default();
        // Set bit 0 so Windows signals `self.event` directly without posting to
        // `nusb`'s IOCP (per Microsoft GetQueuedCompletionStatus specification).
        self.overlapped.hEvent = HANDLE((self.event.0 as usize | 1) as *mut c_void);
        Ok(())
    }
}

impl Drop for OverlappedTxSlot {
    fn drop(&mut self) {
        if !self.event.is_invalid() {
            // SAFETY: Event is owned exclusively by this slot and closed once.
            let _ = unsafe { CloseHandle(self.event) };
            self.event = HANDLE::default();
        }
    }
}

/// Pre-allocated, `VirtualLock`-pinned WinUSB bulk OUT descriptor ring.
///
/// Zero heap allocations occur during `try_submit`, `poll_oldest`, or `wait_oldest`.
pub struct OverlappedBulkTxRing {
    interface: Interface,
    pipe_id: u8,
    slot_bytes: usize,
    slots: Vec<Option<Box<OverlappedTxSlot>>>,
    tracker: TxRingTracker,
    qpc: QpcClock,
    locked_slots: usize,
}

// SAFETY: Exclusive mutable ownership (`&mut self`) on the dedicated `usb-acl-out`
// thread; `Interface` is `Send`, and Win32 `HANDLE`s + `OVERLAPPED` buffers are
// not thread-affine.
unsafe impl Send for OverlappedBulkTxRing {}

impl OverlappedBulkTxRing {
    /// Allocates and pins `ring_size` overlapped TX slots of `slot_bytes` each.
    pub fn new(interface: Interface, pipe_id: u8, ring_size: usize, slot_bytes: usize) -> Result<Self, Win32Error> {
        let count = ring_size.max(2);
        let cap = slot_bytes.max(512);
        let mut slots = Vec::with_capacity(count);
        let mut locked_slots = 0usize;
        for i in 0..count {
            let slot = OverlappedTxSlot::new(cap, i)?;
            if slot.slab.is_locked() {
                locked_slots += 1;
            }
            slots.push(Some(slot));
        }
        tracing::info!(
            target: "hci",
            "USB: initialized pre-allocated Overlapped WinUSB TX ring on pipe 0x{pipe_id:02x} \
             ({count} x {cap} B slabs, VirtualLock pinned: {locked_slots}/{count})"
        );
        Ok(Self {
            interface,
            pipe_id,
            slot_bytes: cap,
            slots,
            tracker: TxRingTracker::new(count),
            qpc: QpcClock::new(),
            locked_slots,
        })
    }

    #[inline]
    fn handle(&self) -> WINUSB_INTERFACE_HANDLE {
        WINUSB_INTERFACE_HANDLE(self.interface.winusb_handle())
    }

    pub fn capacity(&self) -> usize {
        self.tracker.capacity()
    }

    pub fn pending(&self) -> usize {
        self.tracker.pending()
    }

    pub fn has_free_slot(&self) -> bool {
        self.tracker.has_free_slot()
    }

    pub fn locked_slots(&self) -> usize {
        self.locked_slots
    }

    pub fn pipe_id(&self) -> u8 {
        self.pipe_id
    }

    /// Copies `data` into the next pre-allocated `VirtualLock`-pinned slab and
    /// submits an overlapped `WinUsb_WritePipe` with zero heap allocations.
    pub fn try_submit(&mut self, data: &[u8]) -> Result<SubmitOutcome, Win32Error> {
        if data.is_empty() || data.len() > self.slot_bytes {
            return Err(87); // ERROR_INVALID_PARAMETER
        }
        let Some(idx) = self.tracker.next_submit_slot() else {
            return Err(170); // ERROR_BUSY
        };
        let handle = self.handle();
        let pipe_id = self.pipe_id;
        let now_ns = self.qpc.now_ns();
        let acl_handle = if data.len() >= 2 { u16::from_le_bytes([data[0], data[1]]) & 0x0FFF } else { 0 };
        let slot = self.slots[idx].as_mut().ok_or(6u32)?;
        slot.prepare_overlapped()?;
        slot.slab.as_mut_slice()[..data.len()].copy_from_slice(data);
        slot.payload_len = data.len();
        slot.acl_handle = acl_handle;
        slot.submitted_ns = now_ns;

        let mut written = 0u32;
        // SAFETY: `handle` belongs to `self.interface` (alive while ring lives);
        // `slot.slab` and `slot.overlapped` live inside a heap-boxed `OverlappedTxSlot`
        // at a stable address and stay untouched until `WinUsb_GetOverlappedResult` completes.
        let res = unsafe {
            WinUsb_WritePipe(
                handle,
                pipe_id,
                &slot.slab.as_slice()[..data.len()],
                Some(&mut written),
                Some(&slot.overlapped),
            )
        };
        match res {
            Ok(()) => {
                let lat_us = self.qpc.now_ns().saturating_sub(now_ns) / 1000;
                Ok(SubmitOutcome::CompletedImmediately(TxCompletion {
                    acl_handle,
                    actual_len: written as usize,
                    latency_us: lat_us,
                    status: Ok(()),
                }))
            }
            Err(e) if code(&e) == ERROR_IO_PENDING.0 => {
                slot.in_flight = true;
                self.tracker.mark_submitted();
                Ok(SubmitOutcome::Pending)
            }
            Err(e) => Err(code(&e)),
        }
    }

    /// Non-blocking check for completion of the oldest in-flight transfer.
    pub fn poll_oldest(&mut self) -> Option<TxCompletion> {
        let idx = self.tracker.oldest_pending_slot()?;
        let handle = self.handle();
        let slot = self.slots[idx].as_mut()?;
        let mut transferred = 0u32;
        // SAFETY: `slot.overlapped` is pending on `handle`; `bwait = false` polls
        // without blocking.
        let res = unsafe { WinUsb_GetOverlappedResult(handle, &slot.overlapped, &mut transferred, false) };
        match res {
            Ok(()) => {
                slot.in_flight = false;
                let lat_us = self.qpc.now_ns().saturating_sub(slot.submitted_ns) / 1000;
                let comp = TxCompletion {
                    acl_handle: slot.acl_handle,
                    actual_len: transferred as usize,
                    latency_us: lat_us,
                    status: Ok(()),
                };
                self.tracker.mark_completed();
                Some(comp)
            }
            Err(e) if code(&e) == ERROR_IO_INCOMPLETE.0 || code(&e) == ERROR_IO_PENDING.0 => None,
            Err(e) => {
                slot.in_flight = false;
                let lat_us = self.qpc.now_ns().saturating_sub(slot.submitted_ns) / 1000;
                let comp = TxCompletion {
                    acl_handle: slot.acl_handle,
                    actual_len: transferred as usize,
                    latency_us: lat_us,
                    status: Err(code(&e)),
                };
                self.tracker.mark_completed();
                Some(comp)
            }
        }
    }

    /// Waits up to `timeout` for EITHER `wake` (new queued packet / stop signal)
    /// OR completion of the oldest pending overlapped transfer (if any).
    ///
    /// Returns `true` if the oldest transfer event signaled, `false` on wake or timeout.
    pub fn wait_io_or_wake(&self, wake: &Event, timeout: Duration) -> bool {
        let wake_h = wake.raw();
        if let Some(idx) = self.tracker.oldest_pending_slot()
            && let Some(slot) = self.slots[idx].as_ref()
        {
            let handles = [slot.event, wake_h];
            // SAFETY: Both event handles are valid for the duration of the wait.
            let w = unsafe { WaitForMultipleObjects(&handles, false, millis(timeout)) };
            return w == WAIT_OBJECT_0;
        }
        // No transfer in flight: sleep purely on the wake event.
        // SAFETY: `wake_h` is a valid event handle owned by caller.
        let _ = unsafe { WaitForSingleObject(wake_h, millis(timeout)) };
        false
    }

    /// Clears a halted/stalled bulk OUT pipe via `WinUsb_ResetPipe`.
    pub fn reset_pipe(&mut self) -> Result<(), Win32Error> {
        // SAFETY: `self.handle()` is valid and belongs to `self.interface`.
        unsafe { WinUsb_ResetPipe(self.handle(), self.pipe_id) }.map_err(|e| code(&e))
    }

    /// Aborts all pending transfers via `WinUsb_AbortPipe`, waits up to 1 s for
    /// every `OVERLAPPED` to return, and returns the ACL handles of transfers
    /// that did not succeed (so BTstack can reclaim controller ACL credits).
    pub fn abort_and_drain(&mut self) -> Vec<u16> {
        let mut failed_handles = Vec::new();
        if self.tracker.pending() == 0 {
            return failed_handles;
        }
        let handle = self.handle();
        // SAFETY: Valid WinUSB handle; cancels all pending writes on `self.pipe_id`.
        let _ = unsafe { WinUsb_AbortPipe(handle, self.pipe_id) };
        while let Some(idx) = self.tracker.oldest_pending_slot() {
            let Some(slot) = self.slots[idx].as_mut() else {
                self.tracker.mark_completed();
                continue;
            };
            // SAFETY: Valid slot event handle.
            let waited = unsafe { WaitForSingleObject(slot.event, millis(ABORT_WAIT)) };
            if waited == WAIT_TIMEOUT {
                // Kernel still owns this OVERLAPPED/slab — leak rather than UAF.
                tracing::warn!(
                    target: "hci",
                    "USB: aborted overlapped bulk TX slot {idx} did not return within 1 s; leaking pinned slab safely"
                );
                if let Some(leaked) = self.slots[idx].take() {
                    failed_handles.push(leaked.acl_handle);
                    Box::leak(leaked);
                }
                self.tracker.mark_completed();
                continue;
            }
            let mut transferred = 0u32;
            // SAFETY: Event signaled; collect final status non-blockingly.
            let res = unsafe { WinUsb_GetOverlappedResult(handle, &slot.overlapped, &mut transferred, false) };
            slot.in_flight = false;
            if res.is_err() {
                failed_handles.push(slot.acl_handle);
            }
            self.tracker.mark_completed();
        }
        failed_handles
    }
}

impl Drop for OverlappedBulkTxRing {
    fn drop(&mut self) {
        let _ = self.abort_and_drain();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tx_ring_tracker_wraps_bounds_and_tracks_peak_pending() {
        let mut t = TxRingTracker::new(4);
        assert_eq!(t.capacity(), 4);
        assert_eq!(t.pending(), 0);
        assert_eq!(t.oldest_pending_slot(), None);

        // Fill all 4 slots
        for expected in 0..4 {
            assert_eq!(t.next_submit_slot(), Some(expected));
            assert_eq!(t.mark_submitted(), expected);
        }
        assert!(!t.has_free_slot());
        assert_eq!(t.next_submit_slot(), None);
        assert_eq!(t.peak_pending(), 4);

        // Drain 2 slots and wrap around
        assert_eq!(t.oldest_pending_slot(), Some(0));
        assert_eq!(t.mark_completed(), 0);
        assert_eq!(t.mark_completed(), 1);
        assert_eq!(t.pending(), 2);
        assert_eq!(t.mark_submitted(), 0);
        assert_eq!(t.mark_submitted(), 1);
        assert_eq!(t.oldest_pending_slot(), Some(2));

        t.reset();
        assert_eq!(t.pending(), 0);
        assert_eq!(t.next_submit_slot(), Some(0));
    }

    #[test]
    fn win32_error_classification_catches_surprise_removal_and_stalls() {
        // ERROR_DEVICE_NOT_CONNECTED (1167) & ERROR_NO_SUCH_DEVICE (433)
        assert!(is_device_gone(1167));
        assert!(is_device_gone(433));
        assert!(is_device_gone(6));
        assert!(!is_device_gone(31));
        assert!(is_pipe_stall(31));
        assert!(is_pipe_stall(1117));
    }
}
