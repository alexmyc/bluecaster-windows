//! HCI transports for BTstack ([`btstack_sys::HciBackend`]):
//!
//! - [`usb::UsbTransport`]: a USB Bluetooth controller bound to WinUSB,
//!   driven through `nusb` (HCI over USB, "H2")
//! - [`tcp::TcpH4`]: H4 over TCP to a virtual controller (tools/emu)
//! - [`shared::SharedRadio`]: a WinUSB controller shared with Windows'
//!   BLE peripherals (experimental), wrapping [`usb::UsbTransport`]
//!
//! Both deliver whole HCI packets: they reassemble events and ACL packets
//! that arrive split over several transfers or reads.

#![forbid(unsafe_code)]

pub mod iso_intr;
pub mod reassembly;
pub mod shared;
pub mod tcp;
pub mod usb;

pub use tcp::TcpH4;
pub use usb::{UsbCandidate, UsbSelector, UsbTransport};

/// The USB threads audio waits for raise their priority (MMCSS "Pro Audio"
/// on Windows, as the encode thread) through a hook core installs, so this
/// crate stays free of Win32. The hook gets the thread's name for the log.
/// What it returns is dropped when the thread ends.
pub type ThreadPriorityHook = fn(&'static str) -> Box<dyn std::any::Any>;

static THREAD_PRIORITY_HOOK: std::sync::OnceLock<ThreadPriorityHook> = std::sync::OnceLock::new();

pub fn set_thread_priority_hook(hook: ThreadPriorityHook) {
    let _ = THREAD_PRIORITY_HOOK.set(hook);
}

fn thread_priority(thread: &'static str) -> Option<Box<dyn std::any::Any>> {
    THREAD_PRIORITY_HOOK.get().map(|h| h(thread))
}
