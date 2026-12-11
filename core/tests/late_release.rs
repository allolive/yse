// SPDX-License-Identifier: GPL-2.0-or-later
//! A release the core posts late (its tick preempted after it saw the player's clock restart):
//! the held output still lands where the restart puts it, the content does not move on the
//! clock. The rig 12-07 under load: a tick 4.157 ms late at an un-pause on the renderer route,
//! "the release took effect +4.56 ms from where it was asked", the content 4.5 ms late after.
mod common;
use common::hold::*;
use common::*;

fn fakes() -> Vec<Fake> {
    vec![Fake { name: "yfake_a", ppm: 30.0, fifo: 32 }, Fake { name: "yfake_b", ppm: -20.0, fifo: 16 }]
}
/// the told delay's bound on the renderer route (tests/render.rs)
const RENDER_EXACT_FRAMES: f64 = 1.5;
const CORE: &[&str] = &["--pcm", "hdmi=yfake_a", "--pcm", "surround71=yfake_b", "--fifo-frames", "hdmi=32", "--fifo-frames", "surround71=16"];
/// (`--ramp`: the stand-in renderer resamples by the rate asked, as a renderer does: its frames
/// read between two are read as places, `common::places`)
const PCM: &[&str] = &["--device", "yse", "--mode", "pcm", "--format", "s32", "--channels", "2", "--rate", "48000", "--ramp"];

fn wait_for(rig: &Rig, file: &str, what: &str, secs: u64) {
    let t0 = std::time::Instant::now();
    while !rig.read(file).contains(what) {
        assert!(t0.elapsed() < std::time::Duration::from_secs(secs), "no '{what}' in {file}:\n{}", rig.read(file));
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

struct Run {
    moved_ms: f64,
    /// the content's place on the clock in a span after the restart less before the stop (ms)
    moved_at: Vec<f64>,
    back_ms: f64,
    told_n: usize,
    told_p99: f64,
    told_worst: f64,
    holes: (u64, u64),
    core: String,
    holder: String,
}

/// the renderer route's pause (as vs_pause.rs's caching case: Kodi's pause 60 ms after the
/// clock's stop), held 600 ms, the core's tick that releases it `ms` late
fn run(tag: &str, script: &str, ms: u32) -> Option<Run> {
    run_for(tag, script, ms, "3", &[])
}

/// `run`, the player `secs` long, the stand-in renderer with `stub` more, the content's place
/// read at each of `at` (s after the restart, a second each)
fn run_for(tag: &str, script: &str, ms: u32, secs: &str, at: &[f64]) -> Option<Run> {
    // the fault goes to the core through the environment: one rig at a time sets it
    static ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let env = ENV.lock().unwrap_or_else(|e| e.into_inner());
    unsafe { std::env::set_var("YSE_CORE_FAULT", format!("late-restart:{ms}")) };
    let rig = Rig::new(tag, &fakes(), CORE).rt();
    unsafe { std::env::remove_var("YSE_CORE_FAULT") };
    drop(env);
    let mut rig = rig?;
    let page = rig.page.display().to_string();
    let start = rig.start_file().display().to_string();
    let mut stub = rig.stub_spawn("r", &["--lead-ms", "10", "--declared-ms", "20"]);
    wait_for(&rig, "core.log", "renderer attached", 5);
    let mut args: Vec<&str> = PCM.to_vec();
    args.extend_from_slice(&["--seconds", secs, "--page", &page, "--settle-after", "0.3", "--script", script, "--start-file", &start, "--late-ms", "60"]);
    let (out, log) = rig.client("c", &args);
    let text = rig.read("c.client");
    let _ = stub.kill();
    rig.stop();
    assert!(out.status.success(), "{tag}: {}", String::from_utf8_lossy(&out.stderr));
    let played = Played::new(&rig.output());
    let clock = Clock::from_log(&text);
    let (_, t_restart) = clock.stops[0];
    let (heard, told) = pcm_heard(&played, &log, 0);
    let h = assess(&heard, &clock, &told, 48000.0);
    let (told_n, told_p99, told_worst) = time_errors(&played, &log, |t| t as f64 > t_restart + 50e6);
    let (t_stop, _) = clock.stops[0];
    let off = |a: f64, b: f64| {
        let v: Vec<f64> = heard.iter().filter(|x| x.0 >= a && x.0 < b).map(|x| clock.at(x.0) / 1e9 - x.1).collect();
        v.iter().sum::<f64>() / v.len().max(1) as f64
    };
    let before = off(t_stop - 1.0e9, t_stop - 0.05e9);
    let moved_at: Vec<f64> = at.iter().map(|&s| (off(t_restart + s * 1e9, t_restart + (s + 1.0) * 1e9) - before) * 1e3).collect();
    let r = Run { moved_ms: h.moved_ms, moved_at, back_ms: h.back_ms, told_n, told_p99, told_worst, holes: content_holes(&played), core: rig.read("core.log"), holder: rig.read("holder.log") };
    eprintln!("{tag}: back {:+.2} ms from the restart; content moved {:+.3} ms; told after the restart {} samples p99 {:.2} worst {:.2} frames", r.back_ms, r.moved_ms, r.told_n, r.told_p99, r.told_worst);
    Some(r)
}

/// The timed un-pause (Kodi's un-pause and, 29_25, its buffering hold's end on the engine's
/// device), the core's tick that answers it 6 ms late (past the 4 ms its target allows): the
/// answer is its release budget ahead of the instant the tick read, so the held output lands
/// where the clock reads its stop; nothing moves, every frame once, every delay told exact
#[test]
fn a_late_tick_at_a_timed_release_moves_nothing() {
    let tag = "late_release_timed";
    let Some(r) = run(tag, "1.5:stopt:600", 6) else { return };
    assert!(r.core.contains("renderer route: timed start 1"), "{tag}: {}", r.core);
    assert_eq!(r.holes, (0, 0), "{tag}: every frame once");
    assert!(r.moved_ms.abs() < 0.5, "{tag}: the content moved {:.3} ms on the clock\n{}", r.moved_ms, r.core);
    assert!(r.told_n > 20 && r.told_worst < RENDER_EXACT_FRAMES, "{tag}: told after the restart: {} samples, worst {:.2}", r.told_n, r.told_worst);
}

/// A restart the engine only sees on the page (a player that does not time its restart), the
/// core's tick 6 ms late: the release cannot be placed in the past, so the content comes back
/// that much late on the clock, and it is owed back at once (Olivier's rule: resample to match,
/// at once): the renderer asked 500 ppm faster (binaurald's warp::OWED, about 0.9 cent) until
/// repaid. The content back on the clock within half a millisecond once repaid (5.8 ms takes
/// 11.7 s), every frame once, every delay told after the restart exact throughout the repay. Kodi times
/// every restart on the engine's device (29_15, 29_25), so this is another player's
#[test]
fn a_restart_seen_late_is_owed_back_at_500_ppm() {
    let tag = "late_release_untimed";
    let Some(r) = run_for(tag, "1.5:stop:600", 6, "17", &[0.3, 13.0]) else { return };
    eprintln!("{tag}: moved {:?} ms (just after the restart, once repaid)", r.moved_at);
    assert!(r.holder.contains("ms late for the clock's restart"), "{tag}: {}", r.holder);
    assert!(r.core.contains("owed back at 500 ppm"), "{tag}: {}", r.core);
    // repaid by the renderer's resampler playing faster: nothing left out, nothing twice
    assert_eq!(r.holes, (0, 0), "{tag}: every frame once");
    assert!(r.moved_at[0] > 2.0, "{tag}: the content not late after the restart: the fault did not bite: {:?}", r.moved_at);
    assert!(r.moved_at[1].abs() < 0.5, "{tag}: the content not back once repaid: {:?}", r.moved_at);
    // (while repaying, the delay told was late by 1.6 to 2.0 frames in every half second of the
    // repay, under 0.4 once repaid (the rig 12-11): the frames read and not heard yet, and the
    // frames the player wrote after the timeline's publish (a period of 2400, asked at once),
    // told at their count. Their repay counted (RenderOut::repaid_by_read, yse_shm.h repay_*),
    // 0.0 to 0.45 frames in each half second, its worst sample 0.97: what is left is the
    // renderer's card, 30 ppm fast, over the delay told at the nominal rate, as after the repay)
    assert!(r.told_n > 200 && r.told_worst < RENDER_EXACT_FRAMES, "{tag}: told after the restart: {} samples, p99 {:.2}, worst {:.2}", r.told_n, r.told_p99, r.told_worst);
}
