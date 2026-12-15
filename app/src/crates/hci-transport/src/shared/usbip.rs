//! Windows' virtual controller over USB/IP: a USB Bluetooth controller
//! (VID:PID 1209:BC03) served on a loopback port, which usbip-win2's client
//! attaches for Windows' inbox BTHUSB driver.
//!
//! HCI over USB: commands on the default pipe (class requests), events on
//! interrupt IN 0x81, ACL on bulk OUT 0x02 / IN 0x82. The isochronous
//! interface is there because BTHUSB selects one of its alternates even for
//! LE; it carries nothing.

use std::collections::VecDeque;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::thread;
use std::time::{Duration, Instant};

use super::VIRTUAL_CONTROLLER_USB_ID;
use super::vhci::VirtualController;

const BUSID: &str = "1-1";
const VERSION: u16 = 0x0111;
const OP_REQ_DEVLIST: u16 = 0x8005;
const OP_REQ_IMPORT: u16 = 0x8003;
const CMD_SUBMIT: u32 = 1;
const CMD_UNLINK: u32 = 2;
const RET_SUBMIT: u32 = 3;
const RET_UNLINK: u32 = 4;
/// -EPIPE (stall), -ECONNRESET (unlinked)
const STALL: i32 = -32;
const UNLINKED: i32 = -104;
/// Reads Windows keeps queued, packets waiting for its reads, at most
const QUEUE_MAX: usize = 128;
/// usbip.exe has this long to attach
const ATTACH_TIMEOUT: Duration = Duration::from_secs(15);

const STRINGS: [&str; 4] = ["", "BlueCaster local development", "BlueCaster Shared Bluetooth", "BCST0001"];

fn device_descriptor() -> Vec<u8> {
    let (vid, pid) = VIRTUAL_CONTROLLER_USB_ID;
    let mut d = vec![18, 1, 0x00, 0x02, 0xE0, 1, 1, 64];
    d.extend_from_slice(&vid.to_le_bytes());
    d.extend_from_slice(&pid.to_le_bytes());
    d.extend_from_slice(&[0x00, 0x01, 1, 2, 3, 1]);
    d
}

/// Interface 0 (events, ACL), interface 1 (SCO, alternates 0-6)
fn config_descriptor() -> Vec<u8> {
    let mut interfaces = vec![
        9, 4, 0, 0, 3, 0xE0, 1, 1, 0, // interface 0
        7, 5, 0x81, 3, 0x10, 0, 1, // interrupt IN, events
        7, 5, 0x02, 2, 0x40, 0, 0, // bulk OUT, ACL
        7, 5, 0x82, 2, 0x40, 0, 0, // bulk IN, ACL
    ];
    for (alt, size) in [0u16, 9, 17, 25, 33, 49, 63].into_iter().enumerate() {
        interfaces.extend_from_slice(&[9, 4, 1, alt as u8, 2, 0xE0, 1, 1, 0]);
        for ep in [0x03u8, 0x83] {
            interfaces.extend_from_slice(&[7, 5, ep, 1]);
            interfaces.extend_from_slice(&size.to_le_bytes());
            interfaces.push(1);
        }
    }
    let total = (9 + interfaces.len()) as u16;
    let mut c = vec![9, 2];
    c.extend_from_slice(&total.to_le_bytes());
    c.extend_from_slice(&[2, 1, 0, 0xA0, 50]);
    c.extend_from_slice(&interfaces);
    c
}

fn string_descriptor(n: usize) -> Option<Vec<u8>> {
    let body: Vec<u8> =
        if n == 0 { vec![0x09, 0x04] } else { STRINGS.get(n)?.encode_utf16().flat_map(u16::to_le_bytes).collect() };
    let mut d = vec![(body.len() + 2) as u8, 3];
    d.extend_from_slice(&body);
    Some(d)
}

/// The exported device as USB/IP lists it (big endian)
fn device_record() -> Vec<u8> {
    let (vid, pid) = VIRTUAL_CONTROLLER_USB_ID;
    let mut r = vec![0u8; 256];
    r[..17].copy_from_slice(b"/local/bluecaster");
    let mut bus = [0u8; 32];
    bus[..BUSID.len()].copy_from_slice(BUSID.as_bytes());
    r.extend_from_slice(&bus);
    for v in [1u32, 1, 2] {
        r.extend_from_slice(&v.to_be_bytes());
    }
    for v in [vid, pid, 0x0100] {
        r.extend_from_slice(&v.to_be_bytes());
    }
    r.extend_from_slice(&[0xE0, 1, 1, 1, 1, 2]);
    r
}

/// A request of Windows' on the attached device
#[derive(Debug, Clone)]
pub(crate) struct Urb {
    command: u32,
    seq: u32,
    direction: u32,
    ep: u32,
    length: usize,
    setup: [u8; 8],
    /// CMD_UNLINK: the request to cancel
    unlink: u32,
    payload: Vec<u8>,
    /// When it arrived (transit times)
    pub received: Instant,
}

fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// The next request, with its OUT data
fn read_urb(r: &mut impl Read) -> io::Result<Urb> {
    let mut h = [0u8; 48];
    r.read_exact(&mut h)?;
    let received = Instant::now();
    let (command, seq, direction, ep) = (be32(&h, 0), be32(&h, 4), be32(&h, 12), be32(&h, 16));
    let bad = |what: &str| io::Error::new(ErrorKind::InvalidData, what.to_owned());
    let mut urb =
        Urb { command, seq, direction, ep, length: 0, setup: [0; 8], unlink: 0, payload: Vec::new(), received };
    match command {
        CMD_UNLINK => urb.unlink = be32(&h, 20),
        CMD_SUBMIT => {
            let length = be32(&h, 24) as i32;
            if !(0..=65536).contains(&length) || direction > 1 {
                return Err(bad("invalid USB/IP submit"));
            }
            urb.length = length as usize;
            urb.setup.copy_from_slice(&h[40..48]);
            if direction == 0 {
                urb.payload = vec![0; urb.length];
                r.read_exact(&mut urb.payload)?;
            }
        }
        _ => return Err(bad("unknown USB/IP operation")),
    }
    Ok(urb)
}

/// Where the device's answers go: the connection Windows imported it on
pub(crate) trait Conn: Write {
    fn close(&mut self);
}

impl Conn for TcpStream {
    fn close(&mut self) {
        let _ = self.shutdown(Shutdown::Both);
    }
}

/// The attached device: Windows' queued reads, the packets waiting for
/// them, and the controller that answers Windows itself
pub(crate) struct Radio<W: Conn> {
    out: Option<W>,
    /// Reads of the interrupt (events) and bulk (ACL) IN endpoints: (seq,
    /// length)
    pending: [VecDeque<(u32, usize)>; 2],
    packets: [VecDeque<Vec<u8>>; 2],
    pub vc: VirtualController,
}

impl<W: Conn> Default for Radio<W> {
    fn default() -> Self {
        Self { out: None, pending: Default::default(), packets: Default::default(), vc: VirtualController::default() }
    }
}

fn slot(ep: u32) -> Option<usize> {
    match ep {
        1 => Some(0),
        2 => Some(1),
        _ => None,
    }
}

impl<W: Conn> Radio<W> {
    /// Windows imported the device: a controller as after power-up
    pub(crate) fn attach(&mut self, out: W) {
        self.close();
        let bd_addr = self.vc.bd_addr;
        *self = Self { out: Some(out), ..Self::default() };
        self.vc.bd_addr = bd_addr;
    }

    pub(crate) fn attached(&self) -> bool {
        self.out.is_some()
    }

    /// Lets the connection go (Windows sees the device unplugged)
    pub(crate) fn close(&mut self) {
        if let Some(mut out) = self.out.take() {
            out.close();
        }
        self.pending = Default::default();
        self.packets = Default::default();
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        match &mut self.out {
            Some(out) => out.write_all(bytes),
            None => Ok(()),
        }
    }

    fn reply(&mut self, seq: u32, data: &[u8], status: i32, out_length: usize) -> io::Result<()> {
        let mut r = Vec::with_capacity(48 + data.len());
        for v in [RET_SUBMIT, seq, 0, 0, 0] {
            r.extend_from_slice(&v.to_be_bytes());
        }
        let actual = if data.is_empty() { out_length } else { data.len() } as i32;
        for v in [status, actual, 0, 0, 0] {
            r.extend_from_slice(&v.to_be_bytes());
        }
        r.extend_from_slice(&[0; 8]);
        r.extend_from_slice(data);
        self.write(&r)
    }

    /// An H4 packet for Windows (an event, ACL)
    pub(crate) fn deliver(&mut self, h4: &[u8]) -> io::Result<()> {
        if self.out.is_none() || h4.len() < 2 {
            return Ok(());
        }
        let i = match h4[0] {
            4 => 0,
            2 => 1,
            _ => return Ok(()),
        };
        if self.packets[i].len() >= QUEUE_MAX {
            // Only advertising reports can be dropped when Windows is busy
            if h4.len() > 3 && h4[1] == 0x3E && matches!(h4[3], 2 | 13) {
                return Ok(());
            }
            return Err(io::Error::other("Windows stopped reading the controller"));
        }
        self.packets[i].push_back(h4[1..].to_vec());
        self.flush(i)
    }

    fn flush(&mut self, i: usize) -> io::Result<()> {
        while !self.pending[i].is_empty() && !self.packets[i].is_empty() {
            let (seq, size) = self.pending[i].pop_front().unwrap_or_default();
            let mut data = self.packets[i].pop_front().unwrap_or_default();
            if data.len() > size {
                self.packets[i].push_front(data.split_off(size));
            }
            self.reply(seq, &data, 0, 0)?;
        }
        Ok(())
    }

    /// A request of Windows': Some(an H4 command or ACL packet) for the
    /// controller
    pub(crate) fn urb(&mut self, u: &Urb) -> io::Result<Option<Vec<u8>>> {
        if u.command == CMD_UNLINK {
            let mut cancelled = false;
            for q in &mut self.pending {
                let before = q.len();
                q.retain(|&(seq, _)| seq != u.unlink);
                cancelled |= q.len() != before;
            }
            let mut r = Vec::with_capacity(48);
            for v in [RET_UNLINK, u.seq, 0, 0, 0] {
                r.extend_from_slice(&v.to_be_bytes());
            }
            r.extend_from_slice(&(if cancelled { UNLINKED } else { 0 }).to_be_bytes());
            r.extend_from_slice(&[0; 24]);
            self.write(&r)?;
            return Ok(None);
        }
        if u.ep == 0 {
            return self.control(u);
        }
        match (u.direction, slot(u.ep)) {
            (1, Some(i)) if u.length > 0 => {
                if self.pending[i].len() >= QUEUE_MAX {
                    return Err(io::Error::other("excess queued reads"));
                }
                self.pending[i].push_back((u.seq, u.length));
                self.flush(i)?;
                Ok(None)
            }
            (0, Some(1)) => {
                self.reply(u.seq, &[], 0, u.length)?;
                let mut p = Vec::with_capacity(1 + u.payload.len());
                p.push(2);
                p.extend_from_slice(&u.payload);
                Ok(Some(p))
            }
            _ => {
                self.reply(u.seq, &[], STALL, 0)?;
                Ok(None)
            }
        }
    }

    fn control(&mut self, u: &Urb) -> io::Result<Option<Vec<u8>>> {
        let s = &u.setup;
        let (typ, req) = (s[0], s[1]);
        let value = u16::from_le_bytes([s[2], s[3]]);
        let size = u16::from_le_bytes([s[6], s[7]]) as usize;
        let cut = |d: &[u8]| d[..d.len().min(size)].to_vec();
        let p = &u.payload;
        match (typ, req) {
            // HCI command
            (0x20 | 0x21, 0) => {
                if p.len() < 3 || p.len() != 3 + p[2] as usize {
                    self.reply(u.seq, &[], STALL, 0)?;
                    return Ok(None);
                }
                self.reply(u.seq, &[], 0, p.len())?;
                let mut c = Vec::with_capacity(1 + p.len());
                c.push(1);
                c.extend_from_slice(p);
                return Ok(Some(c));
            }
            // GET_DESCRIPTOR
            (0x80, 6) => {
                let (kind, n) = ((value >> 8) as u8, (value & 0xFF) as usize);
                let d = match kind {
                    1 => Some(device_descriptor()),
                    2 => Some(config_descriptor()),
                    3 => string_descriptor(n),
                    _ => None,
                };
                if let Some(d) = d {
                    self.reply(u.seq, &cut(&d), 0, 0)?;
                    return Ok(None);
                }
            }
            // SET_CONFIGURATION, SET_INTERFACE, CLEAR_FEATURE
            (0, 9) | (1, 11) | (2, 1) => {
                self.reply(u.seq, &[], 0, 0)?;
                return Ok(None);
            }
            // GET_STATUS
            (0x80..=0x82, 0) => {
                self.reply(u.seq, &cut(&[0, 0]), 0, 0)?;
                return Ok(None);
            }
            // GET_CONFIGURATION, GET_INTERFACE
            (0x80, 8) => {
                self.reply(u.seq, &cut(&[1]), 0, 0)?;
                return Ok(None);
            }
            (0x81, 10) => {
                self.reply(u.seq, &cut(&[0]), 0, 0)?;
                return Ok(None);
            }
            _ => {}
        }
        self.reply(u.seq, &[], STALL, 0)?;
        Ok(None)
    }
}

/// What the radio thread is told
pub(crate) enum ToRadio {
    /// Windows imported the device: the connection, for the answers
    Attached(TcpStream),
    /// The connection ended
    Detached,
    Urb(Urb),
    /// An H4 packet from the controller for Windows
    Guest(Vec<u8>),
    /// A selected peripheral's advertising report (BTstack's discovery
    /// format), for Windows' scan
    Advertisement(Vec<u8>),
    BdAddr([u8; 6]),
    Stop,
}

/// Accepts usbip.exe's connections until `stop`: the device list, and
/// one import at a time, whose requests go to the radio thread
pub(crate) fn serve(listener: TcpListener, radio: Sender<ToRadio>, stop: Arc<AtomicBool>) {
    let attached = Arc::new(AtomicBool::new(false));
    while !stop.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _)) => {
                let (radio, attached) = (radio.clone(), attached.clone());
                thread::spawn(move || {
                    if let Err(e) = connection(stream, &radio, &attached) {
                        tracing::debug!(target: "shared_radio", "USB/IP connection: {e}");
                    }
                });
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(50)),
            Err(e) => {
                tracing::warn!(target: "shared_radio", "USB/IP accept: {e}");
                thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

fn connection(mut s: TcpStream, radio: &Sender<ToRadio>, attached: &AtomicBool) -> io::Result<()> {
    s.set_nonblocking(false)?;
    s.set_nodelay(true)?;
    let mut h = [0u8; 8];
    s.read_exact(&mut h)?;
    let (version, op, status) = (u16::from_be_bytes([h[0], h[1]]), u16::from_be_bytes([h[2], h[3]]), be32(&h, 4));
    if version != VERSION || status != 0 {
        return Ok(());
    }
    match op {
        OP_REQ_DEVLIST => {
            let mut r = Vec::new();
            r.extend_from_slice(&VERSION.to_be_bytes());
            r.extend_from_slice(&5u16.to_be_bytes());
            r.extend_from_slice(&0u32.to_be_bytes());
            r.extend_from_slice(&1u32.to_be_bytes());
            r.extend_from_slice(&device_record());
            r.extend_from_slice(&[0xE0, 1, 1, 0, 0xE0, 1, 1, 0]);
            s.write_all(&r)
        }
        OP_REQ_IMPORT => {
            let mut bus = [0u8; 32];
            s.read_exact(&mut bus)?;
            let end = bus.iter().position(|&b| b == 0).unwrap_or(32);
            let mut r = Vec::new();
            r.extend_from_slice(&VERSION.to_be_bytes());
            r.extend_from_slice(&3u16.to_be_bytes());
            if &bus[..end] != BUSID.as_bytes() || attached.swap(true, Ordering::AcqRel) {
                r.extend_from_slice(&1u32.to_be_bytes());
                return s.write_all(&r);
            }
            r.extend_from_slice(&0u32.to_be_bytes());
            r.extend_from_slice(&device_record());
            let result = s.write_all(&r).and_then(|()| {
                tracing::info!(target: "shared_radio", "Windows imported the virtual controller");
                let _ = radio.send(ToRadio::Attached(s.try_clone()?));
                loop {
                    let urb = read_urb(&mut s)?;
                    if radio.send(ToRadio::Urb(urb)).is_err() {
                        return Ok(());
                    }
                }
            });
            // Before the next import can be told
            let _ = radio.send(ToRadio::Detached);
            attached.store(false, Ordering::Release);
            result
        }
        _ => Ok(()),
    }
}

/// usbip-win2's client, in its default installation directory
pub(crate) fn usbip_exe() -> Result<PathBuf, String> {
    let base = std::env::var_os("ProgramW6432").or_else(|| std::env::var_os("ProgramFiles")).unwrap_or_default();
    let exe = PathBuf::from(base).join("USBip").join("usbip.exe");
    if exe.is_file() {
        Ok(exe)
    } else {
        Err("shared radio requires the signed usbip-win2 controller and USBip client".into())
    }
}

/// Once `ready` (the adapter's address is known: Windows reads it at once),
/// has usbip.exe attach the device for Windows
pub(crate) fn attach(exe: PathBuf, port: u16, ready: impl Fn() -> bool, stop: &AtomicBool) -> Result<(), String> {
    while !ready() {
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(50));
    }
    let mut command = Command::new(exe);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(super::CREATE_NO_WINDOW);
    }
    let mut child = command
        .args(["-t", &port.to_string(), "attach", "-r", "127.0.0.1", "-b", BUSID])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("USB/IP attach failed: {e}"))?;
    let deadline = Instant::now() + ATTACH_TIMEOUT;
    let code = loop {
        if let Some(code) = child.try_wait().map_err(|e| format!("USB/IP attach failed: {e}"))? {
            break code;
        }
        if stop.load(Ordering::Acquire) || Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return if stop.load(Ordering::Acquire) { Ok(()) } else { Err("USB/IP attach timed out".into()) };
        }
        thread::sleep(Duration::from_millis(50));
    };
    if code.success() {
        return Ok(());
    }
    let mut error = String::new();
    if let Some(mut e) = child.stderr.take() {
        let _ = e.read_to_string(&mut error);
    }
    Err(format!("USB/IP attach failed: {}", error.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Wire(Vec<u8>, bool);

    impl Write for Wire {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.0.extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Conn for Wire {
        fn close(&mut self) {
            self.1 = true;
        }
    }

    fn submit(seq: u32, direction: u32, ep: u32, length: u32, setup: [u8; 8], payload: &[u8]) -> Vec<u8> {
        let mut h = Vec::new();
        for v in [CMD_SUBMIT, seq, 0, direction, ep, 0, length, 0, 0, 0] {
            h.extend_from_slice(&v.to_be_bytes());
        }
        h.extend_from_slice(&setup);
        h.extend_from_slice(payload);
        h
    }

    fn urb(bytes: &[u8]) -> Urb {
        read_urb(&mut &bytes[..]).unwrap()
    }

    fn radio() -> Radio<Wire> {
        let mut r = Radio::default();
        r.attach(Wire::default());
        r
    }

    fn sent(r: &mut Radio<Wire>) -> Vec<u8> {
        std::mem::take(&mut r.out.as_mut().unwrap().0)
    }

    /// RET_SUBMIT: (seq, status, actual length, data)
    fn parse_ret(b: &[u8]) -> (u32, i32, u32, Vec<u8>) {
        assert_eq!(be32(b, 0), RET_SUBMIT);
        (be32(b, 4), be32(b, 20) as i32, be32(b, 24), b[48..].to_vec())
    }

    #[test]
    fn descriptors() {
        assert_eq!(
            device_descriptor(),
            [
                0x12, 0x01, 0x00, 0x02, 0xE0, 0x01, 0x01, 0x40, 0x09, 0x12, 0x03, 0xBC, 0x00, 0x01, 0x01, 0x02, 0x03,
                0x01
            ]
        );
        let c = config_descriptor();
        assert_eq!(c.len(), 9 + 30 + 7 * 23);
        assert_eq!(&c[..9], &[9, 2, c.len() as u8, (c.len() >> 8) as u8, 2, 1, 0, 0xA0, 50]);
        assert_eq!(&c[c.len() - 23..c.len() - 14], &[9, 4, 1, 6, 2, 0xE0, 1, 1, 0]);
        assert_eq!(&c[c.len() - 7..], &[7, 5, 0x83, 1, 63, 0, 1]);
        assert_eq!(string_descriptor(0), Some(vec![4, 3, 9, 4]));
        assert_eq!(string_descriptor(3).unwrap()[..4], [18, 3, b'B', 0]);
        assert_eq!(string_descriptor(4), None);
        assert_eq!(device_record().len(), 312);
    }

    #[test]
    fn commands_and_events() {
        let mut r = radio();
        // Windows reads events before it sends anything
        assert_eq!(r.urb(&urb(&submit(7, 1, 1, 16, [0; 8], &[]))).unwrap(), None);
        assert!(sent(&mut r).is_empty());
        // HCI Reset
        let setup = [0x20, 0, 0, 0, 0, 0, 3, 0];
        let c = r.urb(&urb(&submit(8, 0, 0, 3, setup, &[0x03, 0x0C, 0]))).unwrap();
        assert_eq!(c, Some(vec![1, 0x03, 0x0C, 0]));
        assert_eq!(parse_ret(&sent(&mut r)), (8, 0, 3, vec![]));
        // Its answer goes to the read queued, cut to its length
        let event = [4, 0x0E, 4, 1, 0x03, 0x0C, 0];
        r.deliver(&event).unwrap();
        assert_eq!(parse_ret(&sent(&mut r)), (7, 0, 6, event[1..].to_vec()));
        // A bad length stalls
        assert_eq!(r.urb(&urb(&submit(9, 0, 0, 3, setup, &[0x03, 0x0C, 5]))).unwrap(), None);
        assert_eq!(parse_ret(&sent(&mut r)).1, STALL);
    }

    #[test]
    fn long_packets_are_cut_to_the_reads() {
        let mut r = radio();
        r.deliver(&[2, 0x40, 0x20, 4, 0, 1, 2, 3, 4]).unwrap();
        r.urb(&urb(&submit(1, 1, 2, 5, [0; 8], &[]))).unwrap();
        assert_eq!(parse_ret(&sent(&mut r)).3, vec![0x40, 0x20, 4, 0, 1]);
        r.urb(&urb(&submit(2, 1, 2, 64, [0; 8], &[]))).unwrap();
        assert_eq!(parse_ret(&sent(&mut r)).3, vec![2, 3, 4]);
    }

    #[test]
    fn acl_out_and_unlink() {
        let mut r = radio();
        let acl = r.urb(&urb(&submit(3, 0, 2, 5, [0; 8], &[0x40, 0x20, 1, 0, 9]))).unwrap();
        assert_eq!(acl, Some(vec![2, 0x40, 0x20, 1, 0, 9]));
        assert_eq!(parse_ret(&sent(&mut r)), (3, 0, 5, vec![]));
        r.urb(&urb(&submit(4, 1, 1, 16, [0; 8], &[]))).unwrap();
        let mut u = Vec::new();
        for v in [CMD_UNLINK, 5, 0, 0, 0, 4] {
            u.extend_from_slice(&v.to_be_bytes());
        }
        u.extend_from_slice(&[0; 24]);
        r.urb(&urb(&u)).unwrap();
        let b = sent(&mut r);
        assert_eq!((be32(&b, 0), be32(&b, 4), be32(&b, 20) as i32), (RET_UNLINK, 5, UNLINKED));
        // The isochronous endpoint stalls
        r.urb(&urb(&submit(6, 1, 3, 9, [0; 8], &[]))).unwrap();
        assert_eq!(parse_ret(&sent(&mut r)).1, STALL);
    }

    #[test]
    fn get_descriptor_and_standard_requests() {
        let mut r = radio();
        r.urb(&urb(&submit(1, 1, 0, 9, [0x80, 6, 0, 2, 0, 0, 9, 0], &[]))).unwrap();
        assert_eq!(parse_ret(&sent(&mut r)).3, config_descriptor()[..9].to_vec());
        r.urb(&urb(&submit(2, 1, 0, 2, [0x80, 8, 0, 0, 0, 0, 1, 0], &[]))).unwrap();
        assert_eq!(parse_ret(&sent(&mut r)).3, vec![1]);
        r.urb(&urb(&submit(3, 0, 0, 0, [0, 9, 1, 0, 0, 0, 0, 0], &[]))).unwrap();
        assert_eq!(parse_ret(&sent(&mut r)).1, 0);
        r.urb(&urb(&submit(4, 1, 0, 4, [0xC0, 1, 0, 0, 0, 0, 4, 0], &[]))).unwrap();
        assert_eq!(parse_ret(&sent(&mut r)).1, STALL);
    }

    #[test]
    fn a_full_event_queue() {
        let mut r = radio();
        for _ in 0..QUEUE_MAX {
            r.deliver(&[4, 0x0E, 4, 1, 0, 0, 0]).unwrap();
        }
        // Advertising reports are dropped, other events end the connection
        assert!(r.deliver(&[4, 0x3E, 2, 2, 0]).is_ok());
        assert!(r.deliver(&[4, 0x0E, 4, 1, 0, 0, 0]).is_err());
        r.close();
        assert!(!r.attached());
    }

    #[test]
    fn invalid_requests() {
        assert!(read_urb(&mut &submit(1, 2, 0, 0, [0; 8], &[])[..]).is_err());
        let mut h = submit(1, 0, 2, 4, [0; 8], &[]);
        h[0..4].copy_from_slice(&9u32.to_be_bytes());
        assert!(read_urb(&mut &h[..]).is_err());
        // Cut OUT data
        assert!(read_urb(&mut &submit(1, 0, 2, 4, [0; 8], &[1, 2])[..]).is_err());
    }
}
