// SPDX-License-Identifier: GPL-2.0-or-later
//! The clock trim: after a generation has
//! settled, the residual between the driver points (δ − δ_used) goes here, and
//! only here; it moves the audio clock, never inserts or drops a frame.
//!
//! The actuator is the kernel's existing knob, the one Kodi's CAMLAudioTrim
//! drives today: the module parameter `audio_sdm_trim` (whole sigma-delta
//! steps, positive is faster, at most forty either way) of the SoC's clock
//! driver. About 15 ppm a step on both families it exists for (g12a: 15.05
//! measured, 11 common_drivers 01; S6: HIFI_TRIM_PPM 15, 10 common_drivers 61).
//! Steps go in pairs, as Kodi writes them: g12a's mpll0 ignores the low bit.
//! What it reaches is Kodi's rule too: g12a/g12b/sm1 trim mpll0, which clocks
//! spdif_b (the hdmi route) only; S6 trims the HIFI PLLs, which clock every
//! route.
//!
//! The law is the one the coupled model checked against the genlock
//! (tests/o17_genlock_trim.rs): a proportional loop on the residual less the
//! trim's own displacement D, time constant TAU, a deadband of the genlock's
//! phase noise, the rate slewed at most SLEW per second within BUDGET on
//! average. D is integrated from what the kernel says it holds (read back after
//! each write), not from what was asked. A rate between two levels is dithered
//! across them every DITHER_NS with the error carried, as Kodi does.
//!
//! The write sleeps (a mutex, clk_set_rate on S6): it runs on a worker thread,
//! never on the core's tick. -EBUSY is the kernel saying its record was lost
//! (the clock framework reprogrammed the PLL: a re-base): written once more;
//! a second -EBUSY, or MAX_REFUSED writes that did not hold, stand the trim
//! down until the next reset (Kodi's own rule).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::mpsc;

use crate::landing::Trim;
use crate::route::{Family, Role};

pub const TAU_S: f64 = 10.0;
pub const DEADBAND_S: f64 = 0.5e-3;
pub const SLEW_PER_S: f64 = 15e-6;
pub const BUDGET: f64 = 50e-6;
pub const DITHER_NS: u64 = 250_000_000;
/// sdm steps per level: two (g12a's mpll0 ignores the low bit; Kodi's STEP)
pub const STEP: i32 = 2;
/// the kernel's limit
pub const MAX_SDM: i32 = 40;
pub const MAX_REFUSED: u32 = 5;
/// The trim's law, the rate it asks of an audio clock (a fraction, positive:
/// the audio faster) from the error left after its displacement D.
///
/// On a backend D is the trim's own integration of what the kernel holds
/// (no drift of the clock itself in it): the proportional loop the coupled
/// model checked.
///
/// On the renderer route D is measured from the renderer's mapping, its
/// output clock's own drift in it, and that drift is a standing disturbance:
/// a proportional loop would leave drift × TAU outside the deadband (30 ppm:
/// 0.3 ms), and an integral of the error frozen inside it creeps to its edge
/// over minutes. The drift is measured instead: what D moved by, less what
/// the rate applied moved it by (read back), is the clock's own rate,
/// filtered over TAU; the law cancels it and the proportional term walks
/// the error out of the deadband as before. The picture's residual is not
/// in that measure, so a genlock step moves no learned rate.
#[derive(Clone, Copy, Debug)]
pub struct Law {
    pub rate: f64,
    /// the clock's own drift, measured: positive, the audio later and later
    pub drift: f64,
    last_d: Option<f64>,
    budget: f64,
}

impl Law {
    pub fn new(budget: f64) -> Law {
        Law { rate: 0.0, drift: 0.0, last_d: None, budget }
    }

    /// the deadband's, then TAU's: how much later the audio is wanted per second
    fn later(e_s: f64) -> f64 {
        if e_s.abs() <= DEADBAND_S { 0.0 } else { (e_s - DEADBAND_S * e_s.signum()) / TAU_S }
    }

    fn slew(&mut self, want_later: f64, dt: f64) -> f64 {
        let want = (-want_later).clamp(-self.budget, self.budget);
        self.rate += (want - self.rate).clamp(-SLEW_PER_S * dt, SLEW_PER_S * dt);
        self.rate
    }

    /// one step of `dt` s on the error `e_s` (positive: the picture later than
    /// the audio, which must come later): the rate, slewed
    pub fn step(&mut self, e_s: f64, dt: f64) -> f64 {
        self.slew(Self::later(e_s), dt)
    }

    /// The renderer route's step: the error, the displacement `d_s` measured
    /// (positive: later) and the rate `applied` over the `dt` before (read back)
    pub fn step_measured(&mut self, e_s: f64, d_s: f64, applied: f64, dt: f64) -> f64 {
        if let Some(d0) = self.last_d {
            // the audio moved by the clock's drift less the rate applied (faster: earlier)
            let n = (d_s - d0) / dt + applied;
            self.drift += (n - self.drift) * (dt / TAU_S).min(1.0);
        }
        self.last_d = Some(d_s);
        self.slew(Self::later(e_s) - self.drift, dt)
    }

    /// D measured anew from here (a new landing): the drift learned is the clock's, kept
    pub fn reanchor(&mut self) {
        self.last_d = None;
    }

    pub fn reset(&mut self) {
        *self = Law::new(self.budget);
    }
}

/// the kernel knob: write a value, read back what it holds
pub trait Knob: Send {
    fn write(&mut self, sdm: i32) -> Result<(), i32>;
    fn read(&mut self) -> Result<i32, i32>;
}

pub struct SysfsKnob {
    path: String,
}

impl Knob for SysfsKnob {
    fn write(&mut self, sdm: i32) -> Result<(), i32> {
        std::fs::write(&self.path, format!("{sdm}\n")).map_err(|e| -e.raw_os_error().unwrap_or(libc::EIO))
    }
    fn read(&mut self) -> Result<i32, i32> {
        let s = std::fs::read_to_string(&self.path).map_err(|e| -e.raw_os_error().unwrap_or(libc::EIO))?;
        s.trim().parse().map_err(|_| -libc::EINVAL)
    }
}

/// the node for a family (Kodi's TrimPath), and the ppm one sdm step is
pub fn node_of(f: Family) -> Option<(&'static str, f64)> {
    match f {
        Family::S6 => Some(("/sys/module/amlogic_clk_soc_s6/parameters/audio_sdm_trim", 15.0)),
        Family::G12A | Family::G12B | Family::SM1 => Some(("/sys/module/amlogic_clk_soc_g12a/parameters/audio_sdm_trim", 15.05)),
        _ => None,
    }
}

/// whether the trim reaches a route on this family (Kodi's reachesPcm rule)
pub fn reaches(f: Family, role: Role) -> bool {
    match f {
        Family::S6 => true,
        _ => role == Role::Hdmi,
    }
}

/// the worker's shared state
struct Shared {
    /// sdm the kernel holds (read back)
    applied: AtomicI32,
    /// stood down: no more writes until a reset
    down: AtomicBool,
    /// jobs the worker finished
    done: std::sync::atomic::AtomicU64,
}

enum Job {
    Set(i32),
    /// a new session or route: the record goes, 0 is written
    Reset,
    Quit,
}

pub struct SdmTrim {
    tx: mpsc::Sender<Job>,
    shared: Arc<Shared>,
    worker: Option<std::thread::JoinHandle<()>>,
    ppm_per_sdm: f64,
    reach: bool,
    /// the trim's displacement of the audio, seconds (positive: later)
    d_s: f64,
    /// the loop's law and rate (positive: audio faster); its measured form on the renderer route
    law: Law,
    last_ns: u64,
    dither_ns: u64,
    carry: f64,
    asked: i32,
    sent: u64,
}

impl SdmTrim {
    pub fn new(knob: Box<dyn Knob>, ppm_per_sdm: f64) -> SdmTrim {
        let shared = Arc::new(Shared { applied: AtomicI32::new(0), down: AtomicBool::new(false), done: std::sync::atomic::AtomicU64::new(0) });
        let (tx, rx) = mpsc::channel::<Job>();
        let sh = shared.clone();
        let worker = std::thread::Builder::new()
            .name("yse-trim".into())
            .spawn(move || worker(knob, rx, sh))
            .expect("trim worker");
        let t = SdmTrim {
            tx,
            shared,
            worker: Some(worker),
            ppm_per_sdm,
            reach: false,
            d_s: 0.0,
            law: Law::new(BUDGET),
            last_ns: 0,
            dither_ns: 0,
            carry: 0.0,
            asked: 0,
            sent: 0,
        };
        let mut t = t;
        t.send(Job::Reset);
        t
    }

    /// the kernel's node for this family, if it has one
    pub fn for_family(f: Family) -> Option<SdmTrim> {
        let (path, ppm) = node_of(f)?;
        if !std::path::Path::new(path).exists() {
            return None;
        }
        Some(SdmTrim::new(Box::new(SysfsKnob { path: path.into() }), ppm))
    }

    pub fn applied_sdm(&self) -> i32 {
        self.shared.applied.load(Ordering::Acquire)
    }

    pub fn rate(&self) -> f64 {
        self.law.rate
    }

    pub fn displacement_s(&self) -> f64 {
        self.d_s
    }

    /// the clock's own drift the measured law found (positive: the audio later and later)
    pub fn drift(&self) -> f64 {
        self.law.drift
    }

    fn send(&mut self, j: Job) {
        if self.tx.send(j).is_ok() {
            self.sent += 1;
        }
    }

    fn ask(&mut self, sdm: i32) {
        if sdm != self.asked && !self.shared.down.load(Ordering::Acquire) {
            self.asked = sdm;
            self.send(Job::Set(sdm));
        }
    }

    /// until the worker has done everything sent (tests: a simulated clock
    /// runs ahead of the worker)
    pub fn wait_idle(&self) {
        while self.shared.done.load(Ordering::Acquire) < self.sent {
            std::thread::yield_now();
        }
    }
}

impl Drop for SdmTrim {
    fn drop(&mut self) {
        let _ = self.tx.send(Job::Reset);
        let _ = self.tx.send(Job::Quit);
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

impl SdmTrim {
    /// one step: what the kernel held since the last integrated into D, and
    /// the loop run on the residual less D (`measured`: the displacement
    /// measured, not D)
    fn step(&mut self, now_ns: u64, residual_ns: f64, measured: Option<f64>) {
        if self.last_ns == 0 || now_ns <= self.last_ns {
            self.last_ns = now_ns;
            self.dither_ns = now_ns;
            return;
        }
        let dt = (now_ns - self.last_ns) as f64 / 1e9;
        self.last_ns = now_ns;
        // what the clock did since: the level the kernel holds (positive is
        // faster, so the audio comes earlier: D falls)
        let held = self.rate_now();
        self.d_s -= held * dt;
        if !self.reach {
            return;
        }
        // the loop on what is left after the displacement (that model's law): a
        // picture later than at the landing wants the audio later, so slower
        let rate = match measured {
            Some(m) => self.law.step_measured((residual_ns - m) / 1e9, m / 1e9, held, dt),
            None => self.law.step(residual_ns / 1e9 - self.d_s, dt),
        };
        // the rate as levels, dithered between the two nearest with the error carried
        if now_ns - self.dither_ns >= DITHER_NS {
            self.dither_ns = now_ns;
            let per_level = STEP as f64 * self.ppm_per_sdm * 1e-6;
            let q = rate / per_level + self.carry;
            let level = q.round();
            self.carry = q - level;
            let sdm = (level as i32 * STEP).clamp(-MAX_SDM, MAX_SDM);
            self.ask(sdm);
        }
    }

    /// the rate the kernel holds now
    fn rate_now(&self) -> f64 {
        self.shared.applied.load(Ordering::Acquire) as f64 * self.ppm_per_sdm * 1e-6
    }
}

impl Trim for SdmTrim {
    fn residual(&mut self, residual_ns: f64, now_ns: u64) {
        self.step(now_ns, residual_ns, None);
    }

    /// The renderer route: the audio's displacement measured from the
    /// renderer's output (the trimmed clock's own drift in it), not the
    /// levels integrated (which know nothing of a drift of the PLL itself)
    fn residual_measured(&mut self, residual_ns: f64, measured_ns: f64, now_ns: u64) {
        self.step(now_ns, residual_ns, Some(measured_ns));
    }

    fn reanchor(&mut self) {
        self.law.reanchor();
    }

    fn kernel(&self) -> bool {
        true
    }

    fn state(&self) -> (f64, f64) {
        (self.rate_now(), self.law.drift)
    }

    fn active(&self) -> bool {
        self.reach && !self.shared.down.load(Ordering::Acquire)
    }

    fn reset(&mut self) {
        self.d_s = 0.0;
        self.law.reset();
        self.carry = 0.0;
        self.last_ns = 0;
        self.asked = 0;
        self.shared.down.store(false, Ordering::Release);
        self.send(Job::Reset);
    }

    fn route(&mut self, reaches: bool) {
        // the backend was opened or prepared again: the kernel reset the PLL
        // to nominal and forgot its trim; the loop starts over on it
        self.reset();
        self.reach = reaches;
    }
}

/// The most the renderer's rate is asked to move: the drift two crystals
/// can have, what a USB DAC's is against the
/// picture's. Its pitch moves, not a clock the receiver locks to: the
/// trim's HDMI ceiling (BUDGET) is not its limit
pub const RENDER_BUDGET: f64 = 100e-6;

/// The renderer route's trim where the clock trim does not reach the
/// renderer's output (a USB DAC, an AML route of g12a/g12b/sm1 other than
/// HDMI): the same law, its rate handed to the renderer (the render ring's
/// `rate_ask_ppb`), which resamples what it renders by 1 + rate. D is the
/// displacement measured from the renderer's mapping when there is one,
/// else integrated from the rate the renderer says it applies (read back,
/// as `SdmTrim` integrates what the kernel holds).
pub struct RenderRate {
    law: Law,
    last_ns: u64,
    d_s: f64,
    /// what the renderer says it applies (a fraction)
    applied: f64,
    /// the rate asked
    pub ask: f64,
}

impl Default for RenderRate {
    fn default() -> Self {
        RenderRate { law: Law::new(RENDER_BUDGET), last_ns: 0, d_s: 0.0, applied: 0.0, ask: 0.0 }
    }
}

impl RenderRate {
    /// what the renderer says it applies now
    pub fn set_applied(&mut self, a: f64) {
        self.applied = a;
    }

    pub fn applied(&self) -> f64 {
        self.applied
    }

    fn step(&mut self, now_ns: u64, residual_ns: f64, measured: Option<f64>) {
        if self.last_ns == 0 || now_ns <= self.last_ns {
            self.last_ns = now_ns;
            return;
        }
        let dt = (now_ns - self.last_ns) as f64 / 1e9;
        self.last_ns = now_ns;
        self.d_s -= self.applied * dt;
        self.ask = match measured {
            Some(m) => self.law.step_measured((residual_ns - m) / 1e9, m / 1e9, self.applied, dt),
            None => self.law.step(residual_ns / 1e9 - self.d_s, dt),
        };
    }

    /// The audio's displacement since the landing is measured anew from
    /// here (a new landing): the drift it learned is the clock's, and stays
    pub fn reanchor(&mut self) {
        self.d_s = 0.0;
        self.law.reanchor();
    }

    /// the drift's next derivative taken from here (a live re-land), the displacement kept
    pub fn reanchor_drift(&mut self) {
        self.law.reanchor();
    }

    /// the output clock's drift it measured (positive: the audio later and later)
    pub fn drift(&self) -> f64 {
        self.law.drift
    }
}

impl Trim for RenderRate {
    fn residual(&mut self, residual_ns: f64, now_ns: u64) {
        self.step(now_ns, residual_ns, None);
    }

    fn residual_measured(&mut self, residual_ns: f64, measured_ns: f64, now_ns: u64) {
        self.step(now_ns, residual_ns, Some(measured_ns));
    }

    fn reanchor(&mut self) {
        RenderRate::reanchor(self);
    }

    fn state(&self) -> (f64, f64) {
        (self.applied, self.law.drift)
    }

    fn active(&self) -> bool {
        true
    }

    fn reset(&mut self) {
        self.law.reset();
        self.d_s = 0.0;
        self.last_ns = 0;
        self.ask = 0.0;
    }
}

fn worker(mut knob: Box<dyn Knob>, rx: mpsc::Receiver<Job>, sh: Arc<Shared>) {
    // its kernel writes never on the core's CPU at the core's priority (spawned from it)
    crate::log::off_the_tick();
    let mut refused = 0u32;
    while let Ok(mut job) = rx.recv() {
        let mut taken = 1u64;
        // only the newest wish counts
        while let Ok(j) = rx.try_recv() {
            taken += 1;
            match (&job, &j) {
                (_, Job::Quit) => {
                    // a session's end: 0 before the worker goes
                    if matches!(job, Job::Reset) {
                        write(&mut *knob, 0, &sh, &mut refused);
                    }
                    job = j;
                    break;
                }
                (Job::Reset, Job::Set(_)) => {
                    // the reset is written first, the newest Set after it
                    write(&mut *knob, 0, &sh, &mut refused);
                    refused = 0;
                    job = j;
                }
                _ => job = j,
            }
        }
        let quit = matches!(job, Job::Quit);
        match job {
            Job::Quit => {}
            Job::Reset => {
                refused = 0;
                sh.down.store(false, Ordering::Release);
                write(&mut *knob, 0, &sh, &mut refused);
            }
            Job::Set(v) => {
                if !sh.down.load(Ordering::Acquire) {
                    write(&mut *knob, v, &sh, &mut refused);
                }
            }
        }
        sh.done.fetch_add(taken, Ordering::Release);
        if quit {
            break;
        }
    }
}

/// a write, its read-back, and Kodi's rules for what the kernel answers
fn write(knob: &mut dyn Knob, v: i32, sh: &Shared, refused: &mut u32) {
    let mut r = knob.write(v);
    if r == Err(-libc::EBUSY) {
        // the record was lost (re-base): once more from the new nominal
        r = knob.write(v);
        if r == Err(-libc::EBUSY) && v != 0 {
            crate::yse_log!("core: trim: {v} refused twice (busy): standing down until the next session");
            sh.down.store(true, Ordering::Release);
        }
    }
    let got = knob.read().unwrap_or(0);
    sh.applied.store(got, Ordering::Release);
    if got != v {
        *refused += 1;
        if v != 0 && *refused >= MAX_REFUSED {
            crate::yse_log!("core: trim: asked {v}, the kernel holds {got}, {refused} times: standing down until the next session");
            sh.down.store(true, Ordering::Release);
        }
    } else {
        *refused = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// a kernel knob: holds what is written within the limit; can be made busy
    #[derive(Clone, Default)]
    struct Fake(Arc<Mutex<(i32, u32, Vec<i32>)>>); // (held, busy writes left, written)

    impl Knob for Fake {
        fn write(&mut self, sdm: i32) -> Result<(), i32> {
            let mut g = self.0.lock().unwrap();
            g.2.push(sdm);
            if g.1 > 0 && sdm != 0 {
                g.1 -= 1;
                g.0 = 0;
                return Err(-libc::EBUSY);
            }
            if sdm.abs() > MAX_SDM {
                return Err(-libc::ERANGE);
            }
            g.0 = sdm;
            Ok(())
        }
        fn read(&mut self) -> Result<i32, i32> {
            Ok(self.0.lock().unwrap().0)
        }
    }

    fn settle(t: &SdmTrim) {
        t.wait_idle();
    }

    /// a picture drifting later at a fixed rate against the clock: the trim
    /// slows the audio to follow it, within the budget, and the lead it leaves
    /// stays inside the deadband plus a dither step
    #[test]
    fn the_trim_follows_a_drifting_picture_by_slowing_the_audio() {
        let k = Fake::default();
        let mut t = SdmTrim::new(Box::new(k.clone()), 15.05);
        t.route(true);
        let drift = 20e-6; // the picture 20 ppm later
        let mut now = 1_000_000_000u64;
        let frame = 41_708_333u64; // 23.976 Hz
        let mut worst_late = 0.0f64;
        let (mut held_sum, mut held_n) = (0.0f64, 0u64);
        for i in 0..(1800.0 * 23.976) as u64 {
            now += frame;
            let delta = drift * (i as f64 * frame as f64 / 1e9);
            t.residual(delta * 1e9, now);
            settle(&t);
            if i as f64 * frame as f64 / 1e9 > 600.0 {
                worst_late = worst_late.max((t.displacement_s() - delta).abs());
                held_sum += t.applied_sdm() as f64;
                held_n += 1;
            }
        }
        // 20 ppm lies between two levels (0 and -30 ppm): the kernel holds
        // each in turn, and the time average is the rate
        let held_ppm = held_sum / held_n as f64 * 15.05;
        eprintln!("20 ppm drift: rate {:.1} ppm, the kernel held {held_ppm:.1} ppm on average, worst lead after 10 min {:.3} ms", t.rate() * 1e6, worst_late * 1e3);
        assert!(t.rate() < 0.0, "slower audio");
        assert!((t.rate() * 1e6 + 20.0).abs() < 2.0, "{}", t.rate() * 1e6);
        assert!((held_ppm + 20.0).abs() < 2.0, "{held_ppm}");
        assert!(worst_late < DEADBAND_S + 0.25e-3, "{worst_late}");
        assert!(k.0.lock().unwrap().2.iter().all(|v| v.abs() <= MAX_SDM && v % STEP == 0));
    }

    #[test]
    fn inside_the_deadband_nothing_moves() {
        let k = Fake::default();
        let mut t = SdmTrim::new(Box::new(k.clone()), 15.0);
        t.route(true);
        let mut now = 1u64;
        for _ in 0..10_000 {
            now += 16_666_667;
            t.residual(0.4e6, now);
        }
        settle(&t);
        assert_eq!(t.rate(), 0.0);
        assert!(k.0.lock().unwrap().2.iter().all(|&v| v == 0));
    }

    #[test]
    fn the_rate_never_passes_the_budget_and_moves_at_most_the_slew() {
        let k = Fake::default();
        let mut t = SdmTrim::new(Box::new(k), 15.0);
        t.route(true);
        let mut now = 1u64;
        let mut last = 0.0f64;
        for _ in 0..20_000 {
            now += 10_000_000;
            t.residual(50e6, now); // 50 ms off: far outside
            assert!(t.rate().abs() <= BUDGET + 1e-12);
            assert!((t.rate() - last).abs() <= SLEW_PER_S * 0.01 + 1e-12);
            last = t.rate();
        }
    }

    #[test]
    fn a_route_it_does_not_reach_is_left_alone() {
        let k = Fake::default();
        let mut t = SdmTrim::new(Box::new(k.clone()), 15.05);
        t.route(false);
        let mut now = 1u64;
        for _ in 0..20_000 {
            now += 10_000_000;
            t.residual(50e6, now);
        }
        settle(&t);
        assert_eq!(t.rate(), 0.0);
        assert!(k.0.lock().unwrap().2.iter().all(|&v| v == 0));
        assert!(reaches(Family::S6, Role::Surround71) && !reaches(Family::G12B, Role::Surround71) && reaches(Family::G12B, Role::Hdmi));
    }

    /// The renderer route's plant: its output's clock `drift` (positive: slow,
    /// the audio later and later) against a still picture, the displacement
    /// D measured as the mapping gives it (the drift less the rate applied,
    /// integrated), the picture `picture` s later than at the landing.
    /// Returns the worst |residual − D| after `settle_s`, and
    /// the mean rate applied over the last minute
    fn renderer_plant(drift: f64, picture: f64, secs: f64, settle_s: f64, mut step: impl FnMut(f64, f64, u64) -> f64) -> (f64, f64) {
        let dt = 0.02; // a page publish every 20 ms (the box: one a frame)
        let mut d = 0.0f64;
        let mut now = 1_000_000_000u64;
        let (mut worst, mut sum, mut n) = (0.0f64, 0.0f64, 0u64);
        for i in 0..(secs / dt) as u64 {
            now += (dt * 1e9) as u64;
            let applied = step(picture * 1e9, d * 1e9, now);
            d += (drift - applied) * dt;
            let t = i as f64 * dt;
            if t > settle_s {
                worst = worst.max((picture - d).abs());
            }
            if t > secs - 60.0 {
                sum += applied;
                n += 1;
            }
        }
        (worst, sum / n as f64)
    }

    /// Under Virtual Sound the renderer's output clock drifts (+30 ppm slow,
    /// −40 ppm fast): the clock trim, on the displacement measured from the
    /// renderer's mapping, learns the rate that holds the audio on the
    /// picture and the residual stays inside the deadband once settled (the
    /// proportional law alone left drift × TAU standing outside it); the
    /// levels it asks are whole pairs, dithered
    #[test]
    fn on_the_renderer_route_the_trim_holds_a_drifting_output_within_the_deadband() {
        // from the landing (the picture where it was): never out of the deadband; a
        // picture 1 ms off as well: walked to the deadband's edge in 90 s, held there
        for (drift, picture, settle) in [(30e-6, 0.0, 0.0), (-40e-6, 0.0, 0.0), (30e-6, 1e-3, 90.0), (-40e-6, 1e-3, 90.0)] {
            let k = Fake::default();
            let mut t = SdmTrim::new(Box::new(k.clone()), 15.0);
            t.route(true);
            let (worst, mean) = renderer_plant(drift, picture, 600.0, settle, |r, d, now| {
                t.residual_measured(r, d, now);
                t.wait_idle();
                t.applied_sdm() as f64 * 15.0e-6
            });
            eprintln!(
                "output {:+.0} ppm, picture {:.1} ms: worst residual after {settle} s {:.3} ms, the kernel held {:+.1} ppm on average, drift measured {:+.1} ppm",
                drift * 1e6,
                picture * 1e3,
                worst * 1e3,
                mean * 1e6,
                t.drift() * 1e6
            );
            assert!(worst <= DEADBAND_S + 10e-6, "{drift} {picture}: {worst}");
            assert!((mean - drift).abs() < 2e-6, "{drift}: {mean}");
            assert!((t.drift() - drift).abs() < 2e-6, "{drift}: {}", t.drift());
            assert!(k.0.lock().unwrap().2.iter().all(|v| v.abs() <= MAX_SDM && v % STEP == 0));
        }
    }

    /// The same on a clock the trim does not reach: the renderer's rate
    /// (continuous, applied a publish late), the residual inside the
    /// deadband; with no correction it grows by the drift
    #[test]
    fn the_renderer_rate_holds_a_drifting_output_within_the_deadband() {
        for (drift, picture, settle) in [(30e-6, 0.0, 0.0), (-40e-6, 0.0, 0.0), (30e-6, 1e-3, 90.0), (-40e-6, 1e-3, 90.0)] {
            let mut r = RenderRate::default();
            let mut applied = 0.0;
            let (worst, mean) = renderer_plant(drift, picture, 600.0, settle, |res, d, now| {
                let a = applied;
                r.set_applied(a);
                r.residual_measured(res, d, now);
                // the renderer applies the rate asked a publish later
                applied = r.ask;
                a
            });
            eprintln!("output {:+.0} ppm, picture {:.1} ms: worst residual after {settle} s {:.3} ms, rate {:+.1} ppm", drift * 1e6, picture * 1e3, worst * 1e3, mean * 1e6);
            assert!(worst <= DEADBAND_S + 10e-6, "{drift} {picture}: {worst}");
            assert!((mean - drift).abs() < 1e-6, "{drift}: {mean}");
            let (none, _) = renderer_plant(drift, picture, 600.0, settle, |_, _, _| 0.0);
            assert!(none > 10e-3, "uncorrected it drifts: {none}");
        }
    }

    /// A step of the picture's residual (a genlock correction, 0.4 ms, inside
    /// the deadband) moves no rate: the drift is learned from the audio's
    /// displacement alone
    #[test]
    fn a_picture_step_moves_no_learned_rate() {
        let mut r = RenderRate::default();
        let mut now = 1_000_000_000u64;
        for i in 0..3000u64 {
            now += 20_000_000;
            let pic = if i > 1500 { 0.4e6 } else { 0.0 };
            r.set_applied(r.ask);
            r.residual_measured(pic, 0.0, now);
            assert!(r.ask == 0.0 && r.drift() == 0.0, "{i}: {} {}", r.ask, r.drift());
        }
    }

    /// -EBUSY once is a re-base (written again); twice stands the trim down
    /// until the next reset, which writes 0 and lets it work again
    #[test]
    fn busy_is_a_rebase_then_a_stand_down() {
        let k = Fake::default();
        k.0.lock().unwrap().1 = 1;
        let mut t = SdmTrim::new(Box::new(k.clone()), 15.0);
        t.route(true);
        t.ask(-2);
        settle(&t);
        assert_eq!(t.applied_sdm(), -2, "re-based on the second write");
        k.0.lock().unwrap().1 = 2;
        t.ask(-4);
        settle(&t);
        assert_eq!(t.applied_sdm(), 0);
        t.ask(-6);
        settle(&t);
        assert!(!k.0.lock().unwrap().2.contains(&-6), "stood down");
        t.reset();
        t.ask(-2);
        settle(&t);
        assert_eq!(t.applied_sdm(), -2);
    }
}
