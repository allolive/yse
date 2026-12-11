// SPDX-License-Identifier: GPL-2.0-or-later
//! A speaker-set switch mid-film on the renderer route (the box pass, sw4: about 60 ms of the
//! DMA run dry, 42 DEFECT lines, the holder on time). Variant (a): the renderer writes nothing
//! for 60 ms (the renderer rebuilding its set); the holder says the renderer's output was empty,
//! and the told delay is exact again after it. The fix side follows from which variant the
//! box shows (the DEFECT line's wording): this measures and says it.
mod common;
use common::*;

const CORE: &[&str] = &["--pcm", "hdmi=yfake_a", "--fifo-frames", "hdmi=128"];
const PCM: &[&str] = &["--device", "yse", "--mode", "pcm", "--format", "s32", "--channels", "2", "--rate", "48000"];
/// what a told delay on the renderer route is exact to (tests/render.rs, derived there)
const RENDER_EXACT_FRAMES: f64 = 1.5;

#[test]
fn a_renderer_silent_60_ms_mid_stream_is_said_as_its_output_empty() {
    let Some(mut rig) = Rig::new("set_switch_renderer", &[Fake { name: "yfake_a", ppm: 30.0, fifo: 128 }], CORE).rt() else { return };
    let mut stub = rig.stub_spawn("r", &["--lead-ms", "20", "--declared-ms", "100", "--codecs", "0x1bc", "--paced", "384", "--block", "512", "--gap-at-ms", "4000", "--gap-ms", "60", "--from-ring"]);
    let t0 = std::time::Instant::now();
    while !rig.read("core.log").contains("renderer attached") {
        assert!(t0.elapsed().as_secs() < 5);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let (out, log) = rig.client("c", &[PCM, &["--seconds", "7"]].concat());
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let _ = stub.kill();
    let _ = stub.wait();
    let (holder, stubl) = (rig.read("holder.log"), rig.read("r.stub"));
    rig.stop();
    let defects: Vec<&str> = holder.lines().filter(|l| l.contains("DEFECT")).collect();
    let dry: u64 = defects.iter().filter_map(|l| l.split("playing stream: ").nth(1)?.split_whitespace().next()?.parse::<u64>().ok()).sum();
    eprintln!("set switch, the renderer silent 60 ms: {} DEFECT line(s), {dry} frames of silence fill; {:?}", defects.len(), stubl.lines().find(|l| l.contains("gap of")));
    assert!(stubl.contains("gap of 60 ms"), "the stand-in made no gap: {stubl}");
    assert!(!defects.is_empty(), "no run dry: the gap is not what the box showed");
    assert!(defects.iter().all(|l| l.contains("the renderer's output empty")), "{defects:#?}");
    // the told delay exact again a second after it
    let played = Played::new(&rig.output());
    let t_first = log.samples.first().map_or(0, |s| s.t1) as f64;
    let after = ClientLog { samples: log.samples.iter().copied().filter(|s| (s.t1 as f64) > t_first + 5.5e9).collect(), opens: log.opens.clone(), ..Default::default() };
    let e = delay_errors(&played, &after, clamp_of(&log));
    eprintln!("after it: {} samples, |max| {:.2} frames", e.n, e.max_abs);
    assert!(e.n > 10 && e.max_abs < RENDER_EXACT_FRAMES, "{} {}", e.n, e.max_abs);
}
