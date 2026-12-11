// SPDX-License-Identifier: GPL-2.0-or-later
//! The pause holds' measures, shared by the direct route's soft hold
//! (soft_hold.rs) and the renderer route's (vs_pause.rs): the player's clock
//! from the client's log, what was heard against it, the told delay while
//! stopped.
#![allow(dead_code)]

use super::*;

/// the stop's detection and action: a core tick and its lateness (the page
/// read), a holder tick and its lateness (the rewind), the rewind's 1 ms
/// margin, and the backend's FIFO (32 frames at 48 kHz at most here)
pub const TAIL_MS: f64 = 2.0 + 4.0 + 1.0 + 4.0 + 32.0 / 48.0;

/// the player's clock: real time less the stops (from the client's log)
pub struct Clock {
    pub stops: Vec<(f64, f64)>,
}

impl Clock {
    pub fn from_log(text: &str) -> Clock {
        let mut stops = Vec::new();
        let mut open = None;
        // a timed start: the clock reads its stopped value at at_ns, so the
        // stop lasts until then (the restart's publish comes earlier)
        let mut timed = None;
        for l in text.lines() {
            let w: Vec<&str> = l.split_whitespace().collect();
            match (w.first(), w.get(1)) {
                (Some(&"#"), Some(&"clockstop")) => open = Some(w[2].parse::<f64>().unwrap()),
                (Some(&"#"), Some(&"timedstart")) => timed = Some(w[5].parse::<f64>().unwrap()),
                (Some(&"#"), Some(&"clockstart")) => {
                    if let Some(a) = open.take() {
                        stops.push((a, timed.take().unwrap_or(w[2].parse::<f64>().unwrap())));
                    }
                }
                _ => {}
            }
        }
        Clock { stops }
    }
    pub fn at(&self, t: f64) -> f64 {
        let mut p = 0.0;
        for &(a, b) in &self.stops {
            if t >= b {
                p += b - a;
            } else if t > a {
                p += t - a;
            }
        }
        t - p
    }
}

/// (held at, resumed at, snd_pcm_pause errors) from the client's log
pub fn pause_log(text: &str) -> (u64, u64, Vec<i32>) {
    let (mut at, mut back, mut errs) = (0, 0, Vec::new());
    for l in text.lines() {
        let w: Vec<&str> = l.split_whitespace().collect();
        match (w.first(), w.get(1)) {
            (Some(&"#"), Some(&"held")) => {
                at = w[3].parse().unwrap();
                errs.push(w[5].parse().unwrap());
            }
            (Some(&"#"), Some(&"resumed")) => {
                back = w[3].parse().unwrap();
                errs.push(w[5].parse().unwrap());
            }
            _ => {}
        }
    }
    (at, back, errs)
}

/// what one soft hold did to the heard content, in ms: how long sound went
/// on after the stop, when it came back after the restart, the content's
/// place on the player's clock after the restart less before the stop, and
/// the told delay's error against the player's clock while stopped (frames,
/// worst and count)
#[derive(Debug, Default)]
pub struct Hold {
    pub tail_ms: f64,
    pub back_ms: f64,
    pub moved_ms: f64,
    pub held_told_worst: f64,
    pub held_told_n: usize,
    /// the least and the most of those errors
    pub held_told_lo: f64,
    pub held_told_hi: f64,
}

impl Hold {
    /// Told while stopped: never short of where the first held frame goes (by more than
    /// `tol` frames), long by the hold's pad at most (`pad`, the holder's "frames of pad for
    /// what a release can place": the worst a release can be late, which a release acted on
    /// in time does not use, `hold_end`)
    pub fn told_while_stopped_ok(&self, pad: f64, tol: f64) -> bool {
        self.held_told_n >= 2 && self.held_told_lo > -tol && self.held_told_hi < pad + tol
    }
}

/// the pad the holder told while stopped (frames): its "frames of pad for what a release can
/// place", the largest of the holds in `holder`'s log
pub fn hold_pad(holder: &str) -> f64 {
    holder
        .lines()
        .filter_map(|l| l.split(" frames of pad for what a release can place").next()?.rsplit(": ").next()?.trim().parse::<f64>().ok())
        .fold(0.0, f64::max)
}

/// heard content: (time it reached the driver point, its content time in s)
pub fn assess(heard: &[(f64, f64)], clock: &Clock, told: &[(f64, f64, i64, f64)], rate: f64) -> Hold {
    let (t_stop, t_restart) = clock.stops[0];
    let mut h = Hold::default();
    let last = heard.iter().filter(|x| x.0 < t_restart).map(|x| x.0).fold(f64::MIN, f64::max);
    let first = heard.iter().filter(|x| x.0 >= t_restart).map(|x| x.0).fold(f64::MAX, f64::min);
    h.tail_ms = (last - t_stop) / 1e6;
    h.back_ms = (first - t_restart) / 1e6;
    let off = |a: f64, b: f64| {
        let v: Vec<f64> = heard.iter().filter(|x| x.0 >= a && x.0 < b).map(|x| clock.at(x.0) / 1e9 - x.1).collect();
        v.iter().sum::<f64>() / v.len().max(1) as f64
    };
    let before = off(t_stop - 1.0e9, t_stop - 0.05e9);
    let after = off(t_restart + 0.3e9, t_restart + 1.3e9);
    h.moved_ms = (after - before) * 1e3;
    if std::env::var_os("YSE_DUMP_OFF").is_some() {
        let mut a = t_stop - 1.0e9;
        while a < t_restart + 1.3e9 {
            eprintln!("off {:+8.1} ms: {:+.3} ms", (a - t_restart) / 1e6, (off(a, a + 0.1e9) - before) * 1e3);
            a += 0.1e9;
        }
    }
    // told while stopped: (sample instant, heard instant of the frame written next, told, -) against the clock
    for &(t, th, d, _) in told {
        let want = (clock.at(th) - clock.at(t)) * rate / 1e9;
        let e = d as f64 - want;
        if std::env::var_os("YSE_DUMP").is_some() {
            eprintln!("told at {:+.1} ms: {d} want {want:.1} err {e:+.1}", (t - t_stop) / 1e6);
        }
        if t <= t_stop + TAIL_MS * 1e6 || t >= t_restart {
            continue;
        }
        h.held_told_n += 1;
        if h.held_told_n == 1 {
            (h.held_told_lo, h.held_told_hi) = (e, e);
        }
        (h.held_told_lo, h.held_told_hi) = (h.held_told_lo.min(e), h.held_told_hi.max(e));
        if e.abs() > h.held_told_worst.abs() {
            h.held_told_worst = e;
        }
    }
    h
}

/// A told delay with the heard instant of the frame written next (`pcm_heard`).
pub type Told = (f64, f64, i64, f64);

/// PCM: every content frame heard, by its index, and the told delays with
/// the heard instant of the frame written next
pub fn pcm_heard(played: &Played, log: &ClientLog, seg: u32) -> (Vec<(f64, f64)>, Vec<Told>) {
    let mut heard = Vec::new();
    for r in played.runs.iter().filter(|r| r.0 == seg) {
        for k in (0..r.3).step_by(48) {
            if let Some(t) = played.time_of(r.2 + k) {
                heard.push((t, (r.1 as u64 + k) as f64 / 48000.0));
            }
        }
    }
    let mut told = Vec::new();
    for s in log.samples.iter().filter(|s| s.seg == seg) {
        if (s.t2 - s.t1) as f64 * 48000.0 / 1e9 > 1.0 {
            continue;
        }
        let t = (s.t1 as f64 + s.t2 as f64) / 2.0;
        if let Some(g) = played.global_of_after(seg, (s.written & 0xff_ffff) as u32, s.t1 as f64)
            && let Some(th) = played.time_of(g)
        {
            told.push((t, th, s.delay, 0.0));
        }
    }
    (heard, told)
}

/// the client's timed start: (seq, at_ns, lead-in frames, lead-in ms)
pub fn timed_log(text: &str) -> Option<(u32, f64, u64, u32)> {
    text.lines().find_map(|l| {
        let w: Vec<&str> = l.split_whitespace().collect();
        (w.get(1) == Some(&"timedstart")).then(|| (w[3].parse().unwrap(), w[5].parse().unwrap(), w[7].parse().unwrap(), w[9].parse().unwrap()))
    })
}


/// The told delay against when the frame was heard, in frames of time: the
/// sample's time plus the told delay against the frame's real play time. Across
/// a route switch content is skipped (it would have played in the gap), which
/// the frame-count reference reads as an error; the engine's promise is this:
/// a frame is heard when the delay told says.
pub fn time_errors(p: &Played, log: &ClientLog, keep: impl Fn(u64) -> bool) -> (usize, f64, f64) {
    time_errors_h(p, log, keep, |_| 0.0)
}

/// As [`time_errors`], against the H in effect at each sample (frames, `h(t1)`): a landing
/// with δ_prev tells each frame H earlier than it is heard
pub fn time_errors_h(p: &Played, log: &ClientLog, keep: impl Fn(u64) -> bool, h: impl Fn(u64) -> f64) -> (usize, f64, f64) {
    let v = time_error_samples(p, log, keep, h);
    let mut a: Vec<f64> = v.iter().map(|x| x.abs()).collect();
    a.sort_by(|x, y| x.partial_cmp(y).unwrap());
    let p99 = a.get((a.len() * 99 / 100).min(a.len().saturating_sub(1))).copied().unwrap_or(0.0);
    (v.len(), p99, a.last().copied().unwrap_or(0.0))
}

/// The mean of [`time_errors`]' errors (frames, signed: positive told late): what each sample's
/// quantisations (the told delay's whole frame, the call's window, the outputs' pointers) leave
/// is spread around it, a bias moves it. Over the ~90 samples of a few seconds it is known to
/// a few hundredths of a frame, where the worst sample is not to half a frame
pub fn time_error_mean(p: &Played, log: &ClientLog, keep: impl Fn(u64) -> bool) -> f64 {
    let v = time_error_samples(p, log, keep, |_| 0.0);
    v.iter().sum::<f64>() / v.len().max(1) as f64
}

fn time_error_samples(p: &Played, log: &ClientLog, keep: impl Fn(u64) -> bool, h: impl Fn(u64) -> f64) -> Vec<f64> {
    time_error_series_h(p, log, keep, h).into_iter().map(|(_, e)| e).collect()
}

/// [`time_errors`]' errors one by one, each with its sample's instant (t1, CLOCK_MONOTONIC_RAW
/// ns), in the order the player took them
pub fn time_error_series(p: &Played, log: &ClientLog, keep: impl Fn(u64) -> bool) -> Vec<(u64, f64)> {
    time_error_series_h(p, log, keep, |_| 0.0)
}

fn time_error_series_h(p: &Played, log: &ClientLog, keep: impl Fn(u64) -> bool, h: impl Fn(u64) -> f64) -> Vec<(u64, f64)> {
    let mut v = Vec::new();
    for s in &log.samples {
        if !keep(s.t1) {
            continue;
        }
        let Some(g) = p.global_of_after(s.seg, (s.written & 0xff_ffff) as u32, s.t1 as f64) else { continue };
        let Some(t) = p.time_of(g) else { continue };
        let rate = log.opens[s.open].0 as f64;
        if (s.t2 - s.t1) as f64 * rate / 1e9 > 1.0 {
            continue;
        }
        let mid = (s.t1 as f64 + s.t2 as f64) / 2.0;
        let err = s.delay as f64 - (t - mid) * rate / 1e9 + h(s.t1);
        if std::env::var_os("YSE_DUMP").is_some() {
            eprintln!("time t {} written {} told {} err {err:.2}", s.t1, s.written, s.delay);
        }
        v.push((s.t1, err));
    }
    v
}

