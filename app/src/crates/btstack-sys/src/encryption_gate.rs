//! Holds back a device's L2CAP channel request that reaches the host before
//! the Encryption Change of its link (issue #602).
//!
//! Over USB, events and ACL data come on different endpoints, so their order
//! can change on the way to the host. Headphones that open RFCOMM right
//! after encryption came up on their side can have that request delivered
//! first. BTstack then sees a request for a service other than SDP on a link
//! without encryption and, as Security Mode 4 says, drops the link with
//! Authentication Failure: a good link key looks refused.
//!
//! While a link authenticates (we asked for it, or the controller asked for
//! its link key), such a request and anything after it on that link wait
//! until BTstack knows the link's encryption key size (it reads it after the
//! Encryption Change, and its check uses it), a failed Authentication
//! Complete or the link's Disconnection Complete has been delivered, or
//! [`HOLD_LIMIT_MS`] pass.

use std::collections::VecDeque;

/// Longest a request is held; the Encryption Change came 0.3 ms late in the
/// capture
pub(crate) const HOLD_LIMIT_MS: u32 = 200;
/// More held packets than this: something else is wrong, deliver them
const MAX_HELD: usize = 32;

const HCI_EVENT_DISCONNECTION_COMPLETE: u8 = 0x05;
const HCI_EVENT_CONNECTION_COMPLETE: u8 = 0x03;
const HCI_EVENT_AUTHENTICATION_COMPLETE: u8 = 0x06;
const HCI_EVENT_LINK_KEY_REQUEST: u8 = 0x17;
const OPCODE_AUTHENTICATION_REQUESTED: u16 = 0x0411;
const OPCODE_SET_CONNECTION_ENCRYPTION: u16 = 0x0413;
const OPCODE_RESET: u16 = 0x0C03;
const SIGNALING_CID: u16 = 0x0001;
const CONNECTION_REQUEST: u8 = 0x02;
const PSM_SDP: u16 = 0x0001;

fn le16(p: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([p[at], p[at + 1]])
}

#[derive(Default)]
pub(crate) struct Gate {
    /// Classic links: handle and device address
    links: Vec<(u16, [u8; 6])>,
    /// Links authenticating, not encrypted yet
    waiting: Vec<u16>,
    /// ACL packets held back, in arrival order
    held: VecDeque<Vec<u8>>,
}

impl Gate {
    /// An HCI command we send
    pub fn on_command(&mut self, p: &[u8]) {
        if p.len() < 3 {
            return;
        }
        match le16(p, 0) {
            OPCODE_AUTHENTICATION_REQUESTED if p.len() >= 5 => self.wait_for(le16(p, 3) & 0x0FFF),
            OPCODE_SET_CONNECTION_ENCRYPTION if p.len() >= 6 && p[5] != 0 => self.wait_for(le16(p, 3) & 0x0FFF),
            OPCODE_RESET => *self = Gate::default(),
            _ => {}
        }
    }

    fn wait_for(&mut self, handle: u16) {
        if !self.waiting.contains(&handle) {
            self.waiting.push(handle);
        }
    }

    /// A received event, before it is delivered
    pub fn on_event(&mut self, p: &[u8]) {
        if p.len() < 2 {
            return;
        }
        let done = |p: &[u8], at: usize| (p.len() >= at + 2).then(|| le16(p, at) & 0x0FFF);
        let finished = match p[0] {
            HCI_EVENT_CONNECTION_COMPLETE if p.len() >= 12 && p[2] == 0 => {
                let handle = le16(p, 3) & 0x0FFF;
                let mut addr = [0u8; 6];
                addr.copy_from_slice(&p[5..11]);
                self.links.retain(|&(h, _)| h != handle);
                self.links.push((handle, addr));
                None
            }
            HCI_EVENT_LINK_KEY_REQUEST if p.len() >= 8 => {
                if let Some(&(handle, _)) = self.links.iter().find(|(_, a)| a[..] == p[2..8]) {
                    self.wait_for(handle);
                }
                None
            }
            // A good one is followed by encryption: keep waiting
            HCI_EVENT_AUTHENTICATION_COMPLETE if p.len() >= 3 && p[2] != 0 => done(p, 3),
            HCI_EVENT_DISCONNECTION_COMPLETE if p.len() >= 3 && p[2] == 0 => {
                let handle = done(p, 3);
                if let Some(h) = handle {
                    self.links.retain(|&(l, _)| l != h);
                }
                handle
            }
            _ => None,
        };
        if let Some(handle) = finished {
            self.waiting.retain(|&h| h != handle);
        }
    }

    /// After an event was delivered: links whose encryption key size BTstack
    /// knows now (`key_size`) stop waiting
    pub fn settle(&mut self, key_size: impl Fn(u16) -> u8) {
        self.waiting.retain(|&h| key_size(h) == 0);
    }

    /// Whether this received ACL packet has to wait. Held ones are kept here.
    pub fn hold(&mut self, p: &[u8]) -> bool {
        let Some(handle) = acl_handle(p) else { return false };
        if !self.waiting.contains(&handle) {
            return false;
        }
        let behind = self.held.iter().any(|a| acl_handle(a) == Some(handle));
        if !behind && !is_protected_request(p) {
            return false;
        }
        self.held.push_back(p.to_vec());
        true
    }

    /// Whether a link waits for its encryption
    pub fn waiting_any(&self) -> bool {
        !self.waiting.is_empty()
    }

    /// Whether anything is held and the timer runs
    pub fn holding(&self) -> bool {
        !self.held.is_empty()
    }

    /// Too many held: deliver all
    pub fn overfull(&self) -> bool {
        self.held.len() > MAX_HELD
    }

    /// The held packets of links no longer waiting, in order (all of them
    /// with `all`, after the time limit). Links given up on stop waiting.
    pub fn release(&mut self, all: bool) -> Vec<Vec<u8>> {
        if all {
            self.waiting.clear();
            return self.held.drain(..).collect();
        }
        let waiting = &self.waiting;
        let (out, keep): (Vec<_>, Vec<_>) =
            self.held.drain(..).partition(|a| acl_handle(a).is_none_or(|h| !waiting.contains(&h)));
        self.held = keep.into();
        out
    }
}

fn acl_handle(p: &[u8]) -> Option<u16> {
    (p.len() >= 4).then(|| le16(p, 0) & 0x0FFF)
}

/// An L2CAP Connection Request for a service other than SDP, in the first
/// fragment of a frame on the signaling channel: what BTstack refuses on a
/// link without encryption
fn is_protected_request(p: &[u8]) -> bool {
    if p.len() < 8 || (p[1] >> 4) & 0x03 == 0x01 || le16(p, 6) != SIGNALING_CID {
        return false;
    }
    let d = &p[8..];
    let mut off = 0;
    while off + 4 <= d.len() {
        let (code, len) = (d[off], le16(d, off + 2) as usize);
        if code == CONNECTION_REQUEST && off + 6 <= d.len() && le16(d, off + 4) != PSM_SDP {
            return true;
        }
        off += 4 + len;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADDR: [u8; 6] = [1, 2, 3, 4, 5, 6];

    fn connection_complete(handle: u16) -> Vec<u8> {
        let mut p = vec![HCI_EVENT_CONNECTION_COMPLETE, 11, 0];
        p.extend_from_slice(&handle.to_le_bytes());
        p.extend_from_slice(&ADDR);
        p.extend_from_slice(&[1, 0]);
        p
    }

    fn connection_request(handle: u16, psm: u16) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&(handle | 0x2000).to_le_bytes());
        p.extend_from_slice(&12u16.to_le_bytes());
        p.extend_from_slice(&8u16.to_le_bytes());
        p.extend_from_slice(&SIGNALING_CID.to_le_bytes());
        p.extend_from_slice(&[CONNECTION_REQUEST, 3, 4, 0]);
        p.extend_from_slice(&psm.to_le_bytes());
        p.extend_from_slice(&0x0040u16.to_le_bytes());
        p
    }

    fn data(handle: u16) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&(handle | 0x2000).to_le_bytes());
        p.extend_from_slice(&6u16.to_le_bytes());
        p.extend_from_slice(&2u16.to_le_bytes());
        p.extend_from_slice(&0x0041u16.to_le_bytes());
        p.extend_from_slice(&[0xAA, 0xBB]);
        p
    }

    fn auth_requested(handle: u16) -> Vec<u8> {
        let mut p = OPCODE_AUTHENTICATION_REQUESTED.to_le_bytes().to_vec();
        p.push(2);
        p.extend_from_slice(&handle.to_le_bytes());
        p
    }

    #[test]
    fn rfcomm_request_waits_for_the_encryption_change() {
        // The capture: authentication of ours, the device's RFCOMM request
        // 0.3 ms before the Encryption Change
        let mut g = Gate::default();
        g.on_event(&connection_complete(0x100));
        g.on_command(&auth_requested(0x100));
        let request = connection_request(0x100, 0x0003);
        assert!(g.hold(&request));
        assert!(g.hold(&data(0x100)), "what follows keeps its order");
        // Encryption Change delivered, key size not read yet
        g.settle(|_| 0);
        assert!(g.release(false).is_empty());
        // Read Encryption Key Size answered
        g.settle(|h| if h == 0x100 { 16 } else { 0 });
        assert_eq!(g.release(false), vec![request, data(0x100)]);
        assert!(!g.holding());
        // Encrypted now: nothing waits any more
        assert!(!g.hold(&connection_request(0x100, 0x0019)));
    }

    #[test]
    fn link_key_request_of_the_controller_starts_the_wait() {
        let mut g = Gate::default();
        g.on_event(&connection_complete(0x100));
        let mut lkr = vec![HCI_EVENT_LINK_KEY_REQUEST, 6];
        lkr.extend_from_slice(&ADDR);
        g.on_event(&lkr);
        assert!(g.hold(&connection_request(0x100, 0x0019)));
    }

    #[test]
    fn sdp_other_links_and_unauthenticated_links_pass() {
        let mut g = Gate::default();
        g.on_event(&connection_complete(0x100));
        // Not authenticating yet: BTstack itself asks for security
        assert!(!g.hold(&connection_request(0x100, 0x0003)));
        g.on_command(&auth_requested(0x100));
        assert!(!g.hold(&connection_request(0x100, PSM_SDP)));
        assert!(!g.hold(&data(0x100)));
        assert!(!g.hold(&connection_request(0x101, 0x0003)));
        assert!(!g.holding());
    }

    #[test]
    fn failed_authentication_and_disconnection_release() {
        let mut g = Gate::default();
        g.on_event(&connection_complete(0x100));
        g.on_command(&auth_requested(0x100));
        g.hold(&connection_request(0x100, 0x0003));
        // A good one: encryption follows, keep holding
        g.on_event(&[HCI_EVENT_AUTHENTICATION_COMPLETE, 3, 0, 0x00, 0x01]);
        assert!(g.release(false).is_empty());
        g.on_event(&[HCI_EVENT_AUTHENTICATION_COMPLETE, 3, 0x05, 0x00, 0x01]);
        assert_eq!(g.release(false).len(), 1);

        g.on_command(&auth_requested(0x100));
        g.hold(&connection_request(0x100, 0x0003));
        g.on_event(&[HCI_EVENT_DISCONNECTION_COMPLETE, 4, 0, 0x00, 0x01, 0x13]);
        assert_eq!(g.release(false).len(), 1);
    }

    #[test]
    fn time_limit_and_reset_give_up() {
        let mut g = Gate::default();
        g.on_event(&connection_complete(0x100));
        g.on_command(&auth_requested(0x100));
        g.hold(&connection_request(0x100, 0x0003));
        assert_eq!(g.release(true).len(), 1);
        assert!(!g.hold(&connection_request(0x100, 0x0003)), "given up: no more waiting");

        g.on_command(&auth_requested(0x100));
        g.on_command(&OPCODE_RESET.to_le_bytes().iter().copied().chain([0]).collect::<Vec<_>>());
        assert!(!g.hold(&connection_request(0x100, 0x0003)));
    }
}
