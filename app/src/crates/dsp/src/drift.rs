//! Clock drift between a producer and a consumer of audio (a Bluetooth
//! source and a Windows output): a fractional resampler whose ratio follows
//! the level of the queue between them, so that the queue holds its target
//! latency without dropping or repeating samples.
//!
//! - [`FractionalResampler`]: reads input frames at `step` input frames per
//!   output frame (4-point Catmull-Rom interpolation). At a step of exactly 1
//!   it passes the input through unchanged.
//! - [`LevelControl`]: a slow PI control of the step from the queue level,
//!   low-pass filtered so that bursty input (a radio link, a ring read every
//!   20 ms) does not make the pitch wobble. The step stays within
//!   [`LevelControl::max_ppm`] of 1.

/// Reads interleaved `C`-channel i16 frames at a variable step
#[derive(Debug, Clone)]
pub struct FractionalResampler<const C: usize> {
    /// x[-1], x[0], x[1], x[2]: the output lies between x[0] and x[1]
    hist: [[f32; C]; 4],
    /// Position between x[0] and x[1], 0..1
    frac: f64,
    /// The history holds input yet (after a reset: not)
    ready: bool,
}

impl<const C: usize> Default for FractionalResampler<C> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const C: usize> FractionalResampler<C> {
    pub fn new() -> Self {
        FractionalResampler { hist: [[0.0; C]; 4], frac: 0.0, ready: false }
    }

    /// Forgets the input (the next call starts afresh: after an underrun)
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Fills `out` at `step` input frames per output frame (1.0: the input
    /// unchanged), taking input frames from `next`. Returns the output
    /// frames written: fewer than `out.len()` when `next` ran out (the
    /// resampler then wants a [`reset`](Self::reset) before it goes on).
    pub fn process(&mut self, step: f64, out: &mut [[i16; C]], mut next: impl FnMut() -> Option<[i16; C]>) -> usize {
        let to_f = |f: [i16; C]| f.map(f32::from);
        if !self.ready {
            // x[0], x[1], x[2] from the input, x[-1] = x[0]
            for slot in self.hist.iter_mut().skip(1) {
                match next() {
                    Some(f) => *slot = to_f(f),
                    None => return 0,
                }
            }
            self.hist[0] = self.hist[1];
            self.frac = 0.0;
            self.ready = true;
        }
        for (written, o) in out.iter_mut().enumerate() {
            let t = self.frac as f32;
            let [p0, p1, p2, p3] = &self.hist;
            for c in 0..C {
                let y = catmull_rom(p0[c], p1[c], p2[c], p3[c], t);
                o[c] = y.round().clamp(-32768.0, 32767.0) as i16;
            }
            self.frac += step;
            while self.frac >= 1.0 {
                self.frac -= 1.0;
                self.hist.rotate_left(1);
                match next() {
                    Some(f) => self.hist[3] = to_f(f),
                    None => {
                        self.ready = false;
                        return written + 1;
                    }
                }
            }
        }
        out.len()
    }

    /// Input frames held inside (they still count as queued audio)
    pub fn held(&self) -> usize {
        if self.ready { 2 } else { 0 }
    }
}

/// 4-point Catmull-Rom at `t` between p1 (t = 0) and p2 (t = 1)
fn catmull_rom(p0: f32, p1: f32, p2: f32, p3: f32, t: f32) -> f32 {
    let a = -0.5 * p0 + 1.5 * p1 - 1.5 * p2 + 0.5 * p3;
    let b = p0 - 2.5 * p1 + 2.0 * p2 - 0.5 * p3;
    let c = -0.5 * p0 + 0.5 * p2;
    ((a * t + b) * t + c) * t + p1
}

/// The step of a [`FractionalResampler`] from the level of the queue in
/// front of it. The level is low-pass filtered (`LEVEL_TC_S`); a PI control
/// takes the filtered level to the target in some tens of seconds, the
/// integral holding a constant clock offset without a lasting error.
#[derive(Debug, Clone)]
pub struct LevelControl {
    rate: f64,
    target: f64,
    max: f64,
    level: f64,
    integral: f64,
    ppm: f64,
}

/// Time constant of the level's low-pass filter
const LEVEL_TC_S: f64 = 2.0;
/// PI gains on the level error in seconds: ωn 0.05 rad/s, damping 0.7.
/// Slow on purpose: the arrival of a radio link's packets wanders by
/// milliseconds over seconds, and a faster control turns that into pitch
/// (5 ms of level error is 350 ppm here, 0.6 cent). A clock offset is
/// taken up in about two minutes; the prefill covers the level's excursion
/// meanwhile (some ms per 100 ppm).
const KP: f64 = 0.07;
const KI: f64 = 0.0025;

impl LevelControl {
    /// `target`: the queue level to hold, in frames at `rate`; the step
    /// stays within `max_ppm` of 1
    pub fn new(rate: u32, target: usize, max_ppm: f64) -> LevelControl {
        LevelControl {
            rate: f64::from(rate.max(1)),
            target: target as f64,
            max: max_ppm * 1e-6,
            level: target as f64,
            integral: 0.0,
            ppm: 0.0,
        }
    }

    /// Starts from `level` (the queue was primed again); the integral, the
    /// clock offset learned so far, is kept
    pub fn restart(&mut self, level: usize) {
        self.level = level as f64;
    }

    /// Before `frames` output frames with `level` frames queued: the step
    /// for them
    pub fn update(&mut self, level: usize, frames: usize) -> f64 {
        let dt = frames as f64 / self.rate;
        self.level += (level as f64 - self.level) * (dt / LEVEL_TC_S).min(1.0);
        let error = (self.level - self.target) / self.rate;
        // Anti-windup: the integral does not grow while the step is held at
        // its limit in the same direction (a large error after priming
        // would otherwise wind it up and overshoot for tens of seconds)
        let limit = self.max / KI;
        let integral = (self.integral + error * dt).clamp(-limit, limit);
        let unclamped = KP * error + KI * integral;
        if unclamped.abs() <= self.max || (unclamped > 0.0) != (error > 0.0) {
            self.integral = integral;
        }
        let p = (KP * error + KI * self.integral).clamp(-self.max, self.max);
        self.ppm = p * 1e6;
        1.0 + p
    }

    /// The correction in effect: positive when the output reads the input
    /// faster than real time (the input's clock runs fast)
    pub fn ppm(&self) -> f64 {
        self.ppm
    }

    pub fn max_ppm(&self) -> f64 {
        self.max * 1e6
    }

    pub fn target(&self) -> usize {
        self.target as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_step_of_one_passes_the_input_through() {
        let input: Vec<[i16; 2]> = (0..1000).map(|i| [i as i16 * 7, -(i as i16)]).collect();
        let mut it = input.iter().copied();
        let mut r = FractionalResampler::<2>::new();
        let mut out = vec![[0i16; 2]; 900];
        assert_eq!(r.process(1.0, &mut out, || it.next()), 900);
        assert_eq!(out, input[..900]);
    }

    #[test]
    fn a_step_reads_that_much_input() {
        let mut fed = 0usize;
        let mut r = FractionalResampler::<1>::new();
        let mut out = vec![[0i16; 1]; 100_000];
        r.process(1.001, &mut out, || {
            fed += 1;
            Some([0])
        });
        // 100 000 x 1.001 frames read, plus the 3 of the history
        assert!((fed as i64 - 100_103).abs() <= 1, "{fed}");
    }

    #[test]
    fn running_out_stops_and_asks_for_a_reset() {
        let mut n = 10;
        let mut r = FractionalResampler::<1>::new();
        let mut out = vec![[0i16; 1]; 100];
        let written = r.process(1.0, &mut out, || {
            n -= 1;
            (n >= 0).then_some([1])
        });
        assert!((7..100).contains(&written), "{written}");
        assert_eq!(r.held(), 0);
    }

    #[test]
    fn the_control_learns_a_clock_offset_and_holds_the_target() {
        // The input arrives 1000 ppm fast; 10 ms pulls of 480 frames
        let (rate, target) = (48_000u32, 7200usize);
        let mut c = LevelControl::new(rate, target, 3000.0);
        let mut level = target as f64;
        for _ in 0..60_000 {
            let step = c.update(level as usize, 480);
            level += 480.0 * 1.001 - 480.0 * step;
        }
        assert!((c.ppm() - 1000.0).abs() < 20.0, "{}", c.ppm());
        assert!((level - target as f64).abs() < 48.0, "{level}");
        // Never past the limit
        let mut c = LevelControl::new(rate, target, 3000.0);
        assert!((c.update(48_000, 480) - 1.0).abs() <= 0.003 + 1e-12);
    }
}
