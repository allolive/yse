// SPDX-License-Identifier: GPL-2.0-or-later
//! Landing: H once per generation, before the first audible
//! sample, then frozen; afterwards the residual goes to the trim only.
//!
//! - H = δ_prev (− the global Virtual Sound offset, in that mode), where
//!   δ_prev is the settled δ of the previous generation in the same display
//!   mode (0 for the first one). Kodi's own audio delay is
//!   not in H: Kodi applies it itself by moving the picture, as on the direct
//!   path today, and δ is measured against Kodi's clock after that.
//! - A generation settles when the page says Kodi's start sync has settled
//!   and δ stayed within `spread_ns` over `window_ns`. Its mean δ becomes
//!   δ_prev for the next generation in that mode.
//! - Once settled, δ − δ_used goes to [`Trim::residual`]; nothing is
//!   inserted or dropped any more while audio is audible.

use std::collections::{HashMap, VecDeque};

use crate::page::Sample;
use crate::shm::sync;

/// the clock-trim interface (device code, phase 2); it receives the
/// residual between the driver points after a generation settled
pub trait Trim {
    fn residual(&mut self, residual_ns: f64, now_ns: u64);
    /// the residual and the audio's displacement since the landing, measured
    /// (positive: later; the renderer route, from its output's mapping): the
    /// loop runs on their difference (by default as `residual` would)
    fn residual_measured(&mut self, residual_ns: f64, _measured_ns: f64, now_ns: u64) {
        self.residual(residual_ns, now_ns)
    }
    /// the measured displacement counts from here (a new landing on the renderer route)
    fn reanchor(&mut self) {}
    /// (the rate it holds, the clock drift it measured): reported
    fn state(&self) -> (f64, f64) {
        (0.0, 0.0)
    }
    /// it moves a clock in hardware (the kernel's trim), whether or not it reaches the route now
    fn kernel(&self) -> bool {
        false
    }
    /// it acts on a clock now (a trim that reaches its route, not stood down)
    fn active(&self) -> bool {
        false
    }
    /// a new landing or the session's end: the loop starts over, nothing held
    fn reset(&mut self) {}
    /// the stream is on a new backend (opened or prepared again: the kernel
    /// reset the clock); whether the trim reaches it
    fn route(&mut self, _reaches: bool) {}
}

/// no trim
pub struct NoTrim;

impl Trim for NoTrim {
    fn residual(&mut self, _residual_ns: f64, _now_ns: u64) {}
}

/// records what it is given (tests)
#[derive(Default)]
pub struct Recorder {
    pub calls: Vec<(f64, u64)>,
}

impl Trim for Recorder {
    fn residual(&mut self, residual_ns: f64, now_ns: u64) {
        self.calls.push((residual_ns, now_ns));
    }
}

/// When a generation counts as settled. `spread_ns` is the ±1 ms model
/// figure read as a full spread; `window_ns` one second of
/// page samples.
#[derive(Clone, Copy, Debug)]
pub struct Settle {
    pub window_ns: u64,
    pub spread_ns: f64,
    pub min_samples: usize,
}

impl Default for Settle {
    fn default() -> Self {
        Settle { window_ns: 1_000_000_000, spread_ns: 1_000_000.0, min_samples: 8 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Phase {
    Idle,
    Landed { mode: u32, delta_used_ns: f64 },
    Settled { mode: u32, delta_used_ns: f64, delta_ns: f64 },
}

/// δ_prev per display mode: the engine's, across streams and core restarts
/// (a reopen in the same mode keeps the display pipeline)
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DeltaPrev {
    map: HashMap<u32, f64>,
    /// bumped at each change (the engine saves the map then)
    pub changes: u64,
}

impl DeltaPrev {
    pub fn get(&self, mode: u32) -> f64 {
        self.map.get(&mode).copied().unwrap_or(0.0)
    }
    pub fn set(&mut self, mode: u32, delta_ns: f64) {
        self.map.insert(mode, delta_ns);
        self.changes += 1;
    }
    pub fn entries(&self) -> impl Iterator<Item = (u32, f64)> + '_ {
        self.map.iter().map(|(&m, &d)| (m, d))
    }
}

/// a step of the settled residual between two samples that is no genlock
/// correction (those stay within its phase noise, 0.5 ms): a join whose audio
/// did not match its picture. Reported; the trim takes it, nothing is
/// inserted or dropped while audible
pub const JUMP_NS: f64 = 2_000_000.0;

pub struct Landing {
    pub phase: Phase,
    /// residual steps reported (tests)
    pub jumps: u32,
    /// the last residual given to the trim (settled), ns: reported
    pub last_residual_ns: Option<f64>,
    samples: VecDeque<(u64, f64)>,
    /// no step is read before this (a window after the last one)
    steps_from: u64,
    cfg: Settle,
    last_pub: u64,
    /// this generation's δ may become δ_prev: not once its route switched
    /// (the renderer's or a switch's landing is not the display pipeline's)
    learn: bool,
    /// the player's clock stepped inside this generation (or its residual
    /// did): its δ is never learned. On the box Kodi's acquisition clock
    /// step moved the clock -19 to -88 ms 1-4 s after each start or seek; the picture's δ against the clock moved with it, a generation
    /// settled on the stepped level (21.041 ms after -88 ms) and the next
    /// film landed 21 ms off its picture
    stepped: bool,
    /// the last clock sample at speed: (raw ns, us, speed, its picture's δ)
    clock_ref: Option<(i64, i64, f64, Option<f64>)>,
    /// a settled generation's sample outside its window, held back until the
    /// next says whether it is a step (a level) or one picture off: δ
    outlier: Option<f64>,
}

impl Landing {
    pub fn new(cfg: Settle) -> Self {
        Landing { phase: Phase::Idle, jumps: 0, last_residual_ns: None, samples: VecDeque::new(), steps_from: 0, cfg, last_pub: u64::MAX, learn: true, stepped: false, clock_ref: None, outlier: None }
    }

    /// the H, in ns, a landing in this display mode takes now
    pub fn target_ns(prev: &DeltaPrev, mode: u32, vs_offset_ns: i64) -> f64 {
        prev.get(mode) - vs_offset_ns as f64
    }

    /// H in frames at a rate, rounded to the nearest frame
    pub fn target_frames(prev: &DeltaPrev, mode: u32, vs_offset_ns: i64, rate: u32) -> i64 {
        (Self::target_ns(prev, mode, vs_offset_ns) * rate as f64 / 1e9).round() as i64
    }

    /// display mode not known yet (no page when the landing went out): the
    /// first sample's mode is taken
    pub const MODE_UNKNOWN: u32 = u32::MAX;

    /// a landing latch was applied with δ_prev of this mode; `learn`: its
    /// settled δ may become δ_prev (false on or after a route switch)
    pub fn landed(&mut self, prev: &DeltaPrev, mode: u32) {
        self.landed_learning(prev, mode, true);
    }

    /// A latch that keeps H (the plugin's LAND in the display mode H was taken for: a pause,
    /// a resume, trick play): landed again, with the H in effect, not δ_prev as it is now (one
    /// learned while the stream played is the next cut's or the next stream's)
    pub fn landed_keeping(&mut self, prev: &DeltaPrev, mode: u32, learn: bool) {
        let kept = match self.phase {
            Phase::Landed { mode: m, delta_used_ns } | Phase::Settled { mode: m, delta_used_ns, .. } if m == mode => Some(delta_used_ns),
            _ => None,
        };
        self.landed_learning(prev, mode, learn);
        if let (Some(d), Phase::Landed { delta_used_ns, .. }) = (kept, &mut self.phase) {
            *delta_used_ns = d;
        }
    }

    pub fn landed_learning(&mut self, prev: &DeltaPrev, mode: u32, learn: bool) {
        self.learn = learn;
        self.stepped = false;
        self.clock_ref = None;
        self.phase = Phase::Landed { mode, delta_used_ns: prev.get(mode) };
        self.samples.clear();
        self.last_residual_ns = None;
        self.outlier = None;
    }

    /// the player's clock against the raw clock since the last sample, and
    /// the picture's δ with it: a clock step (more than [`JUMP_NS`]) that
    /// moves δ by more than [`JUMP_NS`] too is the player moving its clock
    /// under the picture (Kodi's acquisition). A seamless clip join moves the
    /// clock and the pictures' PTS together: δ stays, nothing is said
    fn clock_step(&mut self, p: &crate::page::Picture) -> Option<f64> {
        if p.clock_raw_ns == 0 || p.clock_speed <= 0.0 {
            self.clock_ref = None;
            return None;
        }
        let delta = p.delta_ns();
        let r = self.clock_ref.replace((p.clock_raw_ns, p.clock_us, p.clock_speed, delta));
        let (raw, us, speed, d0) = r?;
        if speed != p.clock_speed || p.clock_raw_ns < raw {
            return None;
        }
        let expect_ns = us as f64 * 1000.0 + (p.clock_raw_ns - raw) as f64 * speed;
        let step = p.clock_us as f64 * 1000.0 - expect_ns;
        let moved = matches!((d0, delta), (Some(a), Some(b)) if (b - a).abs() > JUMP_NS);
        (step.abs() > JUMP_NS && moved).then_some(step)
    }

    /// the window's mean over its newest even count of samples. Under 3:2
    /// pulldown δ alternates frame by frame, and the mean over an odd count
    /// holds one phase once more than the other: off by the cadence's spread
    /// over the count (8 ms over 19 samples: -12.511 ms for -12.3, measured in
    /// the rig; on the box 8 ms over 23, 0.35 ms). An even count holds whole
    /// cadences, its mean is the cadence's exactly; for a longer cadence it is
    /// off by no more than the plain mean
    fn cadence_mean(samples: &VecDeque<(u64, f64)>) -> f64 {
        let n = samples.len() & !1;
        if n == 0 {
            return samples.iter().map(|x| x.1).sum::<f64>() / samples.len().max(1) as f64;
        }
        samples.iter().skip(samples.len() - n).map(|x| x.1).sum::<f64>() / n as f64
    }

    /// a new page sample (called once per publish)
    ///
    /// The picture's δ need not be one value: under 3:2 pulldown (24p on a
    /// 59.94 Hz display) each frame's first scan-out is a refresh early or
    /// late in turn, a cadence and no error. So a generation settles on its
    /// mean: once a window of samples is covered and the means of its two
    /// halves agree within `spread_ns` (a cadence repeats inside each half;
    /// a δ still moving does not agree), the window's mean is the settled δ.
    /// Settled, the trim is given the residual of that mean over the last
    /// window; a step is a value outside what the window held.
    pub fn sample(&mut self, prev: &mut DeltaPrev, now: u64, s: &Sample, trim: &mut dyn Trim) {
        self.sample_measured(prev, now, s, trim, None)
    }

    /// as `sample`, the audio's displacement since the landing measured
    /// (`Trim::residual_measured`): the renderer route
    pub fn sample_measured(&mut self, prev: &mut DeltaPrev, now: u64, s: &Sample, trim: &mut dyn Trim, measured_ns: Option<f64>) {
        if s.pub_count == self.last_pub {
            return;
        }
        self.last_pub = s.pub_count;
        if let Some(step) = self.clock_step(&s.picture)
            && !matches!(self.phase, Phase::Idle)
        {
            if !self.stepped && self.learn {
                crate::yse_log!("core: the player's clock jumped {:+.1} ms under the picture with no generation: this generation's delta is not learned", step / 1e6);
            }
            self.stepped = true;
        }
        let Some(delta) = s.picture.delta_ns() else { return };
        let (mode, delta_used_ns) = match self.phase {
            Phase::Idle => return,
            Phase::Landed { mode, delta_used_ns } | Phase::Settled { mode, delta_used_ns, .. } => (mode, delta_used_ns),
        };
        let mode = if mode == Self::MODE_UNKNOWN {
            self.phase = Phase::Landed { mode: s.display_mode, delta_used_ns };
            s.display_mode
        } else {
            mode
        };
        if s.display_mode != mode {
            return;
        }
        // settled: a value outside what the window held (its cadence too),
        // by more than a genlock correction's phase noise, is a step (a join
        // whose audio did not match): said once, and the window starts over
        // at the new level, so the trim follows the new mean
        if let Phase::Settled { .. } = self.phase
            && !self.samples.is_empty()
            && now >= self.steps_from
        {
            let (lo, hi) = self.samples.iter().fold((f64::MAX, f64::MIN), |(lo, hi), x| (lo.min(x.1), hi.max(x.1)));
            let outside = delta < lo - JUMP_NS || delta > hi + JUMP_NS;
            // A step is a level: one sample outside is held back (not in the
            // window, nothing to the trim) until the next says. On the box
            // (batch 2) the first sample after each clock restart read one
            // refresh (41.7 ms) under the level and the next ones on it again:
            // taken for a step, the window started over on it, the trim was
            // given its mean, and the log said the trim would take 834 s
            let held = self.outlier.take();
            if outside && held.is_none() {
                self.outlier = Some(delta);
                return;
            }
            if !outside && let Some(d) = held {
                crate::yse_log!(
                    "core: one sample of the picture's residual {:+.1} ms off its level, the next on it again: no step, left out",
                    (d - Self::cadence_mean(&self.samples)) / 1e6
                );
            }
            if outside {
                let was = Self::cadence_mean(&self.samples) - delta_used_ns;
                let r = delta - delta_used_ns;
                self.jumps += 1;
                self.stepped = true;
                let budget = crate::trim::BUDGET;
                crate::yse_log!(
                    "core: the picture's residual stepped {:+.1} ms to {:+.1} ms with no generation (a join whose audio did not match?): the trim takes it, at most {:.0} ppm, about {:.0} s",
                    (r - was) / 1e6,
                    r / 1e6,
                    budget * 1e6,
                    r.abs() / 1e9 / budget
                );
                self.samples.clear();
                // the new level's own cadence is learned over a window first
                self.steps_from = now + self.cfg.window_ns;
            }
        }
        self.samples.push_back((now, delta));
        while let Some(&(t, _)) = self.samples.front() {
            if now - t > self.cfg.window_ns {
                self.samples.pop_front();
            } else {
                break;
            }
        }
        let covered = match (self.samples.front(), self.samples.back()) {
            (Some(a), Some(b)) => b.0 - a.0 >= self.cfg.window_ns * 9 / 10,
            _ => false,
        };
        let n = self.samples.len();
        let mean = Self::cadence_mean(&self.samples);
        if let Phase::Settled { .. } = self.phase {
            // the residual of the mean so far (a whole window once covered)
            self.last_residual_ns = Some(mean - delta_used_ns);
            match measured_ns {
                Some(d) => trim.residual_measured(mean - delta_used_ns, d, now),
                None => trim.residual(mean - delta_used_ns, now),
            }
            return;
        }
        if n < self.cfg.min_samples || !covered {
            return;
        }
        match self.phase {
            Phase::Landed { .. } => {
                if s.sync_state != sync::SETTLED {
                    return;
                }
                let half = |it: &mut dyn Iterator<Item = &(u64, f64)>, k: usize| it.map(|x| x.1).sum::<f64>() / k as f64;
                let k = n / 2;
                let first = half(&mut self.samples.iter().take(k), k);
                let second = half(&mut self.samples.iter().skip(n - k), k);
                if (first - second).abs() > self.cfg.spread_ns {
                    return;
                }
                if self.learn && !self.stepped {
                    prev.set(mode, mean);
                }
                self.phase = Phase::Settled { mode, delta_used_ns, delta_ns: mean };
            }
            Phase::Settled { .. } => {}
            Phase::Idle => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::page::Picture;

    fn sample(n: u64, delta_ms: f64, mode: u32, state: u32) -> Sample {
        let raw = 1_000_000_000i64;
        Sample {
            sync_state: state,
            display_mode: mode,
            pub_count: n,
            picture: Picture {
                t_vblank_mono_ns: raw + (delta_ms * 1e6) as i64,
                pts_us: 0,
                clock_us: 0,
                clock_raw_ns: raw,
                clock_speed: 1.0,
                pair_mono_ns: 0,
                pair_raw_ns: 0,
            },
            ..Default::default()
        }
    }

    #[test]
    fn the_first_generation_lands_on_zero_then_learns_its_delta() {
        let mut l = Landing::new(Settle::default());
        let mut d = DeltaPrev::default();
        let mut t = Recorder::default();
        assert_eq!(Landing::target_ns(&d, 1, 0), 0.0);
        l.landed(&d, 1);
        // starting: never settles
        for i in 0..30 {
            l.sample(&mut d, i * 50_000_000, &sample(i, 12.0, 1, sync::STARTING), &mut t);
        }
        assert!(matches!(l.phase, Phase::Landed { .. }));
        for i in 30..60 {
            l.sample(&mut d, i * 50_000_000, &sample(i, 12.0 + (i % 3) as f64 * 0.1, 1, sync::SETTLED), &mut t);
        }
        let Phase::Settled { delta_ns, delta_used_ns, .. } = l.phase else { panic!("{:?}", l.phase) };
        assert!((delta_ns - 12.1e6).abs() < 0.2e6);
        assert_eq!(delta_used_ns, 0.0);
        // the next generation in mode 1 takes it whole (Kodi's audio delay is Kodi's)
        assert!((Landing::target_ns(&d, 1, 0) - delta_ns).abs() < 1.0);
        assert_eq!(Landing::target_ns(&d, 2, 0), 0.0);
        assert_eq!(Landing::target_frames(&d, 1, 0, 48000), (delta_ns * 48000.0 / 1e9).round() as i64);
    }

    #[test]
    fn after_settling_only_the_trim_sees_the_residual() {
        let mut l = Landing::new(Settle::default());
        let mut d = DeltaPrev::default();
        let mut t = Recorder::default();
        l.landed(&d, 1);
        for i in 0..40 {
            l.sample(&mut d, i * 50_000_000, &sample(i, 5.0, 1, sync::SETTLED), &mut t);
        }
        assert!(matches!(l.phase, Phase::Settled { .. }));
        let before = t.calls.len();
        l.sample(&mut d, 41 * 50_000_000, &sample(41, 5.4, 1, sync::SETTLED), &mut t);
        assert_eq!(t.calls.len(), before + 1);
        // the residual of the window's mean against δ_used (0 for the first
        // generation): a window of 5.4 later, 5.4
        for i in 42..70 {
            l.sample(&mut d, i * 50_000_000, &sample(i, 5.4, 1, sync::SETTLED), &mut t);
        }
        assert!((t.calls.last().unwrap().0 - 5.4e6).abs() < 1.0, "{:?}", t.calls.last());
        // a new generation re-lands with the settled δ and starts over
        l.landed(&d, 1);
        let Phase::Landed { delta_used_ns, .. } = l.phase else { panic!() };
        assert!((delta_used_ns - 5e6).abs() < 1.0);
    }

    /// a δ learned while the stream plays changes no H at its pause or resume (the plugin's LAND
    /// in the same mode keeps it): landed again with the H in effect; a cut takes the new δ_prev
    #[test]
    fn a_pause_after_learning_keeps_the_h_in_effect() {
        let mut l = Landing::new(Settle::default());
        let mut d = DeltaPrev::default();
        let mut t = Recorder::default();
        l.landed(&d, 1);
        for i in 0..40 {
            l.sample(&mut d, i * 50_000_000, &sample(i, 5.0, 1, sync::SETTLED), &mut t);
        }
        assert!((d.get(1) - 5e6).abs() < 1.0);
        l.landed_keeping(&d, 1, false);
        assert!(matches!(l.phase, Phase::Landed { delta_used_ns, .. } if delta_used_ns == 0.0), "{:?}", l.phase);
        l.landed(&d, 1);
        assert!(matches!(l.phase, Phase::Landed { delta_used_ns, .. } if (delta_used_ns - 5e6).abs() < 1.0), "{:?}", l.phase);
        // another display mode: its own δ_prev
        l.landed_keeping(&d, 2, false);
        assert!(matches!(l.phase, Phase::Landed { delta_used_ns, .. } if delta_used_ns == 0.0), "{:?}", l.phase);
    }

    #[test]
    fn a_wandering_delta_does_not_settle() {
        let mut l = Landing::new(Settle::default());
        let mut d = DeltaPrev::default();
        let mut t = Recorder::default();
        l.landed(&d, 1);
        // still moving: 3 ms a second
        for i in 0..60 {
            l.sample(&mut d, i * 50_000_000, &sample(i, i as f64 * 0.15, 1, sync::SETTLED), &mut t);
        }
        assert!(matches!(l.phase, Phase::Landed { .. }), "{:?}", l.phase);
        assert!(t.calls.is_empty());
    }

    /// 24p on a 59.94 Hz display (3:2 pulldown): the frames are shown for
    /// three refreshes and two in turn, so each one's first scan-out is early
    /// or late against its due time by a refresh in a repeating cadence (on
    /// the box -16.3 and -8.3 ms). The generation settles on the cadence's
    /// mean, and no step is read inside the cadence
    #[test]
    fn a_pulldown_cadence_settles_on_its_mean() {
        // one sample a frame on the box (41.7 ms: 23 or 24 in the window);
        // one a 50.6 ms write in the rig (19 or 20): an odd count as often as
        // an even one, and the mean is the cadence's exactly either way
        for step in [41_708_333u64, 50_600_000, 52_000_000, 47_000_000] {
            let mut l = Landing::new(Settle::default());
            let mut d = DeltaPrev::default();
            let mut t = Recorder::default();
            l.landed(&d, 7);
            let cad = [-16.3, -8.3];
            for i in 0..120u64 {
                l.sample(&mut d, i * step, &sample(i, cad[(i % 2) as usize], 7, sync::SETTLED), &mut t);
            }
            let Phase::Settled { delta_ns, .. } = l.phase else { panic!("never settled: {:?}", l.phase) };
            assert!((delta_ns - (-12.3e6)).abs() < 1.0, "step {step}: {delta_ns}");
            assert!((d.get(7) - delta_ns).abs() < 1.0);
            assert_eq!(l.jumps, 0, "the cadence is no step");
            // the trim sees the mean's residual, not each frame's, and that
            // residual does not flip with the window's count
            assert!(!t.calls.is_empty());
            for &(r, _) in &t.calls {
                assert!((r - (-12.3e6)).abs() < 1.0, "step {step}: {r}");
            }
            // a real step on top of the cadence is still read, once
            for i in 120..200u64 {
                l.sample(&mut d, i * step, &sample(i, cad[(i % 2) as usize] + 18.0, 7, sync::SETTLED), &mut t);
            }
            assert_eq!(l.jumps, 1);
            let r = t.calls.last().unwrap().0;
            assert!((r - 5.7e6).abs() < 1.0, "step {step}: {r}");
        }
    }

    /// On the box (batch 2, every un-pause): the first sample after the
    /// clock's restart read one refresh (41.7 ms) under the settled level,
    /// the next ones on it again. One sample is no step: not said, not in the
    /// window, never given to the trim. Two in a row are one, said once
    #[test]
    fn one_sample_off_its_level_is_no_step() {
        let mut l = Landing::new(Settle::default());
        let mut d = DeltaPrev::default();
        let mut t = Recorder::default();
        l.landed(&d, 1);
        let step = 41_708_333u64;
        for i in 0..60u64 {
            l.sample(&mut d, i * step, &sample(i, 1.3, 1, sync::SETTLED), &mut t);
        }
        assert!(matches!(l.phase, Phase::Settled { .. }), "{:?}", l.phase);
        let before = t.calls.len();
        l.sample(&mut d, 60 * step, &sample(60, 1.3 - 41.7, 1, sync::SETTLED), &mut t);
        for i in 61..120u64 {
            l.sample(&mut d, i * step, &sample(i, 1.3, 1, sync::SETTLED), &mut t);
        }
        assert_eq!(l.jumps, 0, "one picture off is no step");
        assert!(t.calls.len() > before);
        for &(r, _) in &t.calls[before..] {
            assert!((r - 1.3e6).abs() < 1.0, "the trim given {r}: the sample was in its mean");
        }
        // the level itself moving: two samples in a row off it
        for i in 120..200u64 {
            l.sample(&mut d, i * step, &sample(i, 1.3 - 41.7, 1, sync::SETTLED), &mut t);
        }
        assert_eq!(l.jumps, 1);
        assert!((t.calls.last().unwrap().0 - (1.3e6 - 41.7e6)).abs() < 1.0, "{:?}", t.calls.last());
    }

    #[test]
    fn a_landing_before_the_page_takes_the_first_samples_mode() {
        let mut l = Landing::new(Settle::default());
        let mut d = DeltaPrev::default();
        let mut t = Recorder::default();
        l.landed(&d, Landing::MODE_UNKNOWN);
        for i in 0..40 {
            l.sample(&mut d, i * 50_000_000, &sample(i, 7.0, 3, sync::SETTLED), &mut t);
        }
        assert!(matches!(l.phase, Phase::Settled { mode: 3, .. }), "{:?}", l.phase);
        assert!((d.get(3) - 7e6).abs() < 1.0);
    }

    /// a generation that went through a route switch (Virtual Sound On or
    /// Off) settles, and goes to the trim, but is never what the next one
    /// lands with (on the box: -24.8 ms learned there, the next film 17 ms off)
    #[test]
    fn a_route_switched_generation_is_not_learned() {
        let mut l = Landing::new(Settle::default());
        let mut d = DeltaPrev::default();
        let mut t = Recorder::default();
        l.landed_learning(&d, 1, false);
        for i in 0..40 {
            l.sample(&mut d, i * 50_000_000, &sample(i, -24.8, 1, sync::SETTLED), &mut t);
        }
        assert!(matches!(l.phase, Phase::Settled { .. }));
        assert_eq!(d.get(1), 0.0);
        assert_eq!(d.changes, 0);
    }

    /// a publish at raw `t` with the player's clock `off` ns from it, the
    /// frame due now, its vblank `delta_ms` later
    fn clocked(n: u64, t: i64, off: i64, delta_ms: f64) -> Sample {
        let us = (t + off) / 1000;
        Sample {
            sync_state: sync::SETTLED,
            display_mode: 1,
            pub_count: n,
            picture: Picture {
                t_vblank_mono_ns: t + (delta_ms * 1e6) as i64,
                pts_us: us,
                clock_us: us,
                clock_raw_ns: t,
                clock_speed: 1.0,
                pair_mono_ns: 0,
                pair_raw_ns: 0,
            },
            ..Default::default()
        }
    }

    /// On the box Kodi's acquisition clock step moved its clock -88 ms a
    /// second after a seek; the picture's δ against the clock moved with it and the
    /// generation settled on the stepped level, learned for the next film
    /// (which landed 21 ms off its picture). A generation whose clock stepped
    /// settles (the trim follows it) and is not learned; a steady one is
    #[test]
    fn a_generation_whose_clock_stepped_is_not_learned() {
        let step = 41_708_333i64;
        // steady: learned
        let mut l = Landing::new(Settle::default());
        let mut d = DeltaPrev::default();
        let mut t = Recorder::default();
        l.landed(&d, 1);
        for i in 0..60 {
            l.sample(&mut d, i as u64 * step as u64, &clocked(i as u64, 1_000_000_000 + i * step, 5_000_000, 1.0), &mut t);
        }
        assert!(matches!(l.phase, Phase::Settled { .. }));
        assert!((d.get(1) - 1e6).abs() < 1.0, "{}", d.get(1));
        // the clock steps -25 ms before the window settles: the picture's δ
        // against it moves +25 ms; it settles there, and nothing is learned
        let mut l = Landing::new(Settle::default());
        let changes = d.changes;
        l.landed(&d, 1);
        for i in 0..80i64 {
            let (off, delta) = if i < 10 { (5_000_000, 0.5) } else { (5_000_000 - 25_000_000, 25.5) };
            l.sample(&mut d, i as u64 * step as u64, &clocked(100 + i as u64, 1_000_000_000 + i * step, off, delta), &mut t);
        }
        let Phase::Settled { delta_ns, .. } = l.phase else { panic!("{:?}", l.phase) };
        assert!((delta_ns - 25.5e6).abs() < 1.0, "{delta_ns}");
        assert_eq!(d.changes, changes, "a stepped generation is not learned");
        assert!((d.get(1) - 1e6).abs() < 1.0);
        // a seamless clip join: the clock and the pictures' PTS jump 5 s
        // together, δ stays; learned
        let mut l = Landing::new(Settle::default());
        l.landed(&d, 1);
        for i in 0..60i64 {
            let off = if i < 10 { 0 } else { 5_000_000_000 };
            l.sample(&mut d, i as u64 * step as u64, &clocked(200 + i as u64, 5_000_000_000 + i * step, off, 3.0), &mut t);
        }
        assert!((d.get(1) - 3e6).abs() < 1.0, "a clip join is learned: {}", d.get(1));
        // a new generation lands on what the steady one learned, and learns again
        l.landed(&d, 1);
        for i in 0..60i64 {
            l.sample(&mut d, i as u64 * step as u64, &clocked(300 + i as u64, 9_000_000_000 + i * step, 0, 2.0), &mut t);
        }
        assert!((d.get(1) - 2e6).abs() < 1.0, "{}", d.get(1));
    }

    #[test]
    fn a_republished_sample_counts_once() {
        let mut l = Landing::new(Settle { min_samples: 3, window_ns: 100, spread_ns: 1.0 });
        let mut d = DeltaPrev::default();
        let mut t = Recorder::default();
        l.landed(&d, 1);
        for i in 0..10 {
            l.sample(&mut d, i * 50, &sample(7, 1.0, 1, sync::SETTLED), &mut t);
        }
        assert!(matches!(l.phase, Phase::Landed { .. }));
    }
}

#[cfg(test)]
mod prev_tests {
    use super::*;
    use crate::page::Picture;

    /// What one stream learned stands for the next in the
    /// same display mode (a reopen keeps the display pipeline)
    #[test]
    fn a_new_landing_in_the_same_mode_takes_what_an_earlier_one_learned() {
        let mut d = DeltaPrev::default();
        let mut t = Recorder::default();
        let mut first = Landing::new(Settle::default());
        first.landed(&d, 4);
        for i in 0..40u64 {
            let raw = 1_000_000_000i64;
            let s = Sample {
                sync_state: sync::SETTLED,
                display_mode: 4,
                pub_count: i,
                picture: Picture { t_vblank_mono_ns: raw + 9_000_000, clock_raw_ns: raw, clock_speed: 1.0, ..Default::default() },
                ..Default::default()
            };
            first.sample(&mut d, i * 50_000_000, &s, &mut t);
        }
        drop(first);
        let mut second = Landing::new(Settle::default());
        second.landed(&d, 4);
        assert!(matches!(second.phase, Phase::Landed { delta_used_ns, .. } if (delta_used_ns - 9e6).abs() < 1.0));
        assert!((Landing::target_ns(&d, 4, 0) - 9e6).abs() < 1.0);
        assert_eq!(Landing::target_ns(&d, 5, 0), 0.0);
    }
}
