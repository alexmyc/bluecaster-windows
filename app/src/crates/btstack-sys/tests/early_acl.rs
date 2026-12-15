//! ACL data that reaches the host before the Connection Complete of its link
//! (issue #662), against a scripted controller (no emulator): LE unhidden,
//! HCI init, then a device's ATT request and its Service Changed indication
//! ahead of the LE Connection Complete.
//! - both wait for the connection and are answered: the request with an ATT
//!   response of the PC's GATT server, the indication with a confirmation
//! - data for a handle that never connects is given up on, without harm

use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use btstack_sys::consts::*;
use btstack_sys::{App, AttWriteRequest, HciBackend, Source, Stack, Upstream};

const CON: u16 = 0x0040;

#[derive(Default)]
struct Controller {
    upstream: Mutex<Option<Upstream>>,
    /// Packets BTstack sent
    sent: Mutex<Vec<(u8, Vec<u8>)>>,
}

impl Controller {
    fn deliver(&self, packet_type: u8, packet: &[u8]) {
        self.upstream.lock().unwrap().as_ref().unwrap().deliver(packet_type, packet);
    }

    /// ATT PDUs BTstack sent on the LE link
    fn att_sent(&self) -> Vec<Vec<u8>> {
        self.sent
            .lock()
            .unwrap()
            .iter()
            .filter(|(t, p)| *t == HCI_ACL_DATA_PACKET && p.len() >= 8 && p[6] == 4)
            .map(|(_, p)| p[8..].to_vec())
            .collect()
    }
}

/// Return parameters of the Command Complete for `opcode`
fn answer(opcode: u16) -> Vec<u8> {
    match opcode {
        // Read Local Version: HCI 5.3, manufacturer 0x05F1
        0x1001 => vec![0x0C, 0, 0, 0x0C, 0xF1, 0x05, 0, 0],
        // Read Local Supported Commands: none of the optional ones
        0x1002 => vec![0; 64],
        // Read Local Supported Features: LE Supported (Controller) only
        0x1003 => vec![0, 0, 0, 0, 0x40, 0, 0, 0],
        // Read Buffer Size: ACL 1021 x 8
        0x1005 => vec![0xFD, 0x03, 0, 8, 0, 0, 0],
        0x1009 => vec![0x11, 0x00, 0x00, 0xD0, 0xA2, 0x00],
        // LE Read Buffer Size: 251 x 4
        0x2002 => vec![0xFB, 0x00, 4],
        0x2003 => vec![0; 8],
        0x200F => vec![8],
        _ => vec![],
    }
}

struct Scripted(Arc<Controller>);

impl HciBackend for Scripted {
    fn is_async(&self) -> bool {
        false
    }
    fn open(&mut self, upstream: Upstream) -> Result<(), String> {
        *self.0.upstream.lock().unwrap() = Some(upstream);
        Ok(())
    }
    fn close(&mut self) {}
    fn send(&mut self, packet_type: u8, packet: &[u8]) -> bool {
        self.0.sent.lock().unwrap().push((packet_type, packet.to_vec()));
        if packet_type == HCI_COMMAND_DATA_PACKET {
            let opcode = u16::from_le_bytes([packet[0], packet[1]]);
            let params = answer(opcode);
            let mut cc = vec![HCI_EVENT_COMMAND_COMPLETE, (4 + params.len()) as u8, 1];
            cc.extend_from_slice(&opcode.to_le_bytes());
            cc.push(0);
            cc.extend_from_slice(&params);
            self.0.deliver(HCI_EVENT_PACKET, &cc);
        }
        true
    }
}

struct ServerApp {
    working: mpsc::Sender<()>,
}

impl App for ServerApp {
    fn on_packet(&mut self, _s: &Stack, source: Source, packet_type: u8, _channel: u16, p: &[u8]) {
        if source == Source::Hci
            && packet_type == HCI_EVENT_PACKET
            && p.first() == Some(&BTSTACK_EVENT_STATE)
            && p.get(2) == Some(&2)
        {
            let _ = self.working.send(());
        }
    }
    fn on_wake(&mut self, _s: &Stack) {}
    fn on_timer(&mut self, _s: &Stack, _id: u32) {}
    fn on_att_read(&mut self, _s: &Stack, _con: u16, _handle: u16, _offset: u16) -> Result<Vec<u8>, u8> {
        Ok(b"BlueCaster".to_vec())
    }
    fn on_att_write(&mut self, _s: &Stack, _w: &AttWriteRequest) -> u8 {
        0
    }
}

/// An ATT PDU from the device on `handle`
fn att(c: &Controller, handle: u16, pdu: &[u8]) {
    let mut acl = Vec::new();
    acl.extend_from_slice(&(handle | 0x2000).to_le_bytes());
    acl.extend_from_slice(&((4 + pdu.len()) as u16).to_le_bytes());
    acl.extend_from_slice(&(pdu.len() as u16).to_le_bytes());
    acl.extend_from_slice(&4u16.to_le_bytes());
    acl.extend_from_slice(pdu);
    c.deliver(HCI_ACL_DATA_PACKET, &acl);
}

/// Waits until BTstack has sent the ATT PDU `want` `times` times
fn wait_att(c: &Controller, want: &[u8], times: usize) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let att = c.att_sent();
        if att.iter().filter(|p| p[..] == *want).count() >= times {
            return;
        }
        assert!(Instant::now() < deadline, "{want:x?} not sent {times} time(s): {att:x?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn data_ahead_of_the_connection_complete_is_answered() {
    let controller = Arc::new(Controller::default());
    let (tx, rx) = mpsc::channel();
    let (rtx, rrx) = mpsc::channel();
    let c2 = controller.clone();
    let thread = std::thread::spawn(move || {
        btstack_sys::run(move |s, remote| {
            assert!(s.set_le_hidden(false));
            s.hci_init(Box::new(Scripted(c2.clone())));
            s.set_link_key_store(None);
            s.l2cap_init();
            s.add_hci_event_handler();
            s.le_init(Box::new(btstack_sys::MemoryTlv::default()));
            s.att_db_init();
            s.att_db_add_service_uuid16(0x1800, true);
            s.att_db_add_characteristic_uuid16(
                0x2A00,
                ATT_PROPERTY_READ | ATT_PROPERTY_DYNAMIC,
                ATT_SECURITY_NONE,
                ATT_SECURITY_NONE,
                &[],
            );
            assert!(s.att_server_init());
            s.power_on().unwrap();
            rtx.send(remote).unwrap();
            Box::new(ServerApp { working: tx })
        })
        .unwrap();
    });
    let remote = rrx.recv_timeout(Duration::from_secs(5)).unwrap();
    rx.recv_timeout(Duration::from_secs(5)).expect("HCI working");

    // 1. As in the captures: the device reads Server Supported Features
    // (0x2B3A) and indicates Service Changed before the host has the LE
    // Connection Complete
    att(&controller, CON, &[0x08, 0x01, 0x00, 0xFF, 0xFF, 0x3A, 0x2B]);
    att(&controller, CON, &[0x1D, 0x03, 0x00, 0x01, 0x00, 0xFF, 0xFF]);
    std::thread::sleep(Duration::from_millis(20));
    assert!(controller.att_sent().is_empty(), "answered without a connection");

    // LE Connection Complete: handle 0x40, central, peer 00:A2:D0:00:00:12
    let mut lcc = vec![HCI_EVENT_LE_META, 19, 0x01, 0];
    lcc.extend_from_slice(&CON.to_le_bytes());
    lcc.extend_from_slice(&[0, 0, 0x12, 0, 0, 0xD0, 0xA2, 0, 0x18, 0, 0, 0, 0x48, 0, 0]);
    controller.deliver(HCI_EVENT_PACKET, &lcc);

    // The read: no such characteristic here (Attribute Not Found); the
    // indication: confirmed
    const NOT_FOUND: [u8; 5] = [0x01, 0x08, 0x01, 0x00, 0x0A];
    wait_att(&controller, &NOT_FOUND, 1);
    // BTstack's GATT client exchanges the MTU before anything else it sends
    wait_att(&controller, &[0x02, 0x9B, 0x06], 1);
    att(&controller, CON, &[0x03, 0x17, 0x00]);
    wait_att(&controller, &[0x1E], 1);

    // 2. Data for a handle that never connects: given up on at the time
    // limit, and the link above still works
    att(&controller, 0x0041, &[0x08, 0x01, 0x00, 0xFF, 0xFF, 0x3A, 0x2B]);
    std::thread::sleep(Duration::from_millis(400));
    att(&controller, CON, &[0x08, 0x01, 0x00, 0xFF, 0xFF, 0x3A, 0x2B]);
    wait_att(&controller, &NOT_FOUND, 2);
    std::thread::sleep(Duration::from_millis(50));
    let sent = controller.att_sent();
    assert_eq!(sent.iter().filter(|p| p[..] == NOT_FOUND).count(), 2, "{sent:x?}");
    assert_eq!(sent.iter().filter(|p| p[..] == [0x1E]).count(), 1, "{sent:x?}");

    remote.request_exit();
    thread.join().unwrap();
    assert!(!btstack_sys::poisoned());
}
