//! Developer replay of captured vendor-codec frames (Game Mode's
//! vendor codec) in place of the encoder (le-game-codec's encoder
//! otherwise): a stream planned with a vendor preset sends the frames a real
//! source sent, as tools/emu/lea_probe.py saved them (`sdus-*-rx.bin`, one file per
//! CIS: u16 length, u32 timestamp in us, the SDU; all little endian). This
//! checks the transport (Config Codec, QoS, CIS timing) on real headphones
//! before an encoder exists.
//!
//! The files are aligned by their timestamps (one controller clock for the
//! whole CIG) on the SDU interval: an SDU lost or empty in the capture
//! repeats the frame two intervals back (the same frame kind), so left and
//! right stay in step. The replay loops. A stream with a vendor preset
//! sends it from the SDU queue itself ([`crate::sdu_queue::SduQueue::set_feed`]):
//! one frame per SDU interval, no silence.

use std::path::Path;
use std::sync::{Arc, Mutex};

/// Frames per channel, aligned: frame k of every channel is the same SDU
/// interval
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VendorReplay {
    /// Per channel (the files in order: left, then right), every frame
    /// the same length
    pub channels: Vec<Vec<Vec<u8>>>,
}

impl VendorReplay {
    /// The channel's quietest frame, for the silence the stream sends before
    /// audio and on an underrun: zeros are no game codec frame (BNC500
    /// restarted on them). The game codec: blocks of 36 bytes (one channel) or
    /// 41 bytes (joint stereo), each with 4-bit scale factors from byte 2;
    /// the frame with the smallest sum over bytes 2-5.
    pub fn quietest(&self, channel: usize) -> &[u8] {
        let ch = &self.channels[channel.min(self.channels.len() - 1)];
        let loudness = |f: &Vec<u8>| -> u32 {
            let block = if f.len().is_multiple_of(41) && !f.len().is_multiple_of(36) { 41 } else { 36 };
            f.chunks(block)
                .map(|b| b.iter().skip(2).take(4).map(|&x| u32::from(x >> 4) + u32::from(x & 15)).sum::<u32>())
                .sum()
        };
        ch.iter().min_by_key(|f| loudness(f)).map_or(&[], |f| f.as_slice())
    }
}

static REPLAY: Mutex<Option<Arc<VendorReplay>>> = Mutex::new(None);

/// Empty SDUs sent ahead of the replay (SDU intervals): the reference dongle sends
/// 0-byte SDUs until audio plays
static LEAD: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Sets how many empty SDU intervals come before the replay's frames
pub fn set_lead(intervals: usize) {
    LEAD.store(intervals, std::sync::atomic::Ordering::Relaxed);
}

/// Sets the replay for the next vendor-codec streams (None: none)
pub fn set(replay: Option<VendorReplay>) {
    *REPLAY.lock().unwrap_or_else(|e| e.into_inner()) = replay.map(Arc::new);
}

/// The replay set with [`set`]
pub fn get() -> Option<Arc<VendorReplay>> {
    REPLAY.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// The SDU sets a stream with a vendor preset sends from the replay (see
/// [`crate::sdu_queue::SduQueue::set_feed`]): per CIS with a sink
/// direction, its channels' frames by ascending location (left: the first
/// file, right: the second). None: no vendor preset or no replay.
pub fn feed_for(plan: &crate::plan::StreamPlan) -> Option<Vec<crate::sdu_queue::SduSet>> {
    plan.preset.vendor?;
    let r = get()?;
    let last = r.channels.len().checked_sub(1)?;
    let n = r.channels.iter().map(|c| c.len()).min()?;
    let cis: Vec<Vec<usize>> = plan
        .sink_cis()
        .map(|c| {
            let mut locs: Vec<u32> = c.channels.iter().map(|ch| ch.allocation).collect();
            locs.sort_unstable();
            locs.iter().map(|&l| usize::from(l & crate::defs::LOCATION_FRONT_RIGHT != 0).min(last)).collect()
        })
        .collect();
    let lead = LEAD.load(std::sync::atomic::Ordering::Relaxed);
    let empty = std::iter::repeat_n(vec![Vec::new(); cis.len()], lead);
    let frames = (0..n)
        .map(|k| cis.iter().map(|chs| chs.iter().flat_map(|&c| r.channels[c][k].iter().copied()).collect()).collect());
    Some(empty.chain(frames).collect())
}

/// One SDU of a capture file: its timestamp (us) and bytes
type Sdu = (u32, Vec<u8>);

/// Parses a lea_probe SDU file
pub fn parse_sdus(data: &[u8]) -> Result<Vec<Sdu>, String> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() {
        let Some(head) = data.get(pos..pos + 6) else {
            return Err(format!("an SDU header cut short at byte {pos}"));
        };
        let len = usize::from(u16::from_le_bytes([head[0], head[1]]));
        let stamp = u32::from_le_bytes([head[2], head[3], head[4], head[5]]);
        let Some(sdu) = data.get(pos + 6..pos + 6 + len) else {
            return Err(format!("an SDU of {len} bytes cut short at byte {pos}"));
        };
        out.push((stamp, sdu.to_vec()));
        pos += 6 + len;
    }
    Ok(out)
}

/// The channels' SDUs on one grid of `interval_us`, from the latest first
/// frame to the earliest last one; `frame_len` bytes each (other lengths
/// count as lost)
pub fn align(files: &[Vec<Sdu>], interval_us: u32, frame_len: usize) -> Result<VendorReplay, String> {
    if files.is_empty() || interval_us == 0 {
        return Err("no capture".into());
    }
    let good =
        |f: &Vec<Sdu>| -> Vec<(u32, Vec<u8>)> { f.iter().filter(|(_, d)| d.len() == frame_len).cloned().collect() };
    let frames: Vec<Vec<Sdu>> = files.iter().map(good).collect();
    for (i, f) in frames.iter().enumerate() {
        if f.is_empty() {
            return Err(format!("channel {}: no SDU of {frame_len} bytes", i + 1));
        }
    }
    let start = frames.iter().map(|f| f[0].0).max().unwrap_or(0);
    let end = frames.iter().map(|f| f[f.len() - 1].0).min().unwrap_or(0);
    if end <= start {
        return Err("the channels' captures do not overlap in time".into());
    }
    let steps = ((end - start) / interval_us) as usize + 1;
    let half = interval_us / 2;
    let mut channels = Vec::with_capacity(frames.len());
    for f in &frames {
        let mut out: Vec<Vec<u8>> = Vec::with_capacity(steps);
        let mut i = 0usize;
        // The first step has a frame (start is every channel's first or later)
        let mut last = f[0].1.clone();
        for k in 0..steps {
            let t = start + k as u32 * interval_us;
            while i < f.len() && f[i].0 + half < t {
                i += 1;
            }
            let frame = match f.get(i).filter(|(stamp, _)| stamp.abs_diff(t) <= half) {
                Some((_, d)) => d.clone(),
                // Lost: the frame two intervals back (the game codec alternates
                // its frame kind, 288 / 312 samples, SDU by SDU)
                None if k >= 2 => out[k - 2].clone(),
                None => last.clone(),
            };
            last = frame.clone();
            out.push(frame);
        }
        channels.push(out);
    }
    Ok(VendorReplay { channels })
}

/// Reads the capture files (left first)
fn read(paths: &[&Path]) -> Result<Vec<Vec<Sdu>>, String> {
    paths
        .iter()
        .map(|p| {
            let data = std::fs::read(p).map_err(|e| format!("{}: {e}", p.display()))?;
            parse_sdus(&data).map_err(|e| format!("{}: {e}", p.display()))
        })
        .collect()
}

/// Reads and aligns the capture files (left first)
pub fn load(paths: &[&Path], interval_us: u32, frame_len: usize) -> Result<VendorReplay, String> {
    align(&read(paths)?, interval_us, frame_len)
}

/// A Game Mode capture aligned as the form its frames have, with that
/// form's preset: joint stereo (205 octets per 5 ms, one file), else the
/// one-channel form (108 octets per 6.25 ms, a file per earbud)
pub fn align_game(files: &[Vec<Sdu>]) -> Result<(VendorReplay, crate::presets::StreamPreset), String> {
    let mut why = Vec::new();
    for p in crate::presets::game_presets() {
        match align(files, p.sdu_interval_us(), usize::from(p.octets)) {
            Ok(r) => return Ok((r, p)),
            Err(e) => why.push(format!("{}: {e}", p.name)),
        }
    }
    Err(why.join("; "))
}

/// Reads the capture files (left first) and aligns them with [`align_game`]
pub fn load_game(paths: &[&Path]) -> Result<(VendorReplay, crate::presets::StreamPreset), String> {
    align_game(&read(paths)?)
}

/// A stream's position in the replay
pub struct ReplayCursor {
    replay: Arc<VendorReplay>,
    pos: usize,
}

impl ReplayCursor {
    pub fn new(replay: Arc<VendorReplay>) -> ReplayCursor {
        ReplayCursor { replay, pos: 0 }
    }

    /// The current frame of a channel (a channel past the files: the last
    /// file's)
    pub fn frame(&self, channel: usize) -> &[u8] {
        let chans = &self.replay.channels;
        let ch = &chans[channel.min(chans.len() - 1)];
        &ch[self.pos % ch.len()]
    }

    pub fn advance(&mut self) {
        self.pos += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(sdus: &[(u32, u8, usize)]) -> Vec<u8> {
        let mut out = Vec::new();
        for &(t, b, n) in sdus {
            out.extend_from_slice(&(n as u16).to_le_bytes());
            out.extend_from_slice(&t.to_le_bytes());
            out.extend(std::iter::repeat_n(b, n));
        }
        out
    }

    #[test]
    fn channels_line_up_by_time_and_a_lost_sdu_repeats_the_last_frame() {
        // Left from 0 us, right from 6250 us; left loses its third SDU
        let l = parse_sdus(&file(&[(0, 1, 4), (6250, 2, 4), (12500, 0, 0), (18750, 4, 4), (25000, 5, 4)])).unwrap();
        let r = parse_sdus(&file(&[(0, 0, 0), (6300, 12, 4), (12450, 13, 4), (18800, 14, 4)])).unwrap();
        let rep = align(&[l, r], 6250, 4).unwrap();
        let firsts = |c: &Vec<Vec<u8>>| c.iter().map(|f| f[0]).collect::<Vec<_>>();
        assert_eq!(firsts(&rep.channels[0]), [2, 2, 4]);
        assert_eq!(firsts(&rep.channels[1]), [12, 13, 14]);
    }

    #[test]
    fn the_quietest_frame_has_the_smallest_scale_factors() {
        let frame = |sf: u8| {
            let mut f = vec![0xEEu8; 108];
            for b in f.chunks_mut(36) {
                b[2..6].fill(sf);
            }
            f
        };
        let rep = VendorReplay { channels: vec![vec![frame(0x77), frame(0x21), frame(0x99)]] };
        assert_eq!(rep.quietest(0), frame(0x21).as_slice());
        assert_eq!(rep.quietest(5), frame(0x21).as_slice());
    }

    #[test]
    fn a_lost_sdu_later_on_repeats_the_frame_of_its_kind() {
        let l = parse_sdus(&file(&[(0, 1, 4), (6250, 2, 4), (12500, 3, 4), (18750, 0, 0), (25000, 5, 4)])).unwrap();
        let rep = align(&[l], 6250, 4).unwrap();
        let firsts: Vec<u8> = rep.channels[0].iter().map(|f| f[0]).collect();
        assert_eq!(firsts, [1, 2, 3, 2, 5]);
    }

    #[test]
    fn a_game_mode_capture_is_aligned_as_the_form_its_frames_have() {
        // One file of 205-octet frames every 5 ms: joint stereo
        let joint = parse_sdus(&file(&[(0, 1, 205), (5000, 2, 205), (10000, 3, 205)])).unwrap();
        let (rep, p) = align_game(&[joint]).unwrap();
        assert_eq!((p.name.as_str(), rep.channels.len(), rep.channels[0].len()), (crate::presets::GAME, 1, 3));
        // A file per earbud, 108-octet frames every 6.25 ms: the one-channel form
        let l = parse_sdus(&file(&[(0, 1, 108), (6250, 2, 108), (12500, 3, 108)])).unwrap();
        let r = parse_sdus(&file(&[(40, 11, 108), (6290, 12, 108), (12540, 13, 108)])).unwrap();
        let (rep, p) = align_game(&[l, r]).unwrap();
        assert_eq!((p.name.as_str(), p.sdu_interval_us(), rep.channels.len()), (crate::presets::GAME_TWS, 6250, 2));
        // From the later first frame to the earlier last one
        assert_eq!(rep.channels[1].iter().map(|f| f[0]).collect::<Vec<_>>(), [11, 12]);
        // Neither: both forms' reasons
        let other = parse_sdus(&file(&[(0, 1, 40), (10000, 2, 40)])).unwrap();
        let why = align_game(&[other]).unwrap_err();
        assert!(why.contains("205 bytes") && why.contains("108 bytes"), "{why}");
    }

    #[test]
    fn a_cut_file_is_an_error() {
        let mut f = file(&[(0, 1, 4)]);
        f.pop();
        assert!(parse_sdus(&f).is_err());
        assert!(align(&[Vec::new()], 6250, 4).is_err());
    }
}
