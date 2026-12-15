//! Holds back ACL data that reaches the host before the Connection Complete
//! of its link (issue #662).
//!
//! Over USB, events and ACL data come on different endpoints, so their order
//! can change on the way to the host. A device that sends right after the
//! link came up on its side (earbuds reading our GATT server, or indicating
//! Service Changed) can have that packet delivered first. BTstack does not
//! know the handle yet and drops the packet; the device never gets its
//! answer.
//!
//! ACL data for a handle BTstack has no connection for waits until an event
//! has made the connection known, or [`HOLD_LIMIT_MS`] pass. BTstack then
//! gets the packets in the order they came.

use std::collections::VecDeque;

/// Longest a packet is held; the Connection Complete came about 4 ms late in
/// the captures
pub(crate) const HOLD_LIMIT_MS: u32 = 200;
/// More held packets than this: something else is wrong, deliver them
const MAX_HELD: usize = 32;

#[derive(Default)]
pub(crate) struct EarlyAcl {
    /// ACL packets held back, in arrival order
    held: VecDeque<Vec<u8>>,
}

impl EarlyAcl {
    /// Whether this received ACL packet has to wait: BTstack has no
    /// connection for its handle (`known`). Held ones are kept here.
    pub fn hold(&mut self, p: &[u8], known: impl Fn(u16) -> bool) -> bool {
        let Some(handle) = acl_handle(p) else { return false };
        // Behind a held one of its link: keeps its place
        let behind = self.held.iter().any(|a| acl_handle(a) == Some(handle));
        if !behind && known(handle) {
            return false;
        }
        self.held.push_back(p.to_vec());
        true
    }

    /// Whether anything is held and the timer runs
    pub fn holding(&self) -> bool {
        !self.held.is_empty()
    }

    /// Too many held: deliver all
    pub fn overfull(&self) -> bool {
        self.held.len() > MAX_HELD
    }

    /// The held packets whose connection BTstack knows now, in order (all of
    /// them with `all`, after the time limit)
    pub fn release(&mut self, all: bool, known: impl Fn(u16) -> bool) -> Vec<Vec<u8>> {
        if all {
            return self.held.drain(..).collect();
        }
        let (out, keep): (Vec<_>, Vec<_>) = self.held.drain(..).partition(|a| acl_handle(a).is_none_or(&known));
        self.held = keep.into();
        out
    }
}

fn acl_handle(p: &[u8]) -> Option<u16> {
    (p.len() >= 4).then(|| u16::from_le_bytes([p[0], p[1]]) & 0x0FFF)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An ATT PDU on the fixed channel
    fn att(handle: u16, pdu: &[u8]) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&(handle | 0x2000).to_le_bytes());
        p.extend_from_slice(&((4 + pdu.len()) as u16).to_le_bytes());
        p.extend_from_slice(&(pdu.len() as u16).to_le_bytes());
        p.extend_from_slice(&4u16.to_le_bytes());
        p.extend_from_slice(pdu);
        p
    }

    #[test]
    fn data_waits_for_its_connection() {
        // The captures: a read of Server Supported Features, or a Service
        // Changed indication, about 4 ms before the LE Connection Complete
        let mut e = EarlyAcl::default();
        let read = att(0x040, &[0x08, 0x01, 0x00, 0xFF, 0xFF, 0x3A, 0x2B]);
        let indication = att(0x040, &[0x1D, 0x03, 0x00, 0x01, 0x00, 0xFF, 0xFF]);
        assert!(e.hold(&read, |_| false));
        assert!(e.hold(&indication, |_| false));
        assert!(e.holding());
        // An event that is not the link's Connection Complete
        assert!(e.release(false, |_| false).is_empty());
        assert_eq!(e.release(false, |h| h == 0x040), vec![read, indication]);
        assert!(!e.holding());
    }

    #[test]
    fn known_links_pass() {
        let mut e = EarlyAcl::default();
        assert!(!e.hold(&att(0x040, &[0x0A, 1, 0]), |h| h == 0x040));
        assert!(!e.hold(&[0x40], |_| false), "too short for a handle");
        assert!(!e.holding());
    }

    #[test]
    fn only_the_connected_link_is_released_and_order_is_kept() {
        let mut e = EarlyAcl::default();
        let (a1, b1, a2) = (att(0x040, &[1]), att(0x041, &[2]), att(0x040, &[3]));
        assert!(e.hold(&a1, |_| false));
        assert!(e.hold(&b1, |_| false));
        // Its link known by now, but one of it still held: behind that one
        assert!(e.hold(&a2, |h| h == 0x040));
        assert_eq!(e.release(false, |h| h == 0x040), vec![a1, a2]);
        assert!(e.holding());
        assert_eq!(e.release(false, |h| h == 0x041), vec![b1]);
    }

    #[test]
    fn time_limit_and_too_many_give_up() {
        let mut e = EarlyAcl::default();
        e.hold(&att(0x040, &[1]), |_| false);
        assert_eq!(e.release(true, |_| false).len(), 1);
        assert!(!e.holding());

        for _ in 0..=MAX_HELD {
            assert!(!e.overfull());
            e.hold(&att(0x040, &[1]), |_| false);
        }
        assert!(e.overfull());
    }
}
