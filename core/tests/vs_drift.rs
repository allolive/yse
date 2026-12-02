// SPDX-License-Identifier: GPL-2.0-or-later
//! The renderer route's clock drift (Virtual Sound) against what the fake
//! backends played. The stand-in renderer plays through its own YSE output,
//! which the core puts on a fake backend whose clock is `ppm` off the
//! player's: the content is heard later and later (or earlier), the picture
//! (the player's page, δ fixed) where it was. The core measures the audio's
//! displacement from the renderer's mapping and, the clock trim reaching no
//! fake, asks the renderer for a rate; the stub plays it (`--follow-rate`,
//! an order-zero resampler that keeps the content tags whole).
//!
//! The lead is measured from what was heard: when each content frame
//! reached the fake's driver point, less when the player's clock had it due
//! (its index at the nominal rate), from the landing on.
mod common;
use common::*;
use std::time::{Duration, Instant};

const CORE: &[&str] = &["--pcm", "hdmi=yfake_a", "--pcm", "surround71=yfake_b", "--fifo-frames", "hdmi=32", "--fifo-frames", "surround71=16"];
const PCM: &[&str] = &["--device", "yse", "--mode", "pcm", "--format", "s32", "--channels", "2", "--rate", "48000"];
/// the player plays this long; the lead is judged from SETTLED_S on
const SECONDS: f64 = 60.0;
const SETTLED_S: f64 = 15.0;
/// the deadband the trim's law holds inside (trim::DEADBAND_S), and what
/// the heard times are exact to: the stub's mapping and the fake's frame
/// (a frame each), and the order-zero resampler's phase (a frame)
const DEADBAND_MS: f64 = 0.5;
const HEARD_EXACT_MS: f64 = 3.0 / 48.0;

fn wait_for(rig: &Rig, file: &str, what: &str, n: usize, secs: u64) {
    let t0 = Instant::now();
    while rig.read(file).matches(what).count() < n {
        assert!(t0.elapsed() < Duration::from_secs(secs), "no '{what}' in {file}:\n{}", rig.read(file));
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// (heard at, lead) every 100 ms of content: when the frame was heard less
/// its index at the nominal rate, ns (an offset of its own: what matters is
/// how it moves)
fn leads(p: &Played) -> Vec<(f64, f64)> {
    let npf = 1e9 / 48000.0;
    let mut v = Vec::new();
    for r in &p.runs {
        let mut i = 0u64;
        while i < r.3 {
            if let Some(t) = p.time_of(r.2 + i) {
                v.push((t, t - (r.1 as f64 + i as f64) * npf));
            }
            i += 4800;
        }
    }
    v.sort_by(|a, b| a.0.total_cmp(&b.0));
    v
}

/// the least-squares slope of the lead, ppm
fn slope_ppm(v: &[(f64, f64)]) -> f64 {
    let n = v.len() as f64;
    let (mt, ml) = (v.iter().map(|x| x.0).sum::<f64>() / n, v.iter().map(|x| x.1).sum::<f64>() / n);
    let sxx: f64 = v.iter().map(|x| (x.0 - mt).powi(2)).sum();
    let sxy: f64 = v.iter().map(|x| (x.0 - mt) * (x.1 - ml)).sum();
    sxy / sxx * 1e6
}

struct Run {
    /// the lead's slope from SETTLED_S on, ppm
    slope: f64,
    /// how far the lead went from where it was at the landing, from SETTLED_S on, ms
    worst_ms: f64,
    /// the core's last report of the renderer route
    report: String,
    /// content frames left out and said twice (the stub's resampler)
    lost: u64,
    dup: u64,
}

fn run(tag: &str, ppm: f64, follow: bool) -> Option<Run> {
    let fakes = [Fake { name: "yfake_a", ppm, fifo: 32 }, Fake { name: "yfake_b", ppm: -20.0, fifo: 16 }];
    let mut rig = Rig::new(tag, &fakes, CORE).rt()?;
    let mut args = vec!["--lead-ms", "10", "--declared-ms", "20"];
    if follow {
        args.push("--follow-rate");
    }
    let mut stub = rig.stub_spawn("r", &args);
    wait_for(&rig, "core.log", "renderer attached", 1, 5);
    // the player's page: its picture still against its clock (δ 0), its start sync settled at once
    let page = rig.page.to_str().unwrap().to_string();
    let (out, _log) = rig.client("c", &[PCM, &["--seconds", &SECONDS.to_string(), "--page", &page, "--settle-after", "0.3"]].concat());
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let _ = stub.kill();
    let _ = stub.wait();
    let core = rig.read("core.log");
    assert!(core.contains("on the renderer route"), "{core}");
    rig.stop();
    let played = Played::new(&rig.output());
    let v = leads(&played);
    assert!(v.len() > 100, "{}", v.len());
    let t0 = v[0].0;
    // the lead at the landing: the content's first second heard on the renderer
    let l0 = v.iter().take_while(|x| x.0 < t0 + 1e9).map(|x| x.1).sum::<f64>() / v.iter().take_while(|x| x.0 < t0 + 1e9).count() as f64;
    let late: Vec<(f64, f64)> = v.iter().copied().filter(|x| x.0 > t0 + SETTLED_S * 1e9).collect();
    let worst_ms = late.iter().map(|x| (x.1 - l0).abs()).fold(0.0, f64::max) / 1e6;
    let slope = slope_ppm(&late);
    let report = core.lines().rfind(|l| l.contains("renderer route: the picture's residual")).unwrap_or("").to_string();
    let (mut lost, mut dup) = (0u64, 0u64);
    for w in played.runs.windows(2) {
        let (a, b) = (w[0], w[1]);
        if a.0 == b.0 {
            let end = a.1 as u64 + a.3;
            if b.1 as u64 > end {
                lost += b.1 as u64 - end;
            } else if (b.1 as u64) < end {
                dup += end - b.1 as u64;
            }
        }
    }
    let early = v.iter().filter(|x| x.0 < t0 + 5e9).step_by(5).map(|x| format!("{:.1}s {:+.3}", (x.0 - t0) / 1e9, (x.1 - l0) / 1e6)).collect::<Vec<_>>().join(", ");
    eprintln!("{tag}: the first 5 s: {early}");
    let lead_line = late.iter().step_by(late.len() / 8 + 1).map(|x| format!("{:.0}s {:+.3}", (x.0 - t0) / 1e9, (x.1 - l0) / 1e6)).collect::<Vec<_>>().join(", ");
    eprintln!("{tag}: output {ppm:+.0} ppm, rate followed {follow}: the lead from the landing (ms) {lead_line}; slope {slope:+.2} ppm, worst {worst_ms:.3} ms; content left out {lost}, said twice {dup}\n  core: {report}");
    Some(Run { slope, worst_ms, report, lost, dup })
}

/// An output 30 ppm fast and one 40 ppm slow: the renderer's rate holds the
/// lead within the deadband from the landing on, its slope gone; the rate
/// asked is the clock's, and what the order-zero stand-in leaves out or
/// says twice is that rate's frames, nothing else
#[test]
fn the_renderers_rate_holds_a_drifting_output_on_the_picture() {
    for (tag, ppm) in [("vs_drift_fast", 30.0), ("vs_drift_slow", -40.0)] {
        let Some(r) = run(tag, ppm, true) else { return };
        assert!(r.worst_ms <= DEADBAND_MS + HEARD_EXACT_MS, "{tag}: {} ms", r.worst_ms);
        assert!(r.slope.abs() < 3.0, "{tag}: {} ppm", r.slope);
        assert!(r.report.contains("by the renderer's rate"), "{tag}: {}", r.report);
        // the frames the rate moves over the minute, a tenth either way
        let frames = ppm.abs() * 1e-6 * 48000.0 * SECONDS;
        let (moved, other) = if ppm > 0.0 { (r.dup, r.lost) } else { (r.lost, r.dup) };
        assert!(moved as f64 <= frames * 1.1 + 2.0 && other <= 2, "{tag}: {} left out, {} twice (about {frames:.0})", r.lost, r.dup);
    }
}

/// Without it (a renderer that does not play the rate) the lead walks off at
/// the output's drift: what the fix takes out
#[test]
fn a_renderer_that_ignores_the_rate_drifts_off_the_picture() {
    let Some(r) = run("vs_drift_ignored", 30.0, false) else { return };
    assert!((r.slope.abs() - 30.0).abs() < 3.0, "{} ppm", r.slope);
    assert!(r.worst_ms > 1.0, "{} ms", r.worst_ms);
    assert_eq!((r.lost, r.dup), (0, 0));
}
