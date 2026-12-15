//! The L2CAP channels we opened that the remote accepted but has not sent
//! its Configure Request for yet. Some headphones (a Sony ULT WEAR, issue
//! #602) now and then never send it: the channel then stays half open, and
//! nothing but a new link moves the connection on. Read from the HCI
//! packets, as BTstack has no timeout for it.

use std::time::Instant;

const HCI_COMMAND_DATA_PACKET: u8 = 0x01;
const HCI_EVENT_PACKET: u8 = 0x04;
const HCI_ACL_DATA_PACKET: u8 = 0x02;
const OPCODE_RESET: u16 = 0x0C03;
const EVENT_DISCONNECTION_COMPLETE: u8 = 0x05;
const SIGNALING_CID: u16 = 0x0001;
const CONNECTION_RESPONSE: u8 = 0x03;
const CONFIGURE_REQUEST: u8 = 0x04;
const DISCONNECTION_REQUEST: u8 = 0x06;
const RESULT_SUCCESS: u16 = 0x0000;

/// One channel waiting for the remote's Configure Request
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Waiting {
    pub handle: u16,
    /// Our channel ID
    pub cid: u16,
    pub since: Instant,
}

fn le16(p: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([p[at], p[at + 1]])
}

/// Whether [`track`] could change anything for this packet: a cheap test,
/// so that media packets do not take the lock
pub fn concerns(packet_type: u8, incoming: bool, p: &[u8]) -> bool {
    match packet_type {
        HCI_COMMAND_DATA_PACKET => p.len() >= 2 && le16(p, 0) == OPCODE_RESET,
        HCI_EVENT_PACKET => incoming && p.first() == Some(&EVENT_DISCONNECTION_COMPLETE),
        HCI_ACL_DATA_PACKET => p.len() >= 8 && le16(p, 6) == SIGNALING_CID,
        _ => false,
    }
}

/// Updates `waiting` with one HCI packet seen at `now`
pub fn track(waiting: &mut Vec<Waiting>, packet_type: u8, incoming: bool, p: &[u8], now: Instant) {
    if packet_type == HCI_COMMAND_DATA_PACKET {
        if !incoming && p.len() >= 2 && le16(p, 0) == OPCODE_RESET {
            waiting.clear();
        }
        return;
    }
    if packet_type == HCI_EVENT_PACKET {
        if incoming && p.len() >= 5 && p[0] == EVENT_DISCONNECTION_COMPLETE && p[2] == 0x00 {
            let handle = le16(p, 3) & 0x0FFF;
            waiting.retain(|w| w.handle != handle);
        }
        return;
    }
    if packet_type != HCI_ACL_DATA_PACKET || p.len() < 8 {
        return;
    }
    let handle = le16(p, 0) & 0x0FFF;
    let pb = (p[1] >> 4) & 0x03;
    let acl_len = le16(p, 2) as usize;
    // A continuation fragment, or a frame cut short
    if pb == 0x01 || 4 + acl_len > p.len() {
        return;
    }
    let (l2_len, cid) = (le16(p, 4) as usize, le16(p, 6));
    if cid != SIGNALING_CID || 8 + l2_len > p.len() {
        return;
    }
    let d = &p[8..8 + l2_len];
    let mut off = 0;
    while off + 4 <= d.len() {
        let (code, len) = (d[off], le16(d, off + 2) as usize);
        let body = off + 4;
        if body + len > d.len() {
            break;
        }
        match code {
            // Destination CID, source CID (ours), result, status
            CONNECTION_RESPONSE if incoming && len >= 8 && le16(d, body + 4) == RESULT_SUCCESS => {
                let ours = le16(d, body + 2);
                if !waiting.iter().any(|w| w.handle == handle && w.cid == ours) {
                    waiting.push(Waiting { handle, cid: ours, since: now });
                }
            }
            // Destination CID: ours
            CONFIGURE_REQUEST if incoming && len >= 2 => {
                let ours = le16(d, body);
                waiting.retain(|w| !(w.handle == handle && w.cid == ours));
            }
            // Destination CID, source CID: ours is the source when we send
            // it, the destination when the remote does
            DISCONNECTION_REQUEST if len >= 4 => {
                let ours = if incoming { le16(d, body) } else { le16(d, body + 2) };
                waiting.retain(|w| !(w.handle == handle && w.cid == ours));
            }
            _ => {}
        }
        off = body + len;
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn acl(handle: u16, sig: &[u8]) -> Vec<u8> {
        let l2_len = sig.len() as u16;
        let mut p = Vec::new();
        p.extend_from_slice(&(handle | 0x2000).to_le_bytes());
        p.extend_from_slice(&(l2_len + 4).to_le_bytes());
        p.extend_from_slice(&l2_len.to_le_bytes());
        p.extend_from_slice(&SIGNALING_CID.to_le_bytes());
        p.extend_from_slice(sig);
        p
    }

    fn connection_response(id: u8, theirs: u16, ours: u16, result: u16) -> Vec<u8> {
        let mut s = vec![CONNECTION_RESPONSE, id, 8, 0];
        for v in [theirs, ours, result, 0] {
            s.extend_from_slice(&v.to_le_bytes());
        }
        s
    }

    fn configure_request(id: u8, ours: u16) -> Vec<u8> {
        let mut s = vec![CONFIGURE_REQUEST, id, 4, 0];
        s.extend_from_slice(&ours.to_le_bytes());
        s.extend_from_slice(&[0, 0]);
        s
    }

    #[test]
    fn accepted_channel_waits_for_the_configure_request() {
        // The capture: Connection Response for SDP, then nothing
        let t0 = Instant::now();
        let mut w = Vec::new();
        track(&mut w, HCI_ACL_DATA_PACKET, true, &acl(0x100, &connection_response(2, 0x40, 0x80, 0)), t0);
        assert_eq!(w, vec![Waiting { handle: 0x100, cid: 0x80, since: t0 }]);
        // Ours to the remote and one for another channel change nothing
        let later = t0 + Duration::from_millis(30);
        track(&mut w, HCI_ACL_DATA_PACKET, false, &acl(0x100, &configure_request(3, 0x40)), later);
        track(&mut w, HCI_ACL_DATA_PACKET, true, &acl(0x100, &configure_request(4, 0x81)), later);
        assert_eq!(w.len(), 1);
        track(&mut w, HCI_ACL_DATA_PACKET, true, &acl(0x100, &configure_request(4, 0x80)), later);
        assert!(w.is_empty());
    }

    #[test]
    fn refused_and_pending_responses_are_not_tracked() {
        let mut w = Vec::new();
        let now = Instant::now();
        track(&mut w, HCI_ACL_DATA_PACKET, true, &acl(0x100, &connection_response(2, 0, 0x80, 0x0002)), now);
        track(&mut w, HCI_ACL_DATA_PACKET, true, &acl(0x100, &connection_response(2, 0, 0x80, 0x0001)), now);
        // One we sent: the remote opened the channel
        track(&mut w, HCI_ACL_DATA_PACKET, false, &acl(0x100, &connection_response(2, 0x80, 0x40, 0)), now);
        assert!(w.is_empty());
    }

    #[test]
    fn closing_the_channel_or_the_link_ends_the_wait() {
        let now = Instant::now();
        let mut w = Vec::new();
        track(&mut w, HCI_ACL_DATA_PACKET, true, &acl(0x100, &connection_response(2, 0x40, 0x80, 0)), now);
        track(&mut w, HCI_ACL_DATA_PACKET, true, &acl(0x100, &connection_response(3, 0x41, 0x81, 0)), now);
        track(&mut w, HCI_ACL_DATA_PACKET, true, &acl(0x101, &connection_response(4, 0x40, 0x80, 0)), now);
        // Ours: destination 0x40, source 0x80
        track(
            &mut w,
            HCI_ACL_DATA_PACKET,
            false,
            &acl(0x100, &[DISCONNECTION_REQUEST, 5, 4, 0, 0x40, 0, 0x80, 0]),
            now,
        );
        // The remote's: destination 0x81 (ours)
        track(&mut w, HCI_ACL_DATA_PACKET, true, &acl(0x100, &[DISCONNECTION_REQUEST, 6, 4, 0, 0x81, 0, 0x41, 0]), now);
        assert_eq!(w.len(), 1);
        track(&mut w, HCI_EVENT_PACKET, true, &[EVENT_DISCONNECTION_COMPLETE, 4, 0, 0x01, 0x01, 0x16], now);
        assert!(w.is_empty());

        track(&mut w, HCI_ACL_DATA_PACKET, true, &acl(0x100, &connection_response(2, 0x40, 0x80, 0)), now);
        assert!(concerns(HCI_COMMAND_DATA_PACKET, false, &[0x03, 0x0C, 0x00]));
        track(&mut w, HCI_COMMAND_DATA_PACKET, false, &[0x03, 0x0C, 0x00], now);
        assert!(w.is_empty());
    }

    #[test]
    fn media_and_fragments_are_ignored() {
        let now = Instant::now();
        let mut w = Vec::new();
        let mut media = acl(0x100, &connection_response(2, 0x40, 0x80, 0));
        media[6] = 0x41;
        assert!(!concerns(HCI_ACL_DATA_PACKET, true, &media));
        track(&mut w, HCI_ACL_DATA_PACKET, true, &media, now);
        let mut cont = acl(0x100, &connection_response(2, 0x40, 0x80, 0));
        cont[1] = 0x11;
        track(&mut w, HCI_ACL_DATA_PACKET, true, &cont, now);
        assert!(w.is_empty());
    }
}
