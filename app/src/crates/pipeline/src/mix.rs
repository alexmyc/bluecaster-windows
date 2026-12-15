//! The broadcast mixer (Auracast, developer mode), after MatrixMixer: the
//! output lanes (front left / right, rear left / right) are a matrix of the
//! input speakers, S' = M S, a column per input speaker and a row per
//! output. "Auto" computes the matrix from the input's speakers and a few
//! levels (centre, LFE, surround; optionally normalized so no row sums
//! above 1), else it is set cell by cell. Each output also has a delay (0
//! to [`MAX_DELAY_MS`], fractional: linear interpolation between samples)
//! and can be inverted. Auto sends the LFE to the outputs marked full range
//! (the fronts unless set). Solo and mute, per input and per output, are
//! for listening tests: the matrix stays as set, only what is heard
//! changes ([`heard_matrix`]).
//!
//! A 2.1 broadcast ([`Outputs::Sub`]) sends the third and fourth outputs
//! to a subwoofer: auto gives them what the fronts get, and a crossover
//! (Linkwitz-Riley, 24 dB per octave: two Butterworth sections) low passes
//! them and high passes the fronts at [`MixSettings::crossover_hz`], each
//! side on its own (the subwoofer gets the low end of the left and of the
//! right, and may mix them itself). With a mono subwoofer
//! ([`Outputs::SubMono`], [`Outputs::Center`]) the fourth output is the low
//! end of left and right together; 3.1 ([`Outputs::Center`]) has the
//! centre on the third output, high passed as the fronts.
//!
//! The control side sets [`MixSettings`] on a [`MixHandle`]; the encode
//! thread's [`Mixer`] takes them from its next block, without stopping the
//! broadcast (as the playback EQ). Nothing on the encode thread allocates
//! once the mixer is built.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use dsp::biquad::{Biquad, Coeffs};

use crate::eq::{EqHandle, EqProcessor, EqSettings};
use le_audio::plan::ChannelSource;

use crate::le::speaker::*;
use crate::le::{LANES, MAX_INPUT, MINUS_3DB, speakers};

/// The input columns: a speaker each
pub const INPUTS: usize = 8;
/// The speaker bits of the columns, in column order
pub const INPUT_SPEAKERS: [u32; INPUTS] =
    [FRONT_LEFT, FRONT_RIGHT, FRONT_CENTER, LOW_FREQUENCY, BACK_LEFT, BACK_RIGHT, SIDE_LEFT, SIDE_RIGHT];
/// Column names, as the UI shows them
pub const INPUT_NAMES: [&str; INPUTS] = ["FL", "FR", "FC", "LFE", "BL", "BR", "SL", "SR"];
/// Row names (the lanes)
pub const OUTPUT_NAMES: [&str; LANES] = ["FL", "FR", "RL", "RR"];
/// Longest delay of an output
pub const MAX_DELAY_MS: f32 = 500.0;
/// Highest gain of a cell, either sign (+12 dB)
pub const MAX_GAIN: f32 = 4.0;
/// The crossover of a 2.1 broadcast (Hz): its range and default
pub const CROSSOVER_MIN_HZ: f32 = 40.0;
pub const CROSSOVER_MAX_HZ: f32 = 500.0;
pub const CROSSOVER_DEFAULT_HZ: f32 = 80.0;
/// The centre into both fronts (dB) unless set
pub const CENTER_DEFAULT_DB: f32 = -3.0;
/// The LFE into both fronts (dB) unless set
pub const LFE_DEFAULT_DB: f32 = -6.0;
/// The outputs auto sends the LFE to unless set: the fronts
pub const FULL_RANGE_DEFAULT: [bool; LANES] = [true, true, false, false];
/// The rear's and the centre's equalizers are the front's unless set apart
pub const EQ_AS_FRONT_DEFAULT: [bool; 4] = [false, true, true, false];
/// Stereo width: at most twice the difference between the sides
pub const WIDTH_MAX: f32 = 2.0;
/// Stereo width: where the low width gives way to the high one (Hz)
pub const WIDTH_SPLIT_MIN_HZ: f32 = 100.0;
pub const WIDTH_SPLIT_MAX_HZ: f32 = 2000.0;
pub const WIDTH_SPLIT_DEFAULT_HZ: f32 = 300.0;

/// What the four outputs (lanes) of a broadcast feed
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outputs {
    /// Only the fronts are sent: the rest folded into them
    Front,
    /// Front and rear speakers
    Rear,
    /// 2.1: the fronts, and the subwoofer's left and right on the third
    /// and fourth outputs
    Sub,
    /// 2.1, a mono subwoofer: the fronts, the subwoofer on the fourth
    /// output (the third unused)
    SubMono,
    /// 3.1: the fronts, the centre on the third output, a mono subwoofer
    /// on the fourth
    Center,
}

/// The equalizers of a broadcast's outputs: the fronts', the rear's, the
/// centre's (3.1) and the subwoofer's (2.1, 3.1)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EqGroup {
    Front,
    Rear,
    Center,
    Sub,
}

impl EqGroup {
    pub const ALL: [EqGroup; 4] = [EqGroup::Front, EqGroup::Rear, EqGroup::Center, EqGroup::Sub];

    pub fn index(self) -> usize {
        self as usize
    }
}

/// What a lane is to the crossover
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Band {
    /// As it is (no subwoofer, or unused)
    Full,
    /// A main speaker: high passed (unless full range)
    Main,
    /// The subwoofer: low passed
    Low,
}

impl Outputs {
    /// A subwoofer layout (the crossover runs)
    pub fn has_sub(self) -> bool {
        matches!(self, Outputs::Sub | Outputs::SubMono | Outputs::Center)
    }

    /// Each lane's equalizer (None: the lane is unused)
    pub fn eq_groups(self) -> [Option<EqGroup>; LANES] {
        use EqGroup::*;
        match self {
            Outputs::Front => [Some(Front), Some(Front), None, None],
            Outputs::Rear => [Some(Front), Some(Front), Some(Rear), Some(Rear)],
            Outputs::Sub => [Some(Front), Some(Front), Some(Sub), Some(Sub)],
            Outputs::SubMono => [Some(Front), Some(Front), None, Some(Sub)],
            Outputs::Center => [Some(Front), Some(Front), Some(Center), Some(Sub)],
        }
    }

    fn bands(self) -> [Band; LANES] {
        use Band::*;
        match self {
            Outputs::Front | Outputs::Rear => [Full; LANES],
            Outputs::Sub => [Main, Main, Low, Low],
            Outputs::SubMono => [Main, Main, Full, Low],
            Outputs::Center => [Main, Main, Main, Low],
        }
    }
}

/// The mixer's outputs for the channels a stream sends (`speakers`: it
/// mixes the four lanes, else only the fronts)
pub fn outputs_for(sources: impl Iterator<Item = ChannelSource>, speakers: bool) -> Outputs {
    if !speakers {
        return Outputs::Front;
    }
    let (mut center, mut mono_sub, mut sub) = (false, false, false);
    for s in sources {
        center |= s == ChannelSource::Center;
        mono_sub |= s == ChannelSource::SubMono;
        sub |= s.is_sub();
    }
    match (center, mono_sub, sub) {
        (true, _, _) => Outputs::Center,
        (_, true, _) => Outputs::SubMono,
        (_, _, true) => Outputs::Sub,
        _ => Outputs::Rear,
    }
}

/// A matrix: per output lane, the gain of each input column
pub type Matrix = [[f32; INPUTS]; LANES];

/// What the user set
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MixSettings {
    /// The matrix computed from the levels below (else `matrix` as set)
    pub auto: bool,
    /// Auto: the centre into both fronts (dB)
    pub center_db: f32,
    /// Auto: the LFE into both fronts (dB); with a subwoofer, into it alone
    pub lfe_db: f32,
    /// Auto: the back and side speakers (dB): into the rear outputs, or
    /// (a stream without rear outputs) into the fronts at a further -3 dB
    pub surround_db: f32,
    /// Auto: each row scaled down so its gains sum to 1 at most (no
    /// overflow, everything a little quieter)
    pub normalize: bool,
    /// The matrix when not auto
    pub matrix: Matrix,
    /// Per output: its delay (ms)
    pub delay_ms: [f32; LANES],
    /// Per output: polarity inverted
    pub invert: [bool; LANES],
    /// 2.1: where the subwoofer takes over (Hz): the fronts' high pass,
    /// and the subwoofer's low pass unless `sub_crossover_hz`
    pub crossover_hz: f32,
    /// 2.1: the subwoofer's low pass apart from the fronts' high pass (Hz);
    /// None: at `crossover_hz` (the two sum flat only there)
    pub sub_crossover_hz: Option<f32>,
    /// 2.1: the fronts play the full range (no high pass), for speakers
    /// with a low end of their own
    pub mains_full_range: bool,
    /// Auto without a subwoofer: per output, the LFE goes to it (at
    /// `lfe_db`)
    pub full_range: [bool; LANES],
    /// Stereo width of each pair of outputs (FL FR, and RL RR when they are
    /// the rear speakers) after the matrix, below and above
    /// `width_split_hz`: 1 as it is, 0 mono, up to [`WIDTH_MAX`] wider
    pub width: [f32; 2],
    /// The rear pair's (RL RR) width; None: as the front's
    pub width_rear: Option<[f32; 2]>,
    pub width_split_hz: f32,
    /// The rear pair's split while its width is its own; None: the front's
    pub width_rear_split_hz: Option<f32>,
    /// The outputs' equalizers by [`EqGroup`]; the rear's and the centre's
    /// are the front's while `eq_as_front` says so
    pub eq: [EqSettings; 4],
    pub eq_as_front: [bool; 4],
    /// Listening tests: only the soloed inputs (columns) and outputs (rows)
    /// are heard when any is, the muted ones never
    pub solo_in: [bool; INPUTS],
    pub mute_in: [bool; INPUTS],
    pub solo_out: [bool; LANES],
    pub mute_out: [bool; LANES],
}

impl Default for MixSettings {
    fn default() -> Self {
        let mut s = MixSettings {
            auto: true,
            center_db: CENTER_DEFAULT_DB,
            lfe_db: LFE_DEFAULT_DB,
            surround_db: 0.0,
            normalize: false,
            matrix: [[0.0; INPUTS]; LANES],
            delay_ms: [0.0; LANES],
            invert: [false; LANES],
            crossover_hz: CROSSOVER_DEFAULT_HZ,
            sub_crossover_hz: None,
            mains_full_range: false,
            full_range: FULL_RANGE_DEFAULT,
            width: [1.0; 2],
            width_rear: None,
            width_split_hz: WIDTH_SPLIT_DEFAULT_HZ,
            width_rear_split_hz: None,
            eq: [EqSettings::OFF; 4],
            eq_as_front: EQ_AS_FRONT_DEFAULT,
            solo_in: [false; INPUTS],
            mute_in: [false; INPUTS],
            solo_out: [false; LANES],
            mute_out: [false; LANES],
        };
        s.matrix = auto_matrix(&[true; INPUTS], false, Outputs::Rear, &s);
        s
    }
}

impl MixSettings {
    /// Held to the ranges: gains within ±[`MAX_GAIN`], delays within 0 to
    /// [`MAX_DELAY_MS`], levels within -60 to +12 dB, NaN as 0
    pub fn held(mut self) -> MixSettings {
        let fin = |x: f32, lo: f32, hi: f32, nan: f32| if x.is_finite() { x.clamp(lo, hi) } else { nan };
        self.center_db = fin(self.center_db, -60.0, 12.0, CENTER_DEFAULT_DB);
        self.lfe_db = fin(self.lfe_db, -60.0, 12.0, LFE_DEFAULT_DB);
        self.surround_db = fin(self.surround_db, -60.0, 12.0, 0.0);
        for row in &mut self.matrix {
            for g in row.iter_mut() {
                *g = fin(*g, -MAX_GAIN, MAX_GAIN, 0.0);
            }
        }
        for d in &mut self.delay_ms {
            *d = fin(*d, 0.0, MAX_DELAY_MS, 0.0);
        }
        self.crossover_hz = fin(self.crossover_hz, CROSSOVER_MIN_HZ, CROSSOVER_MAX_HZ, CROSSOVER_DEFAULT_HZ);
        self.sub_crossover_hz =
            self.sub_crossover_hz.map(|f| fin(f, CROSSOVER_MIN_HZ, CROSSOVER_MAX_HZ, self.crossover_hz));
        for w in self.width.iter_mut().chain(self.width_rear.iter_mut().flatten()) {
            *w = fin(*w, 0.0, WIDTH_MAX, 1.0);
        }
        self.width_split_hz = fin(self.width_split_hz, WIDTH_SPLIT_MIN_HZ, WIDTH_SPLIT_MAX_HZ, WIDTH_SPLIT_DEFAULT_HZ);
        self.width_rear_split_hz =
            self.width_rear_split_hz.map(|f| fin(f, WIDTH_SPLIT_MIN_HZ, WIDTH_SPLIT_MAX_HZ, self.width_split_hz));
        self
    }

    /// The stereo width is other than "as it is" (of either pair)
    pub fn width_set(&self) -> bool {
        self.width != [1.0; 2] || self.width_rear.is_some_and(|w| w != [1.0; 2])
    }

    /// The rear pair's width in force
    pub fn rear_width(&self) -> [f32; 2] {
        self.width_rear.unwrap_or(self.width)
    }

    /// The rear pair's split in force (Hz): its own only while its width
    /// is its own
    pub fn rear_split_hz(&self) -> f32 {
        self.width_rear.and(self.width_rear_split_hz).unwrap_or(self.width_split_hz)
    }

    /// The subwoofer's low pass in force (Hz)
    pub fn sub_cut_hz(&self) -> f32 {
        self.sub_crossover_hz.unwrap_or(self.crossover_hz)
    }

    /// The equalizer in force of `g`
    pub fn eq_of(&self, g: EqGroup) -> EqSettings {
        if self.eq_as_front[g.index()] { self.eq[EqGroup::Front.index()] } else { self.eq[g.index()] }
    }

    /// Any input or output soloed or muted
    pub fn monitoring(&self) -> bool {
        [&self.solo_in[..], &self.mute_in, &self.solo_out, &self.mute_out].iter().any(|v| v.contains(&true))
    }

    /// Without solo and mute (as saved)
    pub fn unmonitored(self) -> MixSettings {
        MixSettings {
            solo_in: [false; INPUTS],
            mute_in: [false; INPUTS],
            solo_out: [false; LANES],
            mute_out: [false; LANES],
            ..self
        }
    }

    /// Input column `c` is heard (not muted, soloed if any is)
    pub fn input_heard(&self, c: usize) -> bool {
        heard(&self.solo_in, &self.mute_in, c)
    }

    /// Output `l` is heard (not muted, soloed if any is)
    pub fn output_heard(&self, l: usize) -> bool {
        heard(&self.solo_out, &self.mute_out, l)
    }
}

fn heard(solo: &[bool], mute: &[bool], i: usize) -> bool {
    let soloed = !solo.contains(&true) || solo.get(i).copied().unwrap_or(false);
    soloed && !mute.get(i).copied().unwrap_or(false)
}

/// The matrix as heard: the cells of inputs and outputs not heard (solo,
/// mute) at 0
pub fn heard_matrix(m: &Matrix, s: &MixSettings) -> Matrix {
    std::array::from_fn(|l| std::array::from_fn(|c| if s.output_heard(l) && s.input_heard(c) { m[l][c] } else { 0.0 }))
}

fn db_to_lin(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

/// The column of a speaker bit (the front left / right of centre count as
/// front left / right); None for one without a column
pub fn speaker_column(bit: u32) -> Option<usize> {
    match bit {
        FRONT_LEFT_OF_CENTER => Some(0),
        FRONT_RIGHT_OF_CENTER => Some(1),
        b => INPUT_SPEAKERS.iter().position(|&s| s == b),
    }
}

/// The column of each interleaved input channel of a source of `channels`
/// with the speakers of `mask` (0: the usual ones of the count)
pub fn input_columns(channels: usize, mask: u32) -> [Option<usize>; MAX_INPUT] {
    let sp = speakers(channels, mask);
    std::array::from_fn(|i| if i < channels { speaker_column(sp[i]) } else { None })
}

/// The interleaved input channels that are the back centre speaker (6.1):
/// it has no column of its own and plays as the back left and right, at
/// -3 dB in each (as [`crate::le::speaker_matrix`] sends it to both rears)
pub fn back_center_inputs(channels: usize, mask: u32) -> [bool; MAX_INPUT] {
    let sp = speakers(channels, mask);
    std::array::from_fn(|i| i < channels && sp[i] == BACK_CENTER)
}

/// The speakers of the source that no column takes (they are not heard):
/// their mask bits
pub fn unused_speakers(channels: usize, mask: u32) -> u32 {
    let sp = speakers(channels, mask);
    sp.iter()
        .take(channels)
        .filter(|&&bit| bit != 0 && bit != BACK_CENTER && speaker_column(bit).is_none())
        .fold(0, |all, bit| all | bit)
}

/// Whether two masks name the same speakers for a source of `channels`
/// (0, or a mask with too few bits, is the usual one of the count)
pub fn same_speakers(channels: usize, a: u32, b: u32) -> bool {
    speakers(channels, a) == speakers(channels, b)
}

/// The columns the source has (a back centre speaker counts as the back
/// left and right)
pub fn present_columns(channels: usize, mask: u32) -> [bool; INPUTS] {
    let mut present = [false; INPUTS];
    for c in input_columns(channels, mask).into_iter().flatten() {
        present[c] = true;
    }
    if back_center_inputs(channels, mask).contains(&true) {
        (present[4], present[5]) = (true, true);
    }
    present
}

/// The auto matrix for a source with the columns `present` (`mono`: a
/// single channel, played on every output) and the stream's outputs.
/// Fronts: front left / right as they are, the centre and the LFE into
/// both. Rear outputs: back and side make the rear (-3 dB each when a
/// source has both), a source without them plays its front on the rear
/// too. No rear outputs: back and side folded into the fronts at -3 dB
/// (ITU-R BS.775, as the stereo downmix). The LFE goes to the outputs
/// marked full range. 2.1: the subwoofer outputs get what the fronts get
/// (the crossover keeps their low end), and the LFE goes to the subwoofer
/// alone.
pub fn auto_matrix(present: &[bool; INPUTS], mono: bool, outputs: Outputs, s: &MixSettings) -> Matrix {
    let half = |a: &[f32; INPUTS], b: &[f32; INPUTS]| -> [f32; INPUTS] { std::array::from_fn(|c| 0.5 * (a[c] + b[c])) };
    // With a subwoofer the LFE is its alone, not the other speakers': as
    // loud as the source has it at the default LFE level, louder or quieter
    // with that level. The rows changed are normalized again.
    let lfe_to_sub = |m: &mut Matrix, subs: &[usize]| {
        if mono || !present[3] {
            return;
        }
        for (l, row) in m.iter_mut().enumerate() {
            let sub = subs.contains(&l);
            row[3] = if sub { db_to_lin(s.lfe_db - LFE_DEFAULT_DB).min(MAX_GAIN) } else { 0.0 };
            let sum: f32 = row.iter().map(|g| g.abs()).sum();
            if sub && s.normalize && sum > 1.0 {
                row.iter_mut().for_each(|g| *g /= sum);
            }
        }
    };
    match outputs {
        Outputs::Sub => {
            let mut m = auto_matrix(present, mono, Outputs::Front, s);
            (m[2], m[3]) = (m[0], m[1]);
            lfe_to_sub(&mut m, &[2, 3]);
            return m;
        }
        // The subwoofer: half of each front (a sound on both at once as
        // loud as on each)
        Outputs::SubMono => {
            let mut m = auto_matrix(present, mono, Outputs::Front, s);
            m[2] = [0.0; INPUTS];
            m[3] = half(&m[0], &m[1]);
            lfe_to_sub(&mut m, &[3]);
            return m;
        }
        // The centre speaker on its own output (not in the fronts), as
        // loud as the source has it at the default centre level and
        // louder or quieter with that level; a source without one: half
        // of each front. The subwoofer gets everything the fronts and the
        // centre get.
        Outputs::Center => {
            let mut m = auto_matrix(present, mono, Outputs::Front, s);
            let sub = half(&m[0], &m[1]);
            if !mono && present[2] {
                (m[0][2], m[1][2]) = (0.0, 0.0);
                m[2] = [0.0; INPUTS];
                m[2][2] = db_to_lin(s.center_db - CENTER_DEFAULT_DB).min(MAX_GAIN);
            } else {
                m[2] = half(&m[0], &m[1]);
            }
            m[3] = sub;
            lfe_to_sub(&mut m, &[3]);
            return m;
        }
        Outputs::Front | Outputs::Rear => {}
    }
    let rear_out = outputs == Outputs::Rear;
    let mut m = [[0.0f32; INPUTS]; LANES];
    if mono {
        // The single channel's column is the centre's (the usual mask of
        // one channel); any present column plays everywhere
        for (c, _) in present.iter().enumerate().filter(|(_, p)| **p) {
            for lane in &mut m {
                lane[c] = 1.0;
            }
        }
        return m;
    }
    let (c, lfe, sur) = (db_to_lin(s.center_db), db_to_lin(s.lfe_db), db_to_lin(s.surround_db));
    m[0][0] = 1.0;
    m[1][1] = 1.0;
    (m[0][2], m[1][2]) = (c, c);
    (m[0][3], m[1][3]) = (lfe, lfe);
    let (bl, br, sl, sr) = (present[4], present[5], present[6], present[7]);
    if rear_out {
        let kl = if bl && sl { MINUS_3DB } else { 1.0 };
        let kr = if br && sr { MINUS_3DB } else { 1.0 };
        (m[2][4], m[2][6]) = (sur * kl, sur * kl);
        (m[3][5], m[3][7]) = (sur * kr, sur * kr);
        if !(bl || br || sl || sr) {
            (m[2], m[3]) = (m[0], m[1]);
        }
    } else {
        let k = MINUS_3DB * sur;
        (m[0][4], m[0][6]) = (k, k);
        (m[1][5], m[1][7]) = (k, k);
    }
    // The LFE to the outputs marked full range (the rear ones only when
    // sent)
    for (l, row) in m.iter_mut().enumerate() {
        row[3] = if s.full_range[l] && (l < 2 || rear_out) { lfe } else { 0.0 };
    }
    for row in &mut m {
        for (g, p) in row.iter_mut().zip(present) {
            if !p {
                *g = 0.0;
            }
        }
        if s.normalize {
            let sum: f32 = row.iter().map(|g| g.abs()).sum();
            if sum > 1.0 {
                row.iter_mut().for_each(|g| *g /= sum);
            }
        }
    }
    m
}

/// The matrix in force for a source (`channels`, `mask`) and the stream's
/// outputs: auto, or the one set (its columns the source lacks at 0)
pub fn effective_matrix(channels: usize, mask: u32, outputs: Outputs, s: &MixSettings) -> Matrix {
    let present = present_columns(channels, mask);
    if s.auto {
        return auto_matrix(&present, channels == 1, outputs, s);
    }
    let mut m = s.matrix;
    for row in &mut m {
        for (g, p) in row.iter_mut().zip(&present) {
            if !p {
                *g = 0.0;
            }
        }
    }
    m
}

struct Shared {
    version: AtomicU64,
    settings: Mutex<MixSettings>,
    /// For the log: "Auracast mixer", "TWS mixer"
    name: &'static str,
}

/// The mixer settings of the broadcast running, shared by the control side
/// (which sets them) and the encode thread (which reads them)
#[derive(Clone)]
pub struct MixHandle(Arc<Shared>);

impl Default for MixHandle {
    fn default() -> Self {
        MixHandle::named("Auracast mixer")
    }
}

impl std::fmt::Debug for MixHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("MixHandle").field(&self.get()).finish()
    }
}

impl MixHandle {
    /// Default settings, logged as `name`
    pub fn named(name: &'static str) -> MixHandle {
        MixHandle(Arc::new(Shared { version: AtomicU64::new(0), settings: Mutex::new(MixSettings::default()), name }))
    }

    /// The name it is logged with
    pub fn name(&self) -> &'static str {
        self.0.name
    }

    /// New settings (held to the ranges): the encode thread takes them from
    /// its next block
    pub fn set(&self, settings: MixSettings) {
        let settings = settings.held();
        let mut s = self.0.settings.lock().unwrap_or_else(|e| e.into_inner());
        if *s != settings {
            *s = settings;
            self.0.version.fetch_add(1, Ordering::Release);
        }
    }

    pub fn get(&self) -> MixSettings {
        *self.0.settings.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn version(&self) -> u64 {
        self.0.version.load(Ordering::Acquire)
    }

    fn try_get(&self) -> Option<MixSettings> {
        match self.0.settings.try_lock() {
            Ok(s) => Some(*s),
            Err(std::sync::TryLockError::Poisoned(e)) => Some(*e.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }
}

/// The mixer on the encode thread, for one source format and stream
pub struct Mixer {
    handle: MixHandle,
    seen: u64,
    channels: usize,
    mask: u32,
    outputs: Outputs,
    columns: [Option<usize>; MAX_INPUT],
    /// The input channels that are the back centre speaker
    back_center: [bool; MAX_INPUT],
    rate: f32,
    /// Per lane, the gain of each interleaved input channel
    gains: [[f32; MAX_INPUT]; LANES],
    /// Per lane: delay in samples, polarity
    delay: [f32; LANES],
    sign: [f32; LANES],
    /// Per lane, the delay line (capacity `cap`), written at `pos`
    lines: [Vec<f32>; LANES],
    pos: usize,
    cap: usize,
    /// 2.1: per lane, the crossover's two sections (none: the lane as it is)
    crossover: [Option<[Biquad; 2]>; LANES],
    /// Stereo width (see [`Width`])
    width: Width,
    /// Per lane: its group, the equalizer the settings go to and its
    /// processor (one channel)
    eq: [Option<(EqGroup, EqHandle, EqProcessor)>; LANES],
    /// One lane's samples at a time for its equalizer
    eq_scratch: Vec<f32>,
    /// The settings in force leave a stereo stream as the fronts are (see
    /// [`Mixer::transparent`])
    plain: bool,
    /// The caller left the mixer out of the last round
    bypassed: bool,
}

/// The samples a lane's equalizer takes at a time
const EQ_SCRATCH: usize = 256;

/// The stereo width of the pairs of lanes, after the matrix and before the
/// delays: the difference between the sides (S of M/S) is split by a
/// first-order low pass, each part scaled by its width, and the pair made
/// again. Mono content (S = 0) passes as it is; a pair wider than it was is
/// turned down by `gain` so that a side alone cannot go over full scale.
#[derive(Clone, Copy)]
struct Width {
    /// Per pair, below and above the split (1: as it is; both 1: the pair
    /// is not touched)
    w: [[f32; 2]; 2],
    /// Per pair: the level that keeps a wider pair under full scale
    gain: [f32; 2],
    /// Per pair: the low pass's coefficient
    a: [f32; 2],
    /// Per pair: the low pass's state
    low: [f32; 2],
    /// The pairs it applies to: FL FR, and RL RR when they are speakers
    pairs: usize,
}

impl Width {
    fn set(&mut self, s: &MixSettings, rate: f32, outputs: Outputs) {
        if !s.width_set() {
            // Off: as it is, bit for bit
            *self = Width { w: [[1.0; 2]; 2], gain: [1.0; 2], a: self.a, low: [0.0; 2], pairs: self.pairs };
            return;
        }
        self.w = [s.width, s.rear_width()];
        for (g, w) in self.gain.iter_mut().zip(&self.w) {
            let widest = w[0].max(w[1]);
            *g = if widest > 1.0 { 2.0 / (1.0 + widest) } else { 1.0 };
        }
        let coef = |hz: f32| 1.0 - (-2.0 * std::f32::consts::PI * hz / rate).exp();
        self.a = [coef(s.width_split_hz), coef(s.rear_split_hz())];
        self.pairs = if outputs == Outputs::Rear { 2 } else { 1 };
    }

    #[inline]
    fn apply(&mut self, s: &mut [f32; LANES]) {
        for p in 0..self.pairs {
            if self.w[p] == [1.0; 2] {
                continue;
            }
            let (l, r) = (s[2 * p], s[2 * p + 1]);
            let (mid, side) = (0.5 * (l + r), 0.5 * (l - r));
            let low = &mut self.low[p];
            *low += self.a[p] * (side - *low);
            let side = self.w[p][0] * *low + self.w[p][1] * (side - *low);
            s[2 * p] = (mid + side) * self.gain[p];
            s[2 * p + 1] = (mid - side) * self.gain[p];
        }
    }
}

/// A stereo, mono or split broadcast (no matrix): after the fixed downmix,
/// the fronts' EQ and stereo width of the broadcast's settings. The width
/// is left out for a mono broadcast (its side is gone anyway).
pub struct StereoPost {
    handle: MixHandle,
    seen: u64,
    rate: f32,
    with_width: bool,
    width: Width,
    eq_handle: EqHandle,
    eq: EqProcessor,
}

impl StereoPost {
    /// For two lanes at `rate` (Hz). Allocates.
    pub fn new(handle: MixHandle, rate: u32, with_width: bool) -> StereoPost {
        let eq_handle = EqHandle::default();
        let mut p = StereoPost {
            handle,
            seen: u64::MAX,
            rate: rate.max(1) as f32,
            with_width,
            width: Width { w: [[1.0; 2]; 2], gain: [1.0; 2], a: [0.0; 2], low: [0.0; 2], pairs: 1 },
            eq: EqProcessor::new(eq_handle.clone(), rate.max(1), 2),
            eq_handle,
        };
        p.refresh();
        p
    }

    /// Takes changed settings (unless the control side holds them now)
    pub fn refresh(&mut self) {
        let version = self.handle.version();
        if version == self.seen {
            return;
        }
        let Some(s) = self.handle.try_get() else { return };
        self.seen = version;
        let s = MixSettings { width_rear: None, ..s };
        if self.with_width {
            self.width.set(&s, self.rate, Outputs::Front);
        }
        self.eq_handle.set(s.eq_of(EqGroup::Front));
        tracing::debug!(
            "{} (no matrix): stereo width {:.0} % below {} Hz, {:.0} % above{}",
            self.handle.name(),
            s.width[0] * 100.0,
            s.width_split_hz,
            s.width[1] * 100.0,
            if self.with_width { "" } else { " (not used: mono)" }
        );
    }

    /// The EQ changes the audio now (the caller goes block by block then)
    pub fn eq_active(&mut self) -> bool {
        self.eq.active()
    }

    /// The EQ over a block of interleaved stereo, in place
    pub fn eq_block(&mut self, buf: &mut [f32]) {
        self.eq.process(buf);
    }

    /// The width of one frame (lanes 0 and 1)
    #[inline]
    pub fn post(&mut self, s: &mut [f32; LANES]) {
        if self.with_width {
            self.width.apply(s);
        }
    }

    /// Drops the width's filter state (an old stream's)
    pub fn reset(&mut self) {
        self.width.low = [0.0; 2];
    }
}

impl Mixer {
    /// For a source of `channels` with the speakers of `mask` at `rate`
    /// (Hz), a stream with those outputs. Allocates.
    pub fn new(handle: MixHandle, channels: usize, mask: u32, outputs: Outputs, rate: u32) -> Mixer {
        let cap = (f64::from(MAX_DELAY_MS) / 1000.0 * f64::from(rate.max(1))).ceil() as usize + 2;
        let unused = unused_speakers(channels, mask);
        if unused != 0 {
            tracing::warn!("{}: no column for the source's speakers 0x{unused:x}, they are not heard", handle.name());
        }
        let mut m = Mixer {
            handle,
            seen: u64::MAX,
            channels,
            mask,
            outputs,
            columns: input_columns(channels, mask),
            back_center: back_center_inputs(channels, mask),
            rate: rate.max(1) as f32,
            gains: [[0.0; MAX_INPUT]; LANES],
            delay: [0.0; LANES],
            sign: [1.0; LANES],
            lines: std::array::from_fn(|_| vec![0.0; cap]),
            pos: 0,
            cap,
            crossover: [None; LANES],
            width: Width { w: [[1.0; 2]; 2], gain: [1.0; 2], a: [0.0; 2], low: [0.0; 2], pairs: 1 },
            eq: std::array::from_fn(|l| {
                outputs.eq_groups()[l].map(|g| {
                    let h = EqHandle::default();
                    (g, h.clone(), EqProcessor::new(h, rate.max(1), 1))
                })
            }),
            eq_scratch: vec![0.0; EQ_SCRATCH],
            plain: false,
            bypassed: false,
        };
        m.refresh();
        m
    }

    /// Takes changed settings (unless the control side holds them now)
    pub fn refresh(&mut self) {
        let version = self.handle.version();
        if version == self.seen {
            return;
        }
        let Some(s) = self.handle.try_get() else { return };
        self.seen = version;
        let m = heard_matrix(&effective_matrix(self.channels, self.mask, self.outputs, &s), &s);
        for (lane, row) in self.gains.iter_mut().zip(&m) {
            for ((g, col), back_center) in lane.iter_mut().zip(&self.columns).zip(self.back_center) {
                *g = if back_center { MINUS_3DB * (row[4] + row[5]) } else { col.map_or(0.0, |c| row[c]) };
            }
        }
        for l in 0..LANES {
            self.delay[l] = (s.delay_ms[l] / 1000.0 * self.rate).min((self.cap - 2) as f32);
            self.sign[l] = if s.invert[l] { -1.0 } else { 1.0 };
        }
        self.set_crossover(&s);
        self.width.set(&s, self.rate, self.outputs);
        for (g, h, _) in self.eq.iter().flatten() {
            h.set(s.eq_of(*g));
        }
        // The first output is the first input and the second the second
        // (a mono source's only one), neither delayed, inverted or widened
        let right = 1.min(self.channels.saturating_sub(1));
        self.plain = self.outputs == Outputs::Front
            && [0, right]
                .iter()
                .zip(&self.gains)
                .all(|(&from, lane)| lane.iter().enumerate().all(|(i, &g)| g == if i == from { 1.0 } else { 0.0 }))
            && self.delay[..2] == [0.0; 2]
            && self.sign[..2] == [1.0; 2]
            && self.width.w[0] == [1.0; 2];
        tracing::debug!(
            "{}: {} matrix {:?}{}, delays {:?} ms, inverted {:?}{}{}",
            self.handle.name(),
            if s.auto { "auto" } else { "manual" },
            m,
            if s.monitoring() {
                format!(" (solo in {:?} out {:?}, mute in {:?} out {:?})", s.solo_in, s.solo_out, s.mute_in, s.mute_out)
            } else {
                String::new()
            },
            s.delay_ms,
            s.invert,
            if !self.outputs.has_sub() {
                String::new()
            } else if s.mains_full_range {
                format!(", crossover {} Hz (the subwoofer only, the fronts full range)", s.sub_cut_hz())
            } else if s.sub_cut_hz() != s.crossover_hz {
                format!(", crossover: the fronts from {} Hz, the subwoofer to {} Hz", s.crossover_hz, s.sub_cut_hz())
            } else {
                format!(", crossover {} Hz", s.crossover_hz)
            },
            if s.width_set() {
                format!(
                    ", stereo width {:.0} % below {} Hz, {:.0} % above (rear {:.0} % below {} Hz, {:.0} %)",
                    s.width[0] * 100.0,
                    s.width_split_hz,
                    s.width[1] * 100.0,
                    s.rear_width()[0] * 100.0,
                    s.rear_split_hz(),
                    s.rear_width()[1] * 100.0
                )
            } else {
                String::new()
            }
        );
    }

    /// 2.1: the crossover's sections, keeping their state when only the
    /// frequency changes (no click while it is moved)
    fn set_crossover(&mut self, s: &MixSettings) {
        if !self.outputs.has_sub() {
            return;
        }
        let rate = f64::from(self.rate);
        let q = std::f64::consts::FRAC_1_SQRT_2;
        let low = Coeffs::low_pass(rate, f64::from(s.sub_cut_hz()), q);
        let high = Coeffs::high_pass(rate, f64::from(s.crossover_hz), q);
        for (x, band) in self.crossover.iter_mut().zip(self.outputs.bands()) {
            let c = match band {
                Band::Full => None,
                Band::Main if s.mains_full_range => None,
                Band::Main => Some(high),
                Band::Low => Some(low),
            };
            match (c, x.as_mut()) {
                (None, _) => *x = None,
                (Some(c), Some(sections)) => sections.iter_mut().for_each(|b| b.set(c)),
                (Some(c), None) => {
                    let mut b = Biquad::default();
                    b.set(c);
                    *x = Some([b; 2]);
                }
            }
        }
    }

    /// The lanes of one input frame (its channels, interleaved order)
    #[inline]
    pub fn apply(&self, ch: &[f32]) -> [f32; LANES] {
        std::array::from_fn(|lane| ch.iter().zip(&self.gains[lane]).map(|(x, g)| x * g).sum())
    }

    /// Stereo width, delay and polarity of one frame of lanes, in place
    #[inline]
    pub fn post(&mut self, s: &mut [f32; LANES]) {
        self.width.apply(s);
        let (pos, cap) = (self.pos, self.cap);
        for (l, x) in s.iter_mut().enumerate() {
            let line = &mut self.lines[l];
            line[pos] = *x;
            let d = self.delay[l];
            let out = if d <= 0.0 {
                *x
            } else {
                let di = d as usize;
                let fr = d - di as f32;
                let a = line[(pos + cap - di) % cap];
                let b = line[(pos + cap - di - 1) % cap];
                a + (b - a) * fr
            };
            let out = match self.crossover[l].as_mut() {
                Some([a, b]) => b.process(a.process(f64::from(out))) as f32,
                None => out,
            };
            *x = out * self.sign[l];
        }
        self.pos = (pos + 1) % cap;
    }

    /// What the outputs feed (two: a pair of headphones or earbuds)
    pub fn outputs(&self) -> Outputs {
        self.outputs
    }

    /// Whether the two outputs are the source's fronts untouched now (the
    /// matrix, the delays, the polarity and the width change nothing), so
    /// that a stereo stream's caller can leave the mixer out of this round
    /// and convert the samples directly (takes changed settings first: call
    /// [`Mixer::refresh`] before). The delay lines are not written while it
    /// is left out: they are emptied when it comes back in.
    pub fn transparent(&mut self) -> bool {
        if self.bypassed && !self.plain {
            self.reset();
        }
        self.bypassed = self.plain;
        self.plain
    }

    /// Whether an output's equalizer changes the audio now (takes changed
    /// settings first: call [`Mixer::refresh`] before)
    pub fn eq_active(&mut self) -> bool {
        let mut any = false;
        for (_, _, p) in self.eq.iter_mut().flatten() {
            any |= p.active();
        }
        any
    }

    /// The outputs' equalizers over a block of `lanes` interleaved lanes
    /// (as the mixer made them), in place
    pub fn eq_block(&mut self, buf: &mut [f32], lanes: usize) {
        let n = buf.len() / lanes.max(1);
        for (l, slot) in self.eq.iter_mut().enumerate().take(lanes) {
            let Some((_, _, p)) = slot.as_mut() else { continue };
            if !p.active() {
                continue;
            }
            let mut f0 = 0;
            while f0 < n {
                let m = (n - f0).min(EQ_SCRATCH);
                let scratch = &mut self.eq_scratch[..m];
                for (i, x) in scratch.iter_mut().enumerate() {
                    *x = buf[(f0 + i) * lanes + l];
                }
                p.process(scratch);
                for (i, x) in scratch.iter().enumerate() {
                    buf[(f0 + i) * lanes + l] = *x;
                }
                f0 += m;
            }
        }
    }

    /// Drops the delayed audio (an old stream's)
    pub fn reset(&mut self) {
        for line in &mut self.lines {
            line.fill(0.0);
        }
        self.pos = 0;
        for b in self.crossover.iter_mut().flatten().flatten() {
            b.reset();
        }
        self.width.low = [0.0; 2];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 2e-3
    }

    /// A stereo source through a stereo mixer with `width`: the lanes of
    /// `frames` (L, R) after `post`
    fn widened(width: [f32; 2], frames: &[(f32, f32)]) -> Vec<[f32; LANES]> {
        let h = MixHandle::named("test");
        h.set(MixSettings { width, ..MixSettings::default() });
        let mut m = Mixer::new(h, 2, 0x3, Outputs::Front, 48000);
        frames
            .iter()
            .map(|&(l, r)| {
                let mut s = m.apply(&[l, r]);
                m.post(&mut s);
                s
            })
            .collect()
    }

    #[test]
    fn stereo_width_narrows_widens_and_leaves_mono_alone() {
        let frames: Vec<(f32, f32)> = (0..48000).map(|i| ((i as f32 * 0.37).sin() * 0.5, 0.1)).collect();
        // As it is: bit for bit
        let same = widened([1.0, 1.0], &frames);
        assert!(same.iter().zip(&frames).all(|(s, &(l, r))| s[0] == l && s[1] == r));
        // 0: mono
        let mono = widened([0.0, 0.0], &frames);
        assert!(mono.iter().zip(&frames).all(|(s, &(l, r))| close(s[0], (l + r) / 2.0) && close(s[1], s[0])));
        // Mono content passes as it is when narrowed
        let centre: Vec<(f32, f32)> =
            (0..4800).map(|i| ((i as f32 * 0.1).sin() * 0.5, (i as f32 * 0.1).sin() * 0.5)).collect();
        let out = widened([0.5, 0.0], &centre);
        assert!(out.iter().zip(&centre).all(|(s, &(l, _))| close(s[0], l) && close(s[1], l)));
        // A steady difference (DC) is all below the split: the low width
        // takes it, the high one not
        let dc = vec![(0.3, -0.3); 48000];
        let low_only = widened([0.0, 2.0], &dc);
        let last = low_only.last().unwrap();
        assert!(close(last[0], 0.0) && close(last[1], 0.0), "{last:?}");
        // Wider: the difference grows, the level comes down so one side
        // alone stays within full scale
        let left = vec![(1.0, 0.0); 48000];
        let wide = widened([2.0, 2.0], &left);
        let last = wide.last().unwrap();
        assert!(close(last[0], 1.0) && close(last[1], -1.0 / 3.0), "{last:?}");
    }

    /// A stereo mixer that changes nothing says so, and no longer once a
    /// cell, a delay, the polarity or the width does; back in after having
    /// been left out, it plays nothing of the audio from before
    #[test]
    fn a_mixer_that_changes_nothing_is_transparent() {
        let h = MixHandle::default();
        let mut m = Mixer::new(h.clone(), 2, 0x3, Outputs::Front, 48_000);
        assert!(m.transparent());
        // 5.1 folds the centre in: not the fronts alone
        assert!(!Mixer::new(h.clone(), 6, 0x3f, Outputs::Front, 48_000).transparent());
        let changes = [
            MixSettings { width: [0.5, 1.0], ..MixSettings::default() },
            MixSettings { invert: [false, true, false, false], ..MixSettings::default() },
            MixSettings { delay_ms: [0.0, 1.0, 0.0, 0.0], ..MixSettings::default() },
            MixSettings { mute_in: [false, true, false, false, false, false, false, false], ..MixSettings::default() },
        ];
        for s in changes {
            h.set(s);
            m.refresh();
            assert!(!m.transparent(), "{s:?}");
        }
        // Delayed audio from before the mixer was left out is not heard
        h.set(MixSettings { delay_ms: [10.0, 0.0, 0.0, 0.0], ..MixSettings::default() });
        m.refresh();
        assert!(!m.transparent());
        for _ in 0..4800 {
            let mut s = m.apply(&[0.5, 0.5]);
            m.post(&mut s);
        }
        h.set(MixSettings::default());
        m.refresh();
        assert!(m.transparent());
        h.set(MixSettings { delay_ms: [10.0, 0.0, 0.0, 0.0], ..MixSettings::default() });
        m.refresh();
        assert!(!m.transparent());
        let mut s = m.apply(&[0.0, 0.0]);
        m.post(&mut s);
        assert_eq!(s[0], 0.0);
    }

    /// The rear pair takes a width of its own, the front as it is stays
    /// bit for bit
    #[test]
    fn the_rear_width_apart_from_the_front() {
        let h = MixHandle::default();
        let s = MixSettings { auto: false, matrix: [[0.0; INPUTS]; LANES], ..MixSettings::default() };
        let mut matrix = s.matrix;
        // FL FR to the fronts, BL BR (columns 4 and 5) to the rear
        for (row, col) in matrix.iter_mut().zip([0, 1, 4, 5]) {
            row[col] = 1.0;
        }
        h.set(MixSettings { matrix, width_rear: Some([0.0, 0.0]), ..s });
        let mut m = Mixer::new(h, 4, 0x33, Outputs::Rear, 48_000);
        for i in 0..4800 {
            let x = (i as f32 * 0.37).sin() * 0.5;
            let mut out = m.apply(&[x, 0.1, x, 0.1]);
            m.post(&mut out);
            assert_eq!((out[0], out[1]), (x, 0.1));
            assert!(close(out[2], (x + 0.1) / 2.0) && close(out[3], out[2]), "{out:?}");
        }
    }

    /// The rear pair splits at a frequency of its own only while its width
    /// is its own
    #[test]
    fn the_rear_split_apart_from_the_front() {
        let s = MixSettings { width_split_hz: 300.0, width_rear_split_hz: Some(800.0), ..MixSettings::default() };
        assert_eq!(s.rear_split_hz(), 300.0);
        let s = MixSettings { width_rear: Some([0.5, 1.5]), ..s };
        assert_eq!(s.rear_split_hz(), 800.0);
        let s = MixSettings { width_rear_split_hz: Some(1.0e6), ..s }.held();
        assert_eq!(s.rear_split_hz(), WIDTH_SPLIT_MAX_HZ);
        let mut w = Width { w: [[1.0; 2]; 2], gain: [1.0; 2], a: [0.0; 2], low: [0.0; 2], pairs: 1 };
        w.set(&MixSettings { width_rear_split_hz: Some(800.0), ..s }, 48_000.0, Outputs::Rear);
        assert!(w.a[1] > w.a[0] * 2.0, "{:?}", w.a);
    }

    /// No matrix: the width acts on the downmix's pair, bit for bit when
    /// "as it is", not at all for a mono broadcast; the fronts' EQ comes on
    #[test]
    fn the_stereo_post_widens_and_equalizes() {
        let h = MixHandle::default();
        let mut p = StereoPost::new(h.clone(), 48_000, true);
        assert!(!p.eq_active());
        let mut s = [0.5, 0.1, 0.0, 0.0];
        p.post(&mut s);
        assert_eq!(s, [0.5, 0.1, 0.0, 0.0]);
        h.set(MixSettings { width: [0.0, 0.0], ..MixSettings::default() });
        p.refresh();
        for _ in 0..4800 {
            let mut s = [0.5, 0.1, 0.0, 0.0];
            p.post(&mut s);
            assert!(close(s[0], 0.3) && close(s[1], 0.3), "{s:?}");
        }
        let mut mono = StereoPost::new(h.clone(), 48_000, false);
        let mut s = [0.5, 0.1, 0.0, 0.0];
        mono.post(&mut s);
        assert_eq!(s, [0.5, 0.1, 0.0, 0.0]);
        let mut eq = [EqSettings::OFF; 4];
        eq[EqGroup::Front.index()] = EqSettings::new(true, &[dsp::EqBand::peaking(1000.0, -6.0, 1.0)]);
        h.set(MixSettings { eq, ..MixSettings::default() });
        p.refresh();
        assert!(p.eq_active());
    }

    /// The subwoofer's low pass apart from the fronts' high pass
    #[test]
    fn the_subwoofer_cut_apart_from_the_fronts() {
        let s = MixSettings { crossover_hz: 80.0, sub_crossover_hz: Some(200.0), ..MixSettings::default() };
        assert_eq!(s.sub_cut_hz(), 200.0);
        assert_eq!(MixSettings::default().sub_cut_hz(), CROSSOVER_DEFAULT_HZ);
        // 150 Hz: under the sub's cut (passes), over the fronts' (passes)
        let tone = |hz: f32| -> [f32; LANES] {
            let h = MixHandle::default();
            h.set(s);
            let mut m = Mixer::new(h, 2, 0x3, Outputs::Sub, 48_000);
            let mut peak = [0.0f32; LANES];
            for i in 0..48_000 {
                let x = (2.0 * std::f32::consts::PI * hz * i as f32 / 48_000.0).sin() * 0.5;
                let mut out = m.apply(&[x, x]);
                m.post(&mut out);
                if i > 24_000 {
                    for (p, o) in peak.iter_mut().zip(out) {
                        *p = p.max(o.abs());
                    }
                }
            }
            peak
        };
        let p = tone(150.0);
        assert!(p[0] > 0.3 && p[2] > 0.15, "{p:?}");
        // 500 Hz: the sub well under it
        let p = tone(500.0);
        assert!(p[0] > 0.4 && p[2] < 0.05, "{p:?}");
    }

    /// Each output's equalizer acts on its lanes only: the rear's (set
    /// apart) leaves the fronts bit for bit; as the front, it follows it
    #[test]
    fn the_outputs_equalizers_by_group() {
        let band = [dsp::EqBand::peaking(1000.0, -12.0, 1.0)];
        let mut eq = [EqSettings::OFF; 4];
        eq[EqGroup::Rear.index()] = EqSettings::new(true, &band);
        let h = MixHandle::default();
        h.set(MixSettings { eq, eq_as_front: [false; 4], ..MixSettings::default() });
        let mut m = Mixer::new(h.clone(), 4, 0x33, Outputs::Rear, 48_000);
        m.refresh();
        assert!(m.eq_active());
        let tone: Vec<f32> = (0..4800)
            .flat_map(|i| {
                let x = (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / 48_000.0).sin() * 0.5;
                [x; LANES]
            })
            .collect();
        let mut buf = tone.clone();
        m.eq_block(&mut buf, LANES);
        let peak =
            |b: &[f32], l: usize| b.as_chunks::<LANES>().0.iter().skip(2400).map(|f| f[l].abs()).fold(0.0, f32::max);
        assert_eq!(peak(&buf, 0), peak(&tone, 0));
        assert!(peak(&buf, 2) < 0.2, "{}", peak(&buf, 2));
        // The rear as the front (off): nothing runs
        h.set(MixSettings { eq, ..MixSettings::default() });
        m.refresh();
        assert!(!m.eq_active());
    }

    #[test]
    fn auto_matches_the_downmix_and_the_speaker_matrix() {
        let s = MixSettings::default();
        // 5.1 to stereo: as the downmix (centre -3 dB, LFE -6 dB, back -3 dB)
        let m = effective_matrix(6, 0x3F, Outputs::Front, &s);
        let f = [0.1, 0.2, 0.3, 0.4, 0.5, 0.6];
        let lanes = |m: &Matrix, f: &[f32], cols: &[usize]| -> [f32; LANES] {
            std::array::from_fn(|l| f.iter().zip(cols).map(|(x, &c)| x * m[l][c]).sum())
        };
        let cols = [0, 1, 2, 3, 4, 5];
        let (dl, dr) = crate::le::downmix(&f);
        let out = lanes(&m, &f, &cols);
        assert!(close(out[0], dl) && close(out[1], dr), "{out:?} vs {dl} {dr}");
        assert_eq!((out[2], out[3]), (0.0, 0.0));
        // 5.1 to four outputs: as speaker_matrix
        let m = effective_matrix(6, 0x3F, Outputs::Rear, &s);
        let (sm, _) = crate::le::speaker_matrix(6, 0x3F);
        for l in 0..LANES {
            for i in 0..6 {
                assert!(close(m[l][cols[i]], sm[l][i]), "lane {l} input {i}");
            }
        }
        // Stereo source, rear outputs: the rear plays the front
        let m = effective_matrix(2, 0x3, Outputs::Rear, &s);
        assert_eq!((m[2], m[3]), (m[0], m[1]));
        // Mono: everywhere
        let m = effective_matrix(1, 0x4, Outputs::Rear, &s);
        assert!(m.iter().all(|row| row[2] == 1.0));
    }

    #[test]
    fn the_lfe_goes_to_the_outputs_marked_full_range() {
        // 5.1 on four outputs: the fronts by default
        let s = MixSettings::default();
        let m = effective_matrix(6, 0x3F, Outputs::Rear, &s);
        let lfe = db_to_lin(LFE_DEFAULT_DB);
        assert_eq!([m[0][3], m[1][3], m[2][3], m[3][3]], [lfe, lfe, 0.0, 0.0]);
        // The rears only
        let s = MixSettings { full_range: [false, false, true, true], ..s };
        let m = effective_matrix(6, 0x3F, Outputs::Rear, &s);
        assert_eq!([m[0][3], m[1][3], m[2][3], m[3][3]], [0.0, 0.0, lfe, lfe]);
        // Normalized: a rear row with the LFE sums to 1 at most
        let n = effective_matrix(6, 0x3F, Outputs::Rear, &MixSettings { normalize: true, ..s });
        assert!(n[2].iter().map(|g| g.abs()).sum::<f32>() <= 1.0 + 1e-6);
        assert!(n[2][3] > 0.0);
        // No rear outputs: the rear flags count for nothing
        let m = effective_matrix(6, 0x3F, Outputs::Front, &s);
        assert!(m.iter().all(|row| row[3] == 0.0));
        // A subwoofer takes the LFE whatever the flags
        let m = effective_matrix(6, 0x3F, Outputs::Sub, &s);
        assert_eq!((m[0][3], m[2][3]), (0.0, 1.0));
    }

    #[test]
    fn solo_and_mute_change_what_is_heard_only() {
        let s = MixSettings::default();
        let m = effective_matrix(6, 0x3F, Outputs::Rear, &s);
        assert_eq!(heard_matrix(&m, &s), m);
        assert!(!s.monitoring());
        // The centre soloed: only its column; the rear right muted
        let mut t = s;
        t.solo_in[2] = true;
        t.mute_out[3] = true;
        assert!(t.monitoring());
        let h = heard_matrix(&m, &t);
        for (l, row) in h.iter().enumerate() {
            for (c, g) in row.iter().enumerate() {
                let want = if c == 2 && l != 3 { m[l][c] } else { 0.0 };
                assert_eq!(*g, want, "lane {l} column {c}");
            }
        }
        // A soloed output, a muted one wins over its solo
        let mut u = s;
        u.solo_out = [true, true, false, false];
        u.mute_out[1] = true;
        let h = heard_matrix(&m, &u);
        assert_eq!((h[0], h[1], h[2]), (m[0], [0.0; INPUTS], [0.0; INPUTS]));
        // As saved: without them
        assert!(!t.unmonitored().monitoring());
        assert_eq!(t.unmonitored().matrix, t.matrix);
    }

    #[test]
    fn levels_normalize_and_manual() {
        let mut s = MixSettings { center_db: 0.0, lfe_db: -60.0, normalize: true, ..MixSettings::default() };
        let m = effective_matrix(6, 0x3F, Outputs::Rear, &s);
        // FL + FC at 0 dB + LFE at -60 dB, normalized
        let sum: f32 = m[0].iter().map(|g| g.abs()).sum();
        assert!(close(sum, 1.0));
        assert!(close(m[0][0], m[0][2]));
        // Manual: as set, columns the source lacks dropped
        s.auto = false;
        s.matrix = [[0.0; INPUTS]; LANES];
        s.matrix[0][1] = 1.0; // FR into the front left
        s.matrix[3][7] = 1.0; // SR into the rear right: a 5.1 back source lacks it
        let m = effective_matrix(6, 0x3F, Outputs::Rear, &s);
        assert_eq!(m[0][1], 1.0);
        assert_eq!(m[3][7], 0.0);
        assert_eq!(present_columns(6, 0x60F), [true, true, true, true, false, false, true, true]);
    }

    #[test]
    fn a_back_center_speaker_plays_as_the_back_left_and_right() {
        // 6.1: FL FR FC LFE BC SL SR
        let mask = 0x70F;
        assert_eq!(present_columns(7, mask), [true, true, true, true, true, true, true, true]);
        assert_eq!(back_center_inputs(7, mask)[..7], [false, false, false, false, true, false, false]);
        assert_eq!(unused_speakers(7, mask), 0);
        let mx = Mixer::new(MixHandle::default(), 7, mask, Outputs::Rear, 48000);
        // The back centre alone: on both rears, -3 dB for being split and
        // -3 dB more beside the sides
        let out = mx.apply(&[0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
        assert_eq!((out[0], out[1]), (0.0, 0.0));
        assert!(close(out[2], 0.5) && close(out[3], 0.5), "{out:?}");
        // The side left: the rear left only
        let out = mx.apply(&[0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
        assert!(close(out[2], MINUS_3DB) && out[3] == 0.0, "{out:?}");
        // Without rear outputs: folded into both fronts
        let mx = Mixer::new(MixHandle::default(), 7, mask, Outputs::Front, 48000);
        let out = mx.apply(&[0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
        assert!(close(out[0], 0.5) && close(out[1], 0.5) && out[2] == 0.0, "{out:?}");
        // A top speaker has no column
        assert_eq!(unused_speakers(3, 0x1003), 0x1000);
        // A mask not stated is the usual one of the count
        assert!(same_speakers(2, 0, 0x3) && same_speakers(6, 0, 0x3F));
        assert!(!same_speakers(6, 0x3F, 0x60F));
    }

    #[test]
    fn held_to_the_ranges() {
        let mut s = MixSettings::default();
        s.matrix[0][0] = 100.0;
        s.matrix[1][1] = f32::NAN;
        s.delay_ms = [-1.0, 1e6, f32::INFINITY, 2.5];
        let h = s.held();
        assert_eq!((h.matrix[0][0], h.matrix[1][1]), (MAX_GAIN, 0.0));
        assert_eq!(h.delay_ms, [0.0, MAX_DELAY_MS, 0.0, 2.5]);
    }

    #[test]
    fn mixer_follows_the_handle_and_delays_fractionally() {
        let handle = MixHandle::default();
        let mut mx = Mixer::new(handle.clone(), 4, 0x33, Outputs::Rear, 1000);
        // Quad, auto: the four speakers as they are
        assert_eq!(mx.apply(&[0.1, 0.2, 0.3, 0.4]), [0.1, 0.2, 0.3, 0.4]);
        // Swap left and right, delay the rear right 2.5 samples (2.5 ms at
        // 1 kHz), invert the front right
        let mut s = handle.get();
        s.auto = false;
        s.matrix = [[0.0; INPUTS]; LANES];
        (s.matrix[0][1], s.matrix[1][0], s.matrix[2][4], s.matrix[3][5]) = (1.0, 1.0, 1.0, 1.0);
        s.delay_ms[3] = 2.5;
        s.invert[1] = true;
        handle.set(s);
        mx.refresh();
        assert_eq!(mx.apply(&[0.1, 0.2, 0.3, 0.4]), [0.2, 0.1, 0.3, 0.4]);
        // An impulse on every lane, then silence
        let mut out = Vec::new();
        for n in 0..6 {
            let x = if n == 0 { 1.0 } else { 0.0 };
            let mut lanes = [x; LANES];
            mx.post(&mut lanes);
            out.push(lanes);
        }
        assert_eq!(out[0][..3], [1.0, -1.0, 1.0]);
        let rr: Vec<f32> = out.iter().map(|l| l[3]).collect();
        // 2.5 samples: half at 2, half at 3
        assert_eq!(rr, [0.0, 0.0, 0.5, 0.5, 0.0, 0.0]);
        mx.reset();
        let mut lanes = [0.0; LANES];
        mx.post(&mut lanes);
        assert_eq!(lanes, [0.0; LANES]);
    }

    /// The peak of a tone of `hz` through the mixer's post stage (after a
    /// second to settle), per lane
    fn tone_peaks(mx: &mut Mixer, hz: f32, rate: u32) -> [f32; LANES] {
        let mut peak = [0.0f32; LANES];
        for n in 0..rate * 2 {
            let x = (2.0 * std::f32::consts::PI * hz * n as f32 / rate as f32).sin();
            let mut lanes = [x; LANES];
            mx.post(&mut lanes);
            if n >= rate {
                for (p, v) in peak.iter_mut().zip(lanes) {
                    *p = p.max(v.abs());
                }
            }
        }
        peak
    }

    #[test]
    fn the_2_1_crossover_splits_the_low_end_to_the_subwoofer() {
        let rate = 48000;
        let handle = MixHandle::default();
        let mut mx = Mixer::new(handle.clone(), 2, 0x3, Outputs::Sub, rate);
        // Auto: the subwoofer gets the fronts
        assert_eq!(mx.apply(&[0.1, 0.2]), [0.1, 0.2, 0.1, 0.2]);
        // 80 Hz: a 30 Hz tone is the subwoofer's, 1 kHz the fronts'
        let low = tone_peaks(&mut mx, 30.0, rate);
        assert!(low[2] > 0.9 && low[3] > 0.9 && low[0] < 0.2, "{low:?}");
        mx.reset();
        let high = tone_peaks(&mut mx, 1000.0, rate);
        assert!(high[0] > 0.9 && high[1] > 0.9 && high[2] < 0.01, "{high:?}");
        // At the crossover each side is half (-6 dB)
        mx.reset();
        let at = tone_peaks(&mut mx, 80.0, rate);
        assert!((at[0] - 0.5).abs() < 0.05 && (at[2] - 0.5).abs() < 0.05, "{at:?}");
        // The fronts full range: no high pass
        let mut s = handle.get();
        s.mains_full_range = true;
        handle.set(s);
        mx.refresh();
        mx.reset();
        let low = tone_peaks(&mut mx, 30.0, rate);
        assert!(low[0] > 0.99 && low[2] > 0.9, "{low:?}");
        // A mono subwoofer: half of each front on the fourth output; 3.1:
        // a stereo source's centre is half of each front, high passed
        let mut mono = Mixer::new(MixHandle::default(), 2, 0x3, Outputs::SubMono, rate);
        assert_eq!(mono.apply(&[0.2, 0.4]), [0.2, 0.4, 0.0, 0.3]);
        let low = tone_peaks(&mut mono, 30.0, rate);
        assert!(low[3] > 0.9 && low[0] < 0.2, "{low:?}");
        let mut center = Mixer::new(MixHandle::default(), 2, 0x3, Outputs::Center, rate);
        assert_eq!(center.apply(&[0.2, 0.4]), [0.2, 0.4, 0.3, 0.3]);
        let high = tone_peaks(&mut center, 1000.0, rate);
        assert!(high[2] > 0.9 && high[3] < 0.01, "{high:?}");
        // 5.1: the centre on its own output, not in the fronts
        let five = Mixer::new(MixHandle::default(), 6, 0x3f, Outputs::Center, rate);
        let lanes = five.apply(&[0.0, 0.0, 0.5, 0.0, 0.0, 0.0]);
        assert_eq!(lanes[..3], [0.0, 0.0, 0.5]);
        assert!(lanes[3] > 0.0);
        // Its level follows the centre level: 6 dB down, half as loud
        let quiet = MixHandle::default();
        quiet.set(MixSettings { center_db: CENTER_DEFAULT_DB - 6.0, ..quiet.get() });
        let five = Mixer::new(quiet, 6, 0x3f, Outputs::Center, rate);
        let lanes = five.apply(&[0.0, 0.0, 0.5, 0.0, 0.0, 0.0]);
        assert!(lanes[0] == 0.0 && (lanes[2] - 0.25).abs() < 0.001, "{lanes:?}");
        // The LFE is the subwoofer's alone, as loud as the source has it;
        // its level follows the LFE level
        for (outputs, subs) in [(Outputs::Sub, &[2, 3][..]), (Outputs::SubMono, &[3]), (Outputs::Center, &[3])] {
            let mx = Mixer::new(MixHandle::default(), 6, 0x3f, outputs, rate);
            let lanes = mx.apply(&[0.0, 0.0, 0.0, 0.5, 0.0, 0.0]);
            for (l, x) in lanes.iter().enumerate() {
                assert_eq!(*x, if subs.contains(&l) { 0.5 } else { 0.0 }, "{outputs:?} {lanes:?}");
            }
            let quiet = MixHandle::default();
            quiet.set(MixSettings { lfe_db: LFE_DEFAULT_DB - 6.0, ..quiet.get() });
            let lanes = Mixer::new(quiet, 6, 0x3f, outputs, rate).apply(&[0.0, 0.0, 0.0, 0.5, 0.0, 0.0]);
            assert!((lanes[3] - 0.25).abs() < 0.001 && lanes[0] == 0.0, "{outputs:?} {lanes:?}");
        }
        // Without a subwoofer no lane is filtered
        let mut rear = Mixer::new(MixHandle::default(), 4, 0x33, Outputs::Rear, rate);
        let low = tone_peaks(&mut rear, 30.0, rate);
        assert!(low.iter().all(|p| *p > 0.99), "{low:?}");
    }
}
