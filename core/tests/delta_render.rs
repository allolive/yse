// SPDX-License-Identifier: GPL-2.0-or-later
//! δ_prev on the renderer route (Virtual Sound On, the box's usual route): a stream landed
//! there learns its picture's settled δ as on a backend, the next stream in that display mode
//! lands with it, and the δ_prev file is written for the next boot (the box, 11-30 overnight:
//! 844 landings with delta_prev 0, each "settled at delta -3.934 ms", and no file).
mod common;
use common::*;

const CORE: &[&str] = &["--pcm", "hdmi=yfake_a", "--fifo-frames", "hdmi=128"];

/// the told delay against when the frame was heard, H added (as tests/landing.rs): its samples
/// and the worst error, frames. From the first write past the prefill (the client's buffer,
/// 9600 frames): before the stream starts the renderer route tells what is queued, no instant
/// (with δ_prev 0 as well: tests/lead_sync.rs, its second 0)
fn h_late(played: &Played, log: &ClientLog, seg: u32, h: f64) -> (usize, f64) {
    let (mut n, mut worst) = (0, 0.0f64);
    for s in log.samples.iter().filter(|s| s.seg == seg && (s.written & 0xff_ffff) > 9600) {
        let Some(g) = played.global_of_after(seg, (s.written & 0xff_ffff) as u32, s.t1 as f64) else { continue };
        if (s.t2 - s.t1) as f64 * 48000.0 / 1e9 > 1.0 {
            continue;
        }
        let reference = g as f64 - played.driver_at((s.t1 as f64 + s.t2 as f64) / 2.0);
        worst = worst.max((s.delay as f64 - reference + h).abs());
        n += 1;
    }
    (n, worst)
}

#[test]
fn a_delta_settled_on_the_renderer_route_is_learned_and_kept() {
    let file = std::env::temp_dir().join(format!("yse-delta-prev-render-{}", std::process::id()));
    let _ = std::fs::remove_file(&file);
    let f = file.display().to_string();
    let core: Vec<&str> = [CORE, &["--delta-file", &f]].concat();
    let Some(mut rig) = Rig::new("delta_render", &[Fake { name: "yfake_a", ppm: 30.0, fifo: 128 }], &core).rt() else { return };
    let page = rig.page.display().to_string();
    let mut stub = rig.stub_spawn("r", &["--lead-ms", "20", "--declared-ms", "100", "--codecs", "0x1bc", "--paced", "384", "--block", "512"]);
    let t0 = std::time::Instant::now();
    while !rig.read("core.log").contains("renderer attached") {
        assert!(t0.elapsed().as_secs() < 5);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let play = |tag: &str, secs: &str, seg: &str| {
        let a = ["--device", "yse", "--mode", "pcm", "--format", "s32", "--channels", "2", "--rate", "48000", "--seconds", secs, "--page", &page, "--delta-ms", "25", "--settle-after", "0.3", "--seg", seg];
        let (out, log) = rig.client(tag, &a);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        log
    };
    let _ = play("a", "3.0", "0");
    let log = play("b", "1.5", "1");
    // the file is written by the log's thread: given a moment
    std::thread::sleep(std::time::Duration::from_millis(300));
    let _ = stub.kill();
    let _ = stub.wait();
    let text = rig.read("core.log");
    rig.stop();
    let lines: Vec<&str> = text.lines().filter(|l| l.contains("renderer route (") || l.contains("delta") || l.contains("δ_prev")).collect();
    eprintln!("{lines:#?}");
    assert!(text.contains("stream 0: on the renderer route"), "{text}");
    assert!(text.contains("none yet"), "the absent file said: {text}");
    assert!(text.contains("settled at delta 25.000 ms (landed with delta_prev 0.000 ms)") || text.contains("settled at delta 25.000 ms"), "{text}");
    assert!(text.contains("landed with delta_prev 25.000 ms"), "the next stream did not land with the learned delta: {text}");
    assert!(text.contains(&format!("{f} written")), "the file's write said: {text}");
    // the second stream heard where told, its H the learned 25 ms, from its first samples
    let played = Played::new(&rig.output());
    let (n, worst) = h_late(&played, &log, 1, 25e-3 * 48000.0);
    eprintln!("the next stream: {n} samples, worst |told - true + H| {worst:.3} frames");
    assert!(n > 10 && worst < 1.0, "{n} {worst}");
    let kept = std::fs::read_to_string(&file).expect("the δ_prev file");
    assert!(kept.starts_with("yse-delta-prev 1\n1 25"), "{kept}");
    let _ = std::fs::remove_file(&file);
}

/// A film's start on the box: the stream lands, then Kodi bumps the page's generation as its
/// clock starts (a LAND, no clock stop since the landing). That generation's settled δ is the
/// film's and is learned: the next stream lands with it (batch8: no δ learned in any boot, ~50
/// landings at 0 each, every film start having such a LAND)
#[test]
fn a_generation_at_the_clock_s_start_still_learns_the_delta() {
    let Some(mut rig) = Rig::new("delta_gen_start", &[Fake { name: "yfake_a", ppm: 30.0, fifo: 128 }], CORE).rt() else { return };
    let page = rig.page.display().to_string();
    let play = |tag: &str, secs: &str, seg: &str, script: &str| {
        let a = ["--device", "yse", "--mode", "pcm", "--format", "s32", "--channels", "2", "--rate", "48000", "--seconds", secs, "--page", &page, "--delta-ms", "25", "--settle-after", "0.3", "--seg", seg, "--script", script];
        let (out, _) = rig.client(tag, &a);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    };
    play("a", "3.0", "0", "0.1:gen");
    play("b", "1.5", "1", "");
    let text = rig.read("core.log");
    rig.stop();
    assert!(text.contains("settled at delta 25.000 ms"), "{text}");
    assert!(text.contains("landed with delta_prev 25.000 ms"), "the delta settled after the start's LAND was not learned: {text}");
}
