// SPDX-License-Identifier: GPL-2.0-or-later
//! Reading a PCM stream between its frames, a little faster or slower: the HDMI copy's clock
//! correction where no clock trim reaches the HDMI (engine/beside.rs).
//!
//! - A full-band Kaiser-windowed sinc, `HALF` frames each side of the point read (beta 9: side
//!   lobes 90 dB down), its table `PHASES` points between two frames, read between two points
//!   linearly. On a whole frame it is that frame bit for bit (the sinc is 1 there and 0 on every
//!   other frame), so a stream read at speed 1 from a whole frame is the stream unchanged.
//! - The speed moves at most `MOST` off 1 (0.2 %, 3.5 cents): the pitch JND of a steady tone at
//!   its most acute, about 0.2 % from 500 Hz to 2 kHz at 40 dB SL and more (Wier, Jesteadt and
//!   Green 1977, "Frequency discrimination as a function of frequency and sensation level",
//!   JASA 61(1)), binaurald's warp limit (player/warp.rs MOST) for the same reason.
//! - The loop (`Follow`): the copy's displacement against its instant, averaged over `WINDOW_NS`;
//!   the clock's own drift measured from how that moves less the speed applied, filtered over
//!   `TAU_DRIFT_S`, cancelled, and what is left walked out over `TAU_S`. The drift's estimate
//!   does not depend on the displacement's own loop (what the displacement moved by plus the
//!   speed applied is the drift whatever the speed), so the two time constants are free of each
//!   other and the loop stable for any pair: `TAU_S` is the trim's own time constant's tenth
//!   (trim::TAU_S, which a hardware clock's slew limit sets; a resampler moves at once),
//!   `TAU_DRIFT_S` the trim's.
//! - It reads frame for frame, the stream bit for bit, until the displacement leaves the trim's
//!   deadband (trim::DEADBAND_S, 0.5 ms: what the trim holds the HDMI inside with Virtual Sound
//!   off, the picture's genlock phase noise); from then on (`engaged`) it follows the clock.
//!   Two clocks that do not drift apart, their instant not moving, are never resampled.
//! - Inside that deadband the copy is held to the nearest whole frame of its instant
//!   (`Follow::new`'s `frame_s`): a displacement past half a frame asks one whole frame
//!   (`take_hold`), which the reader walks at the speed's limit (`MOST`: a frame in 10 ms at
//!   48 kHz) and lands on exactly, the caller giving the displacement with what is left of it
//!   taken out, and the copy reads frame for frame again on the far side, the stream bit for
//!   bit, half a frame or less off. A placement puts whole frames, half a frame off at most,
//!   and nothing else kept it there: the told line settling after the placement, or the clocks
//!   parting, moved the instant on under the copy, which stayed where it was until the trim's
//!   deadband, 24 frames. The rig: the copy
//!   0.5 to 1.0 frames off its instant in 17 runs of 29 of tests/beside.rs
//!   `a_renderer_resuming_late_keeps_the_hdmi_on_its_instant`, the core's own displacement
//!   saying the same, read on top of the told delay's own spread: 2.17 frames against the
//!   2.0 the HDMI is held to, 1 run in 16. The loop engages once what those walks took out
//!   and what is left are the deadband off together (`held`): a clock that parts is followed
//!   by the loop as before, held to the nearest frame by those walks until then.
//! - What the instant itself is known to move at is fed forward (`step`'s `ff`): on the renderer
//!   route the told timeline follows the renderer, which plays the rate the engine asks of it
//!   (its clock's correction and a late release's repay, what it says it applies). That speed is
//!   applied at once, each step, and the loop above (its drift, its deadband) sees only what it
//!   leaves: the two clocks' own difference. Left to the loop, the HDMI walked off the told
//!   instant at the renderer's rate until the deadband, 24 frames (the rig: 3.9 to 21 frames
//!   off in 12 s, the renderer's card and the HDMI's on one clock, the renderer asked -30 ppm).
//! - A step of the instant the caller knows (`known_step`: the renderer's timing moved as a
//!   whole, as it says) is no noise of the reads: it is walked out at once at the speed's limit
//!   (`MOST`, less what the rest of the speed takes), whatever its size, inside the deadband too,
//!   and kept out of what the loop sees (its displacement, its drift) until it is. Once through,
//!   it is checked (`walk_check`, `walk_missed`): the displacement the loop sees in the first
//!   window after it stands where the window before it and the loop's own speed since put it
//!   when the told instant stepped by the step and the walk moved the copy by it; off by about
//!   the step when either did not.
//!
//! Nothing here allocates once made.

/// Frames read each side of a point.
pub const HALF: usize = 48;
const TAPS: usize = 2 * HALF;
/// Points between two frames in the table.
const PHASES: usize = 512;
const BETA: f64 = 9.0;
/// The most the speed moves off 1 (0.2 %: the module doc).
pub const MOST: f64 = 2e-3;
/// The displacement's time constant, s.
pub const TAU_S: f64 = crate::trim::TAU_S / 10.0;
/// The drift's filter, s.
pub const TAU_DRIFT_S: f64 = crate::trim::TAU_S;
/// The displacement is averaged over this long before the loop moves (its reads a tick apart
/// carry the pointer's jitter, a frame's fraction: over 100 ms that is under a ppm).
pub const WINDOW_NS: u64 = 100_000_000;

fn bessel_i0(x: f64) -> f64 {
    let (mut sum, mut term, mut k) = (1.0, 1.0, 1.0);
    loop {
        term *= (x / (2.0 * k)) * (x / (2.0 * k));
        sum += term;
        if term < 1e-17 * sum {
            return sum;
        }
        k += 1.0;
    }
}

/// The table: row p (p / PHASES of a frame past a frame), tap m (frame m + 1 - HALF from it)
pub struct Table {
    h: Vec<f32>,
}

impl Table {
    pub fn new() -> Table {
        let mut h = vec![0f32; (PHASES + 1) * TAPS];
        let i0b = bessel_i0(BETA);
        for p in 0..=PHASES {
            let f = p as f64 / PHASES as f64;
            for m in 0..TAPS {
                let j = m as f64 + 1.0 - HALF as f64;
                let t = j - f;
                let v = if t == 0.0 {
                    1.0
                } else if f == 0.0 {
                    0.0 // a whole frame: exactly none of the others
                } else {
                    let x = t / HALF as f64;
                    let w = if x.abs() >= 1.0 { 0.0 } else { bessel_i0(BETA * (1.0 - x * x).sqrt()) / i0b };
                    (std::f64::consts::PI * t).sin() / (std::f64::consts::PI * t) * w
                };
                h[p * TAPS + m] = v as f32;
            }
        }
        Table { h }
    }

    /// The value at `frac` (0..1) past frame `at` of one channel, `x(k)` its frames
    pub fn read(&self, at: i64, frac: f64, x: impl Fn(i64) -> f64) -> f64 {
        if frac == 0.0 {
            return x(at);
        }
        let q = frac * PHASES as f64;
        let p = (q as usize).min(PHASES - 1);
        let a = q - p as f64;
        let (r0, r1) = (&self.h[p * TAPS..(p + 1) * TAPS], &self.h[(p + 1) * TAPS..(p + 2) * TAPS]);
        let mut s = 0.0;
        for m in 0..TAPS {
            let c = r0[m] as f64 + a * (r1[m] as f64 - r0[m] as f64);
            s += c * x(at + m as i64 + 1 - HALF as i64);
        }
        s
    }
}

impl Default for Table {
    fn default() -> Self {
        Self::new()
    }
}

/// The one table, made once (`prime`: before the first tick)
pub fn table() -> &'static Table {
    static T: std::sync::OnceLock<Table> = std::sync::OnceLock::new();
    T.get_or_init(Table::new)
}

/// made before the engine ticks: nothing of it is made on a tick
pub fn prime() {
    let _ = table();
}

/// A sample of a frame as a number, in the stream's format (full scale 1)
pub fn sample(b: &[u8], format: i32) -> f64 {
    use crate::shm::fmt;
    match format {
        fmt::S16_LE => i16::from_le_bytes([b[0], b[1]]) as f64 / 32768.0,
        fmt::S24_LE => ((i32::from_le_bytes([b[0], b[1], b[2], b[3]]) << 8) >> 8) as f64 / 8388608.0,
        fmt::S24_3LE => ((i32::from_le_bytes([0, b[0], b[1], b[2]])) >> 8) as f64 / 8388608.0,
        fmt::S32_LE => i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64 / 2147483648.0,
        fmt::FLOAT_LE => f32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64,
        _ => 0.0,
    }
}

/// A number as a sample in the stream's format, rounded and held to full scale
pub fn put(b: &mut [u8], format: i32, v: f64) {
    use crate::shm::fmt;
    let q = |full: f64, lo: f64, hi: f64| (v * full).round().clamp(lo, hi);
    match format {
        fmt::S16_LE => b[..2].copy_from_slice(&(q(32768.0, -32768.0, 32767.0) as i16).to_le_bytes()),
        fmt::S24_LE => b[..4].copy_from_slice(&(q(8388608.0, -8388608.0, 8388607.0) as i32).to_le_bytes()),
        fmt::S24_3LE => b[..3].copy_from_slice(&(q(8388608.0, -8388608.0, 8388607.0) as i32).to_le_bytes()[..3]),
        fmt::S32_LE => b[..4].copy_from_slice(&(q(2147483648.0, -2147483648.0, 2147483647.0) as i32).to_le_bytes()),
        fmt::FLOAT_LE => b[..4].copy_from_slice(&(v as f32).to_le_bytes()),
        _ => {}
    }
}

/// A known step's walk, checked (`Follow::walk_check`: its size and how far it left the copy,
/// ns), missed: the copy left nearer the step's size than none, and by half a frame or more
/// (`npf` ns), what a placement itself puts a frame to. The told instant did not step with the
/// renderer's timing, or the walk was not played
pub fn walk_missed(size: f64, off: f64, npf: f64) -> bool {
    off.abs() > (size.abs() / 2.0).max(npf / 2.0)
}

/// The speed's loop: the copy's displacement in, the speed off 1 out (positive: the stream read
/// faster, heard sooner)
#[derive(Clone, Copy, Debug, Default)]
pub struct Follow {
    /// the speed applied (fraction): what is fed forward and the loop's own
    pub rate: f64,
    /// the loop's own part of it (what the feed-forward leaves)
    corr: f64,
    /// the clock's own drift measured (fraction: positive, the copy later and later)
    pub drift: f64,
    /// the displacement left the deadband once: the loop follows the clock from then
    pub engaged: bool,
    /// a frame (s): until the loop engages, the copy is held to the nearest whole frame of its
    /// instant (0: not held); the whole frames asked of the reader and not taken yet (as the
    /// displacement: positive, read ahead); and what those frames took out since the placement
    /// (s, as the displacement): with what is left, what the displacement would be without them
    frame: f64,
    hold: f64,
    held: f64,
    sum: f64,
    n: u32,
    since: u64,
    last: Option<(f64, u64)>,
    /// a known step not walked out yet (ns, as `step`'s displacement), the part of the speed
    /// walking it, and the last step's instant and interval
    walk: f64,
    walk_rate: f64,
    at: Option<u64>,
    dt: u64,
    /// what the loop's own speed and the drift it cancels have moved the copy by (ns, as `step`'s
    /// displacement), run on at each step, and its mean over the window filling and the last
    own: f64,
    own_rate: f64,
    sum_own: f64,
    last_own: f64,
    /// a known step's walk under way, to be checked once it is through (`walk_check`)
    check: Option<WalkCheck>,
    /// a walk checked: its size, and how far the displacement it left stands from where the
    /// one before it and the loop's own speed put it (ns, as `step`'s displacement)
    walked: Option<(f64, f64)>,
}

/// A known step's walk (`Follow::known_step`) as it goes: its size (ns), the displacement the
/// loop saw in the window before it and what its own speed had moved it by then, and when the
/// walk was through
#[derive(Clone, Copy, Debug)]
struct WalkCheck {
    size: f64,
    before: f64,
    own_before: f64,
    through: Option<u64>,
}

impl Follow {
    /// A loop held to the nearest whole frame of its instant (a frame `frame_s` long) until it
    /// engages; 0: not held, the displacement left as it is inside the deadband
    pub fn new(frame_s: f64) -> Follow {
        Follow { frame: frame_s, ..Default::default() }
    }

    /// The whole frames asked since the last call (positive: read that many ahead, heard
    /// sooner), for the reader to walk at the speed's limit and land on exactly. From the next
    /// step on, the displacement given is to have what is left of them taken out (frames left
    /// times a frame): the loop sees the copy where it stands once they are walked
    pub fn take_hold(&mut self) -> f64 {
        std::mem::take(&mut self.hold)
    }

    /// One displacement `d_ns` (positive: heard late) at `now`, the instant moving at `ff` (a
    /// fraction, positive: its content sooner and sooner) against the clock the copy is read on
    /// as far as that is known: the speed, `ff` at once and the loop's own once a window is full
    pub fn step(&mut self, d_ns: f64, now: u64, ff: f64) -> f64 {
        // what the walk moved the copy by since the last step, at its part of the speed
        if let Some(t0) = self.at {
            self.dt = now.saturating_sub(t0);
            let left = self.walk - self.walk_rate * self.dt as f64;
            self.walk = if left * self.walk > 0.0 { left } else { 0.0 };
            // (the clock's drift moves the copy later, the loop's own speed sooner)
            self.own += (self.drift - self.own_rate) * self.dt as f64;
        }
        self.at = Some(now);
        if let Some(c) = self.check.as_mut()
            && c.through.is_none()
            && self.walk == 0.0
        {
            c.through = Some(now);
        }
        // (the loop sees what is not the known step)
        let d_ns = d_ns - self.walk;
        if self.n == 0 {
            self.since = now;
        }
        self.sum += d_ns;
        self.sum_own += self.own;
        self.n += 1;
        if now.saturating_sub(self.since) < WINDOW_NS {
            return self.speed(ff);
        }
        let d = self.sum / self.n as f64 / 1e9;
        let own = self.sum_own / self.n as f64;
        let t = (self.since + now) / 2;
        // the first window wholly after a known step's walk: the displacement the loop sees
        // stands where the window before the step and the loop's own speed since put it, when
        // the told instant stepped by the step and the walk moved the copy by it. Off by about
        // the step: one of the two did not happen
        if let Some(c) = self.check
            && c.through.is_some_and(|e| self.since >= e)
        {
            self.walked = Some((c.size, d * 1e9 - c.before - (own - c.own_before)));
            self.check = None;
        }
        (self.sum, self.sum_own, self.n) = (0.0, 0.0, 0);
        self.last_own = own;
        if let Some((d0, t0)) = self.last {
            let dt = (t - t0) as f64 / 1e9;
            if dt > 0.0 {
                // what the copy moved by, the loop's speed over it added back: the clocks' own
                // (the feed-forward moved the copy as the instant moved, nothing of it seen here)
                let own = (d - d0) / dt + self.corr;
                self.drift += (own - self.drift) * (dt / TAU_DRIFT_S).min(1.0);
            }
        }
        // (held to the nearest whole frame: past half a frame, a whole frame asked of the
        // reader, the loop's line and a walk's check carried with it)
        let mut d = d;
        if !self.engaged && self.frame > 0.0 && d.abs() > self.frame / 2.0 {
            let k = self.frame * d.signum();
            self.hold += d.signum();
            self.held += k;
            d -= k;
            if let Some(c) = self.check.as_mut() {
                c.before -= k * 1e9;
            }
        }
        self.last = Some((d, t));
        self.engaged |= (d + self.held).abs() > crate::trim::DEADBAND_S;
        self.corr = if self.engaged { (self.drift + d / TAU_S).clamp(-MOST, MOST) } else { 0.0 };
        self.speed(ff)
    }

    /// the speed: fed forward, the loop's own, and the known step's walk with what the limit
    /// leaves of it, no further than is left of it over a step's interval
    fn speed(&mut self, ff: f64) -> f64 {
        let base = (ff + self.corr).clamp(-MOST, MOST);
        let room = if self.walk > 0.0 { MOST - base } else { -MOST - base };
        let want = if self.dt > 0 { self.walk / self.dt as f64 } else { room };
        self.walk_rate = if self.walk > 0.0 { want.min(room) } else if self.walk < 0.0 { want.max(room) } else { 0.0 };
        self.own_rate = base - ff;
        self.rate = base + self.walk_rate;
        self.rate
    }

    /// a placement (a seek, a resume): the displacement counts from here, the drift is the clock's
    pub fn reanchor(&mut self) {
        (self.sum, self.sum_own, self.n, self.last) = (0.0, 0.0, 0, None);
        // (nothing before it to check a walk against)
        self.check = None;
    }

    /// a placement: on the instant as it is now, nothing known left to walk; the displacement
    /// counts from here
    pub fn placed(&mut self) {
        self.reanchor();
        (self.walk, self.walk_rate, self.hold, self.held) = (0.0, 0.0, 0.0, 0.0);
    }

    /// The instant stepped by `d_ns` (as `step`'s displacement) by a move the caller knows of:
    /// walked out at the speed's limit from the next step on, kept out of the loop meanwhile
    pub fn known_step(&mut self, d_ns: f64) {
        self.walk += d_ns;
        // (checked once through against the window before it, or what there is of the one
        // filling where none was full since a placement: nothing yet, nothing to check by)
        let before = match self.last {
            Some((d, _)) => Some((d * 1e9, self.last_own)),
            None if self.n > 0 => Some((self.sum / self.n as f64, self.sum_own / self.n as f64)),
            None => None,
        };
        match (self.check.as_mut(), before) {
            (Some(c), _) => (c.size, c.through) = (c.size + d_ns, None),
            (None, Some((before, own_before))) => self.check = Some(WalkCheck { size: d_ns, before, own_before, through: None }),
            (None, None) => {}
        }
    }

    /// A known step's walk checked once it is through (`known_step`): its size (ns) and how far
    /// the displacement after it stands from where the displacement before it and the loop's
    /// own speed put it. About nothing when the told instant stepped by the step and the walk
    /// moved the copy by it; about the step's size when either did not (the instant told
    /// without the step, the walk walking the copy off it; the walk not played)
    pub fn walk_check(&mut self) -> Option<(f64, f64)> {
        self.walked.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// On a whole frame the stream itself, bit for bit
    #[test]
    fn a_whole_frame_is_the_frame() {
        let t = table();
        let x = |k: i64| ((k * 7919) % 1000) as f64 / 1000.0 - 0.5;
        for at in 0..100 {
            assert_eq!(t.read(at, 0.0, x), x(at));
        }
        let mut b = [0u8; 4];
        for v in [i32::MIN, -1, 0, 1, 123_456_789, i32::MAX] {
            put(&mut b, crate::shm::fmt::S32_LE, v as f64 / 2147483648.0);
            assert_eq!(i32::from_le_bytes(b), v);
        }
    }

    /// A 10 kHz tone at 48 kHz read between its frames: the error under -90 dB of full scale
    /// (the table read linearly between points)
    #[test]
    fn between_frames_a_tone_stays_clean() {
        let t = table();
        let w = 2.0 * std::f64::consts::PI * 10_000.0 / 48_000.0;
        let x = |k: i64| 0.5 * (w * k as f64).sin();
        let mut worst = 0.0f64;
        for i in 0..1000 {
            let f = (i as f64 * 0.618_033_988_7) % 1.0;
            let at = 1000 + i;
            let v = t.read(at, f, x);
            worst = worst.max((v - 0.5 * (w * (at as f64 + f)).sin()).abs());
        }
        let db = 20.0 * worst.log10();
        assert!(db < -90.0, "{db:.1} dB");
    }

    /// 200 ppm of drift: the loop's speed reaches it, the displacement walked to zero; the
    /// speed never past MOST
    /// Two clocks that do not drift apart: read frame for frame (speed exactly 0), however the
    /// displacement's reads jitter inside the deadband
    #[test]
    fn clocks_that_keep_together_are_never_resampled() {
        let mut f = Follow::default();
        for k in 0..20_000u64 {
            let jitter = ((k * 7919) % 41) as f64 - 20.0; // +-20 us of read noise
            assert_eq!(f.step(jitter * 1e3, k * 1_000_000, 0.0), 0.0);
        }
        assert!(!f.engaged);
    }

    /// The instant moving as the renderer route's told timeline does with the renderer's card
    /// and the HDMI's on one clock: the renderer asked -30 ppm (the law's slew to it over 5 s)
    /// and, at 8 s, a 6 ms late release owed back at 500 ppm, all of it fed forward as the
    /// renderer says it applies it. The copy stays on its instant to a tenth of a frame, never
    /// engaging the loop; without the feed-forward it walked off to the deadband (24 frames)
    #[test]
    fn an_instant_moving_at_a_known_rate_is_followed_at_once() {
        let npf = 1e9 / 48000.0;
        for fed in [true, false] {
            let mut f = Follow::default();
            let (mut d, dt) = (0.0f64, 1_000_000u64);
            let mut worst = 0.0f64;
            let mut owed = 6e-3;
            for k in 0..30_000u64 {
                let now = k * dt;
                let s = now as f64 / 1e9;
                let law = -30e-6 * (s / 5.0).min(1.0);
                let repay = if s >= 8.0 && owed > 0.0 { crate::render::OWED } else { 0.0 };
                owed -= repay * dt as f64 / 1e9;
                let applied = law + repay;
                let r = f.step(d * 1e9, now, if fed { applied } else { 0.0 });
                // the instant moves at what the renderer applies; the copy at its speed
                d += (applied - r) * dt as f64 / 1e9;
                worst = worst.max(d.abs());
            }
            let frames = worst * 1e9 / npf;
            eprintln!("fed forward {fed}: the copy at most {frames:.3} frames off its instant, engaged {}", f.engaged);
            if fed {
                assert!(frames < 0.1 && !f.engaged, "{frames}");
            } else {
                assert!(frames > 2.0, "{frames}");
            }
        }
    }

    /// A step of the instant the caller knows, under the deadband (a renderer going on 0.29 ms
    /// early: 14 frames) and over it (6 ms), the copy reading on the same clock: walked out at
    /// the speed's limit, the copy on its instant within a hundredth of a frame once the step's
    /// size over MOST has passed (0.146 s and 3.0 s), the loop never engaged and its drift
    /// never told it. Left to the loop, the step under the deadband stayed whole (read as a
    /// drift for a while, never engaging)
    #[test]
    fn a_known_step_is_walked_out_at_the_speeds_limit() {
        let npf = 1e9 / 48000.0;
        for (frames, known) in [(14.0, true), (288.0, true), (14.0, false)] {
            let mut f = Follow::default();
            let (mut d, dt) = (0.0f64, 1_000_000u64);
            let step = frames * npf / 1e9;
            let at = 1_000u64;
            let took = step / MOST;
            let mut after = 0.0f64;
            for k in 0..(at + 10_000) {
                let now = k * dt;
                if k == at {
                    d += step;
                    if known {
                        f.known_step(step * 1e9);
                    }
                }
                let r = f.step(d * 1e9, now, 0.0);
                assert!(r.abs() <= MOST + 1e-12, "{r}");
                d -= r * dt as f64 / 1e9;
                if k > at && (k - at) as f64 * dt as f64 / 1e9 > took + 2.0 * dt as f64 / 1e9 {
                    after = after.max(d.abs() * 1e9 / npf);
                }
            }
            eprintln!("{frames} frames, known {known}: walked out in {took:.3} s, at most {after:.4} frames off after, drift {:.2e}, engaged {}", f.drift, f.engaged);
            assert!(!f.engaged, "engaged");
            if known {
                assert!(after < 0.01 && f.drift.abs() < 1e-9, "{after} {}", f.drift);
            } else {
                assert!((after - frames).abs() < 1e-6, "{after}");
            }
        }
    }

    /// A known step's walk checked once through: the told instant stepping by it and the copy
    /// walked out (the copy's clock 30 ppm off, the loop engaged on it) leaves the displacement
    /// where it was, within a hundredth of the step; the instant told without the step (the walk
    /// walks the copy off it) or the walk not played (the speed not applied) leaves it off by
    /// more than half the step, a missed walk, each under the deadband (14 frames) and over it
    /// (288); and each with the step 5 ms after a placement (a resume's renderer going on early),
    /// checked against what the loop had seen since
    #[test]
    fn a_known_steps_walk_is_checked_against_the_told_instant() {
        let npf = 1e9 / 48000.0;
        for (frames, placed) in [(14.0, false), (288.0, false), (14.0, true), (288.0, true)] {
            for (told, played) in [(true, true), (false, true), (true, false)] {
                let mut f = Follow::default();
                let (mut d, dt) = (0.0f64, 1_000_000u64);
                let step = frames * npf / 1e9;
                let at = 20_000u64;
                let mut got = None;
                for k in 0..(at + 10_000) {
                    let now = k * dt;
                    if placed && k == at - 5 {
                        f.placed();
                    }
                    if k == at {
                        if told {
                            d += step;
                        }
                        f.known_step(step * 1e9);
                    }
                    let r = f.step(d * 1e9, now, 0.0);
                    // (the copy's clock 30 ppm slow; the speed moves it as played: the walk's part
                    // not, when the walk is not played)
                    let moved = if played { r } else { r - f.walk_rate };
                    d += (30e-6 - moved) * dt as f64 / 1e9;
                    if let Some(w) = f.walk_check() {
                        got = Some(w);
                    }
                }
                let (size, off) = got.unwrap_or_else(|| panic!("{frames} {told} {played}: never checked"));
                eprintln!("{frames} frames, placed just before {placed}, told {told}, played {played}: the walk of {:.1} frames left the copy {:+.4} frames off", size / npf, off / npf);
                assert!(f.engaged && (size - step * 1e9).abs() < 1e-6, "{size}");
                // (told and played, off by what the drift's estimate is still off over the walk,
                // which lasts the step over MOST: the loop engaged 3 s before the step, its drift
                // filtered over TAU_DRIFT_S, a few ppm off, a few thousandths of the step)
                assert_eq!(walk_missed(size, off, npf), !(told && played), "{}", off / npf);
                if told && played {
                    assert!(off.abs() < 0.01 * size, "{}", off / npf);
                } else {
                    // (off the way the step was missed: the copy later for a walk not played,
                    // sooner for an instant told without it; less than the whole step where the
                    // loop read some of it over a long walk as the clock's drift)
                    assert!(off * if told { 1.0 } else { -1.0 } > 0.0, "{}", off / npf);
                }
            }
        }
    }

    /// Held to the nearest whole frame of its instant (`Follow::new`): placed 0.4 frames off,
    /// its reads jittering a quarter of a frame around it, the copy is read frame for frame;
    /// placed 0.7 frames late or 0.9 early, or its instant settling 0.6 frames on after the
    /// placement, one whole frame is asked (`take_hold`), the reader walks it at the speed's
    /// limit, and the copy stands within half a frame on the far side, read frame for frame
    /// again, the loop never engaged. Not held (the trim's deadband alone), the copy stayed
    /// where it was
    #[test]
    fn the_copy_is_held_to_the_nearest_whole_frame() {
        let npf = 1e9 / 48000.0;
        // (placed off by, the instant moving on by at 0.5 s, held, whole frames walked)
        for (off, settle, held, walks) in [(0.4, 0.0, true, 0.0), (0.7, 0.0, true, -1.0), (-0.9, 0.0, true, 1.0), (0.3, 0.6, true, -1.0), (0.7, 0.0, false, 0.0)] {
            let mut f = if held { Follow::new(npf / 1e9) } else { Follow::default() };
            let (mut d, dt) = (off * npf, 1_000_000u64);
            let (mut left, mut walked, mut last) = (0.0f64, 0.0f64, 0.0f64);
            for k in 0..5_000u64 {
                let now = k * dt;
                if k == 500 {
                    d += settle * npf;
                }
                let jitter = (((k * 7919) % 41) as f64 - 20.0) / 80.0 * npf; // +-a quarter frame
                let r = f.step(d + jitter - left * npf, now, 0.0);
                assert_eq!(r, 0.0, "{off} {settle}: resampled at {now}");
                left += f.take_hold();
                // (the reader: the frames asked walked at the speed's limit, a tick's frames a
                // tick, landing on the whole frame)
                let w = left.signum() * left.abs().min(MOST * dt as f64 / npf);
                (left, walked) = (left - w, walked + w);
                d -= w * npf;
                if now >= 2_000_000_000 {
                    assert_eq!(left, 0.0, "{off} {settle}: still walking at {now}");
                    last = d / npf;
                }
            }
            eprintln!("placed {off:+} frames off, settling {settle:+}, held {held}: walked {walked:+.4} frames, left {last:+.4} frames off, engaged {}", f.engaged);
            // (the jitter's window means read as a tenth of a ppm of drift at most, and a settling
            // read once as the clock's: its size over TAU_DRIFT_S at most, filtered on from there;
            // neither moves anything while the loop is not engaged)
            assert!(!f.engaged && f.drift.abs() <= 1e-7 + settle * npf / 1e9 / TAU_DRIFT_S, "{off} {settle}: {}", f.drift);
            assert!((walked + walks).abs() < 1e-9, "{off} {settle}: walked {walked}");
            if held {
                assert!(last.abs() <= 0.5, "{off} {settle}: {last}");
            } else {
                assert!((last - off - settle).abs() < 1e-9, "{off} {settle}: {last}");
            }
        }
    }

    #[test]
    fn the_loop_follows_a_drifting_clock() {
        let mut f = Follow::default();
        let (mut d, dt) = (0.0f64, 1_000_000u64);
        let mut worst_late = 0.0f64;
        let mut worst = 0.0f64;
        for k in 0..120_000u64 {
            let now = k * dt;
            let r = f.step(d * 1e9, now, 0.0);
            assert!(r.abs() <= MOST);
            d += (200e-6 - r) * dt as f64 / 1e9;
            worst = worst.max(d.abs());
            if now > 60_000_000_000 {
                worst_late = worst_late.max(d.abs());
            }
        }
        assert!(f.engaged);
        assert!((f.drift - 200e-6).abs() < 1e-6, "{}", f.drift);
        // (the drift learned over TAU_DRIFT_S from the deadband's edge: the copy never further off
        // than the deadband and the drift's first seconds, under a microsecond once learned)
        assert!(worst < 1.5e-3, "{worst}");
        assert!(worst_late < 1e-6, "{worst_late}");
    }
}
