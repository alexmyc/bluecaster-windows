//! The L2CAP Disconnection Requests we sent that the remote has not answered
//! yet. BTstack closes some channels by itself (RFCOMM's after its last DLC)
//! and tells nobody when the remote confirms, so the HCI packets are read
//! instead: the link is dropped only after these answers (issue #602).

const HCI_COMMAND_DATA_PACKET: u8 = 0x01;
const HCI_EVENT_PACKET: u8 = 0x04;
const OPCODE_RESET: u16 = 0x0C03;
const HCI_ACL_DATA_PACKET: u8 = 0x02;
const EVENT_DISCONNECTION_COMPLETE: u8 = 0x05;
const SIGNALING_CID: u16 = 0x0001;
const COMMAND_REJECT: u8 = 0x01;
const DISCONNECTION_REQUEST: u8 = 0x06;
const DISCONNECTION_RESPONSE: u8 = 0x07;

fn le16(p: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([p[at], p[at + 1]])
}

/// Whether [`track`] could change anything for this packet: a cheap test,
/// so that media packets do not take the shared lock
pub fn concerns(packet_type: u8, incoming: bool, p: &[u8]) -> bool {
    match packet_type {
        HCI_COMMAND_DATA_PACKET => p.len() >= 2 && le16(p, 0) == OPCODE_RESET,
        HCI_EVENT_PACKET => incoming && p.first() == Some(&EVENT_DISCONNECTION_COMPLETE),
        HCI_ACL_DATA_PACKET => p.len() >= 8 && le16(p, 6) == SIGNALING_CID,
        _ => false,
    }
}

/// Updates `pending` (ACL handle, signaling identifier) with one HCI packet.
/// True when it changed.
pub fn track(pending: &mut Vec<(u16, u8)>, packet_type: u8, incoming: bool, p: &[u8]) -> bool {
    // HCI Reset: every link is gone (a power off sends no Disconnection
    // Complete)
    if packet_type == HCI_COMMAND_DATA_PACKET {
        let reset = !incoming && p.len() >= 2 && le16(p, 0) == OPCODE_RESET && !pending.is_empty();
        if reset {
            pending.clear();
        }
        return reset;
    }
    if packet_type == HCI_EVENT_PACKET {
        // Disconnection Complete: status, handle. Nothing on the link can
        // answer any more.
        if incoming && p.len() >= 5 && p[0] == EVENT_DISCONNECTION_COMPLETE && p[2] == 0x00 {
            let handle = le16(p, 3) & 0x0FFF;
            let before = pending.len();
            pending.retain(|&(h, _)| h != handle);
            return pending.len() != before;
        }
        return false;
    }
    if packet_type != HCI_ACL_DATA_PACKET || p.len() < 8 {
        return false;
    }
    let handle = le16(p, 0) & 0x0FFF;
    let pb = (p[1] >> 4) & 0x03;
    let acl_len = le16(p, 2) as usize;
    // A continuation fragment, or a frame cut short
    if pb == 0x01 || 4 + acl_len > p.len() {
        return false;
    }
    let (l2_len, cid) = (le16(p, 4) as usize, le16(p, 6));
    if cid != SIGNALING_CID || 8 + l2_len > p.len() {
        return false;
    }
    let d = &p[8..8 + l2_len];
    let mut changed = false;
    let mut off = 0;
    while off + 4 <= d.len() {
        let (code, id, len) = (d[off], d[off + 1], le16(d, off + 2) as usize);
        if off + 4 + len > d.len() {
            break;
        }
        match code {
            DISCONNECTION_REQUEST if !incoming => {
                if !pending.contains(&(handle, id)) {
                    pending.push((handle, id));
                    changed = true;
                }
            }
            // A reject answers the request too
            DISCONNECTION_RESPONSE | COMMAND_REJECT if incoming => {
                let before = pending.len();
                pending.retain(|&e| e != (handle, id));
                changed |= pending.len() != before;
            }
            _ => {}
        }
        off += 4 + len;
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acl(handle: u16, sig: &[u8]) -> Vec<u8> {
        let l2_len = sig.len() as u16;
        let acl_len = l2_len + 4;
        let mut p = Vec::new();
        p.extend_from_slice(&(handle | 0x2000).to_le_bytes());
        p.extend_from_slice(&acl_len.to_le_bytes());
        p.extend_from_slice(&l2_len.to_le_bytes());
        p.extend_from_slice(&SIGNALING_CID.to_le_bytes());
        p.extend_from_slice(sig);
        p
    }

    fn disc_req(id: u8) -> Vec<u8> {
        vec![DISCONNECTION_REQUEST, id, 4, 0, 0x40, 0, 0x8E, 0]
    }

    fn disc_rsp(id: u8) -> Vec<u8> {
        vec![DISCONNECTION_RESPONSE, id, 4, 0, 0x40, 0, 0x8E, 0]
    }

    #[test]
    fn request_waits_for_its_response() {
        let mut pending = Vec::new();
        assert!(track(&mut pending, HCI_ACL_DATA_PACKET, false, &acl(0x100, &disc_req(7))));
        assert_eq!(pending, vec![(0x100, 7)]);
        // Another identifier, or a response we sent, answers nothing
        assert!(!track(&mut pending, HCI_ACL_DATA_PACKET, true, &acl(0x100, &disc_rsp(8))));
        assert!(!track(&mut pending, HCI_ACL_DATA_PACKET, false, &acl(0x100, &disc_rsp(7))));
        assert!(track(&mut pending, HCI_ACL_DATA_PACKET, true, &acl(0x100, &disc_rsp(7))));
        assert!(pending.is_empty());
    }

    #[test]
    fn reject_answers_and_requests_from_the_remote_are_not_ours() {
        let mut pending = Vec::new();
        track(&mut pending, HCI_ACL_DATA_PACKET, false, &acl(0x100, &disc_req(3)));
        assert!(!track(&mut pending, HCI_ACL_DATA_PACKET, true, &acl(0x100, &disc_req(4))));
        assert!(track(&mut pending, HCI_ACL_DATA_PACKET, true, &acl(0x100, &[COMMAND_REJECT, 3, 2, 0, 0, 0])));
        assert!(pending.is_empty());
    }

    #[test]
    fn several_commands_in_one_frame() {
        let mut pending = Vec::new();
        let mut sig = disc_req(1);
        sig.extend(disc_req(2));
        track(&mut pending, HCI_ACL_DATA_PACKET, false, &acl(0x100, &sig));
        assert_eq!(pending, vec![(0x100, 1), (0x100, 2)]);
    }

    #[test]
    fn disconnection_complete_clears_its_handle() {
        let mut pending = vec![(0x100, 1), (0x101, 2)];
        assert!(track(&mut pending, HCI_EVENT_PACKET, true, &[0x05, 4, 0x00, 0x00, 0x01, 0x16]));
        assert_eq!(pending, vec![(0x101, 2)]);
    }

    #[test]
    fn hci_reset_clears_everything() {
        let mut pending = vec![(0x100, 1)];
        assert!(concerns(HCI_COMMAND_DATA_PACKET, false, &[0x03, 0x0C, 0x00]));
        assert!(track(&mut pending, HCI_COMMAND_DATA_PACKET, false, &[0x03, 0x0C, 0x00]));
        assert!(pending.is_empty());
    }

    #[test]
    fn other_channels_and_fragments_are_ignored() {
        let mut pending = Vec::new();
        let mut media = acl(0x100, &disc_req(1));
        media[6] = 0x41;
        assert!(!track(&mut pending, HCI_ACL_DATA_PACKET, false, &media));
        let mut cont = acl(0x100, &disc_req(1));
        cont[1] = 0x11;
        assert!(!track(&mut pending, HCI_ACL_DATA_PACKET, false, &cont));
        assert!(!track(&mut pending, HCI_ACL_DATA_PACKET, false, &[0x00, 0x20, 0x00]));
        assert!(pending.is_empty());
    }
}
