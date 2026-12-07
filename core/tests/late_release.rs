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
const CORE: &[&str] = &["--pcm", "hdmi=yfake_a", "--pcm", "surround71=yfake_b", "--fifo-frames", "hdmi=32", "--fifo-frames", "surround71=16"];
const PCM: &[&str] = &["--device", "yse", "--mode", "pcm", "--format", "s32", "--channels", "2", "--rate", "48000"];

fn wait_for(rig: &Rig, file: &str, what: &str, secs: u64) {
    let t0 = std::time::Instant::now();
    while !rig.read(file).contains(what) {
        assert!(t0.elapsed() < std::time::Duration::from_secs(secs), "no '{what}' in {file}:\n{}", rig.read(file));
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

struct Run {
    moved_ms: f64,
    back_ms: f64,
    told_n: usize,
    told_worst: f64,
    holes: (u64, u64),
    core: String,
    holder: String,
}

/// the renderer route's pause (as vs_pause.rs's caching case: Kodi's pause 60 ms after the
/// clock's stop), held 600 ms, the core's tick that releases it `ms` late
fn run(tag: &str, script: &str, ms: u32) -> Option<Run> {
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
    args.extend_from_slice(&["--seconds", "3", "--page", &page, "--settle-after", "0.3", "--script", script, "--start-file", &start, "--late-ms", "60"]);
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
    let (told_n, _, told_worst) = time_errors(&played, &log, |t| t as f64 > t_restart + 50e6);
    let r = Run { moved_ms: h.moved_ms, back_ms: h.back_ms, told_n, told_worst, holes: content_holes(&played), core: rig.read("core.log"), holder: rig.read("holder.log") };
    eprintln!("{tag}: back {:+.2} ms from the restart; content moved {:+.3} ms; told after the restart {} samples worst {:.2} frames", r.back_ms, r.moved_ms, r.told_n, r.told_worst);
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
    assert!(r.told_n > 20 && r.told_worst < 1.5, "{tag}: told after the restart: {} samples, worst {:.2}", r.told_n, r.told_worst);
}

/// A restart the engine only sees on the page (a player that does not time its restart), the
/// core's tick 6 ms late: the release cannot be placed in the past. The holder says how late,
/// nothing is lost or played twice, and every delay told after it is where the sound plays
/// (the player's sync sees it). Kodi times every restart on the engine's device (29_15, 29_25)
#[test]
fn a_restart_seen_late_is_said_and_told_as_it_plays() {
    let tag = "late_release_untimed";
    let Some(r) = run(tag, "1.5:stop:600", 6) else { return };
    assert!(r.holder.contains("ms late for the clock's restart"), "{tag}: {}", r.holder);
    assert_eq!(r.holes, (0, 0), "{tag}: every frame once");
    assert!(r.told_n > 20 && r.told_worst < 1.5, "{tag}: told after the restart: {} samples, worst {:.2}", r.told_n, r.told_worst);
}
