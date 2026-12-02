// SPDX-License-Identifier: GPL-2.0-or-later
//! The sw4 set switch's other possible cause (tests/set_switch.rs): the renderer writes on,
//! the core's tick late once mid-stream. The holder says the frames were waiting (the core
//! late), and the told delay is exact again after it. 15 ms late: under the holder's hang bound
//! for the renderer's output (`hang_ns`: half its ring past a period, 18 ms for 1920 frames at
//! 48 kHz). A core 60 ms late is past it: the holder takes it for hung ("the core is gone"),
//! which the box pass did not log at sw4

mod common;
use common::*;

const CORE: &[&str] = &["--pcm", "hdmi=yfake_a", "--fifo-frames", "hdmi=128"];
const PCM: &[&str] = &["--device", "yse", "--mode", "pcm", "--format", "s32", "--channels", "2", "--rate", "48000"];
/// what a told delay on the renderer route is exact to (tests/render.rs, derived there)
const RENDER_EXACT_FRAMES: f64 = 1.5;

#[test]
fn a_core_late_mid_stream_is_said_as_the_core_late() {
    let shim = build_dir().join("late_shim.so").display().to_string();
    // SAFETY: the only test in this binary; set before any process starts
    unsafe {
        std::env::set_var("LD_PRELOAD", &shim);
        std::env::set_var("YSE_LATE_TICK_US", "15000");
        // one late tick, 4.5 s into the core's run (the client plays from about 1.5 s)
        std::env::set_var("YSE_LATE_TICK_EVERY", "4500");
    }
    let Some(mut rig) = Rig::new("set_switch_core", &[Fake { name: "yfake_a", ppm: 30.0, fifo: 128 }], CORE).rt() else { return };
    let mut stub = rig.stub_spawn("r", &["--lead-ms", "20", "--declared-ms", "100", "--codecs", "0x1bc", "--paced", "384", "--block", "512"]);
    let t0 = std::time::Instant::now();
    while !rig.read("core.log").contains("renderer attached") {
        assert!(t0.elapsed().as_secs() < 5);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let (out, log) = rig.client("c", &[PCM, &["--seconds", "6"]].concat());
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let _ = stub.kill();
    let _ = stub.wait();
    let (holder, core) = (rig.read("holder.log"), rig.read("core.log"));
    rig.stop();
    let defects: Vec<&str> = holder.lines().filter(|l| l.contains("DEFECT")).collect();
    let dry: u64 = defects.iter().filter_map(|l| l.split("playing stream: ").nth(1)?.split_whitespace().next()?.parse::<u64>().ok()).sum();
    let late: Vec<&str> = core.lines().filter(|l| l.contains("now allows for it")).collect();
    eprintln!("set switch, the core 15 ms late: {} DEFECT line(s), {dry} frames of silence fill; lead grown {late:?}", defects.len());
    assert!(!defects.is_empty(), "no run dry under a late core");
    assert!(!holder.contains("the core is gone"), "taken for hung: {holder}");
    assert!(defects.iter().all(|l| l.contains("the core late") || l.contains("the renderer's output empty")), "{defects:#?}");
    assert!(defects.iter().any(|l| l.contains("the core late")), "{defects:#?}");
    let played = Played::new(&rig.output());
    let t_first = log.samples.first().map_or(0, |s| s.t1) as f64;
    for k in 0..6u64 {
        let part = ClientLog { samples: log.samples.iter().copied().filter(|s| (s.t1 as f64) >= t_first + k as f64 * 1e9 && (s.t1 as f64) < t_first + (k + 1) as f64 * 1e9).collect(), opens: log.opens.clone(), ..Default::default() };
        let e = delay_errors(&played, &part, clamp_of(&log));
        eprintln!("second {k}: {} samples, told - heard mean {:+.2} frames, |max| {:.2}", e.n, e.mean, e.max_abs);
    }
    let after = ClientLog { samples: log.samples.iter().copied().filter(|s| (s.t1 as f64) > t_first + 5.0e9).collect(), opens: log.opens.clone(), ..Default::default() };
    // (from the second after the late tick's: a delay told just before the run dry is heard
    // after its silence fill, off by the part that came after it, up to 63 frames measured:
    // no delay told before it can foresee it)
    let e = delay_errors(&played, &after, clamp_of(&log));
    eprintln!("after it: {} samples, |max| {:.2} frames", e.n, e.max_abs);
    assert!(e.n > 10 && e.max_abs < RENDER_EXACT_FRAMES, "{} {}", e.n, e.max_abs);
}
