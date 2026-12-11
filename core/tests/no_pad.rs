// SPDX-License-Identifier: GPL-2.0-or-later
//! No zero ever goes into a stream that plays. On the box (11-30, a 3D
//! TrueHD film, Virtual Sound On) the holder padded zeros under the
//! renderer's output whenever its DMA fell under its low water with the core
//! ring empty, and cut them only if the renderer's next block landed within
//! the 4.6 ms left: five pads of 221-568 frames played in 3.3 minutes, each
//! heard as a crack. Now the holder pads nothing under a playing stream; the
//! lead that keeps the DMA fed is the engine's (its pipeline target, grown
//! to the worst core and holder lateness measured) and the renderer's floor
//! (`yse_render.floor_us`), which the stand-in renderer paces at, as on the box
//! does (`--paced-floor`). Late holder and core ticks are injected through
//! test/late_shim.c (its own binary: the environment is the processes').
mod common;
use common::*;

const CORE: &[&str] = &["--pcm", "hdmi=yfake_a", "--fifo-frames", "hdmi=128"];
const PCM: &[&str] = &["--device", "yse", "--mode", "pcm", "--format", "s32", "--channels", "2", "--rate", "48000"];

/// Frames not the player's inside the renderer's output stream after its first content frame
/// (pads), and the silence fill inside it (the DMA run dry): (pad frames, pad runs, fill)
fn inside(p: &Played) -> (u64, usize, u64) {
    let first = p.runs.iter().map(|r| r.2).min().unwrap_or(0);
    let last = p.runs.iter().map(|r| r.2 + r.3).max().unwrap_or(0);
    let runs: Vec<(u64, u64)> = p.pad_runs.iter().copied().filter(|r| r.0 > first && r.0 < last).collect();
    (runs.iter().map(|r| r.1).sum(), runs.len(), p.inner_underrun)
}

/// The renderer (paced at the engine's floor, as on the box) under holder ticks held off 4 ms
/// (the box's worst measured under a 3D film, 4.10 ms) and core ticks 6 ms late: once each is
/// measured the lead allows for it, and nothing but the player's content plays inside the
/// stream: no pad, no silence fill, from the first late tick on as well (the floor's own
/// margin covers a first late tick up to the configured lateness).
#[test]
fn late_holder_and_core_ticks_never_put_a_zero_into_a_playing_stream() {
    let Some(r) = run("no_pad_late", true) else { return };
    assert!(r.grown.iter().any(|l| l.contains("the holder ticked")), "no late holder tick measured: {:?}", r.grown);
    assert!(r.grown.iter().any(|l| l.contains("a tick ")), "no late core tick measured: {:?}", r.grown);
    assert!(r.floor > 0, "the renderer never saw a floor");
    assert_eq!(r.starves, 0);
    assert_eq!((r.pad, r.runs, r.fill, r.dry), (0, 0, 0, 0), "{}", r.holder);
}

/// The same late ticks under the renderer paced at the old level (384 frames, the floor not
/// taken): the holder still pads nothing (only the player's frames or, run dry, the hardware's
/// silence fill), and every run dry is counted and said as the defect it is. What the floor is
/// for, measured: under the same ticks the old level runs dry.
#[test]
fn at_the_old_level_the_same_late_ticks_run_dry_counted_and_nothing_is_padded() {
    let Some(r) = run("no_pad_old", false) else { return };
    assert_eq!((r.pad, r.runs), (0, 0), "{}", r.holder);
    assert!(r.dry > 0 && r.fill > 0, "the old level never ran dry under the late ticks: the test does not measure what the floor is for");
    assert_eq!(r.dry, r.holder.matches("DEFECT backend").count());
}

struct Run {
    grown: Vec<String>,
    floor: usize,
    dry: usize,
    starves: usize,
    pad: u64,
    runs: usize,
    fill: u64,
    holder: String,
    /// held until the test's asserts are done: a failure keeps it (its logs and what played)
    _rig: Rig,
}

/// None: the rig is not real-time (`Rig::rt`, said), the test skipped
fn run(tag: &str, floor: bool) -> Option<Run> {
    let shim = build_dir().join("late_shim.so").display().to_string();
    // SAFETY: the only test in this binary that sets them; set before any process starts
    unsafe {
        std::env::set_var("LD_PRELOAD", &shim);
        std::env::set_var("YSE_LATE_TICK_US", "6000");
        std::env::set_var("YSE_LATE_TICK_EVERY", "700");
        std::env::set_var("YSE_LATE_HOLDER_TICK_US", "4000");
        std::env::set_var("YSE_LATE_HOLDER_TICK_EVERY", "1100");
    }
    let fakes = vec![Fake { name: "yfake_a", ppm: 30.0, fifo: 128 }];
    let mut rig = Rig::new(tag, &fakes, CORE).rt()?;
    let mut stub = rig.stub_spawn("r", &["--lead-ms", "20", "--declared-ms", "100", "--codecs", "0x1bc", "--paced", "384", "--paced-floor", if floor { "1" } else { "0" }, "--block", "512"]);
    let t0 = std::time::Instant::now();
    while !rig.read("core.log").contains("renderer attached") {
        assert!(t0.elapsed().as_secs() < 5, "{}", rig.read("core.log"));
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let (out, _log) = rig.client("c", &[PCM, &["--seconds", "12"]].concat());
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let _ = stub.kill();
    let _ = stub.wait();
    let (core, holder, s) = (rig.read("core.log"), rig.read("holder.log"), rig.read("r.stub"));
    rig.stop();
    let grown: Vec<String> = core.lines().filter(|l| l.contains("now allows for it")).map(String::from).collect();
    let floors: Vec<&str> = s.lines().filter(|l| l.starts_with("floor ") || l.contains(" floor ")).collect();
    let dry = holder.matches("DEFECT backend").count();
    let starves = s.matches("output underrun").count();
    let played = Played::new(&rig.output());
    let (pad, runs, fill) = inside(&played);
    eprintln!("{tag}: lead grown: {grown:?}\nrenderer floor: {floors:?}\ninside the stream: {pad} pad frames in {runs} run(s), {fill} frames of silence fill; {dry} dry defect(s), {starves} renderer underrun(s)");
    Some(Run { grown, floor: floors.len(), dry, starves, pad, runs, fill, holder, _rig: rig })
}
