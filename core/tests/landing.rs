// SPDX-License-Identifier: GPL-2.0-or-later
//! H once per generation, hidden from the told delay,
//! and the seek tail cut, against what the fake played.
mod common;
use common::*;

fn fakes() -> Vec<Fake> {
    vec![Fake { name: "yfake_a", ppm: 30.0, fifo: 32 }]
}
const CORE: &[&str] = &["--pcm", "hdmi=yfake_a", "--fifo-frames", "hdmi=32", "--fifo-frames", "surround71=16"];

fn split(log: &ClientLog, seg: u32) -> ClientLog {
    ClientLog { samples: log.samples.iter().copied().filter(|s| s.seg == seg).collect(), opens: log.opens.clone(), ..Default::default() }
}

#[test]
fn the_next_generation_lands_h_hidden_and_the_seek_tail_is_cut() {
    landing_run("landing", "0");
}

/// Kodi's audio delay is Kodi's: it moves the picture (on the direct path
/// today and here), so it never enters H; with a 30 ms audio delay set, the
/// sound lands exactly where it lands with none
#[test]
fn kodis_audio_delay_does_not_enter_h() {
    landing_run("landing_aim", "30");
}

fn landing_run(test: &str, aim_ms: &str) {
    let Some(mut rig) = Rig::new(test, &fakes(), CORE).rt() else { return };
    let page = rig.page.display().to_string();
    // the picture runs 12 ms behind Kodi's clock; settled after 0.3 s; a seek at 2.5 s
    let (out, log) = rig.client(
        "c",
        &["--device", "yse", "--mode", "pcm", "--seconds", "4", "--page", &page, "--delta-ms", "12", "--aim-ms", aim_ms, "--settle-after", "0.3", "--script", "2.5:flush"],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let core = rig.read("core.log");
    rig.stop();
    let played = Played::new(&rig.output());
    let h = 12e-3 * 48000.0; // 576 frames
    let e0 = delay_errors(&played, &split(&log, 0), clamp_of(&log));
    let e1 = delay_errors(&played, &split(&log, 1), clamp_of(&log));
    eprintln!("before the seek (generation 1, delta_prev 0): told - true mean {:+.3} max |.| {:.3} over {}", e0.mean, e0.max_abs, e0.n);
    eprintln!("after the seek (H = 12 ms = {h} frames): told - true mean {:+.3}, spread {:.3}..{:.3} over {}", e1.mean,
        e1.all.iter().cloned().fold(f64::MAX, f64::min), e1.all.iter().cloned().fold(f64::MIN, f64::max), e1.n);
    assert!(core.contains("settled at delta 12.000 ms"), "{core}");
    assert_eq!(e0.over_one_frame, 0);
    // after the landing the audio is H later than told, exactly, at every
    // sample; where true - H is under the plugin's floor (one period + 2 ms)
    // the floor is told instead
    let floor = floor_of(&log, 0);
    let mut at_floor = 0;
    let mut n1 = 0;
    for s in log.samples.iter().filter(|s| s.seg == 1) {
        let Some(g) = played.global_of_after(1, (s.written & 0xff_ffff) as u32, s.t1 as f64) else { continue };
        let reference = g as f64 - played.driver_at((s.t1 as f64 + s.t2 as f64) / 2.0);
        if s.delay == floor && reference - h < floor as f64 {
            at_floor += 1;
            continue;
        }
        // a delay call longer than a frame cannot judge one frame (common::delay_errors)
        let bracket = (s.t2 - s.t1) as f64 * 48000.0 / 1e9;
        if bracket > 1.0 {
            continue;
        }
        n1 += 1;
        let x = s.delay as f64 - reference;
        assert!((x + h).abs() < 1.0, "told - true {x}, want -{h} (delay call {bracket:.2} frames)");
    }
    eprintln!("after the seek: {n1} samples exactly H late, {at_floor} at the floor");
    assert!(n1 > 10);
    assert_eq!(at_floor, 0, "the first write after the seek is exact too");
    // the seek: no pre-seek frame after the first post-seek one, and how much of the tail played after the mark
    let (_, _, t_flush, _, _) = log.events.iter().find(|e| e.0 == "flush").cloned().unwrap();
    let first1 = played.runs.iter().find(|r| r.0 == 1).map(|r| r.2).unwrap();
    assert!(played.runs.iter().filter(|r| r.0 == 0).all(|r| r.2 + r.3 <= first1));
    let last0 = played.runs.iter().filter(|r| r.0 == 0).map(|r| r.2 + r.3 - 1).max().unwrap();
    let tail_ms = (played.time_of(last0).unwrap() - t_flush as f64) / 1e6;
    let last_idx = played.runs.iter().filter(|r| r.0 == 0).map(|r| r.1 + r.3 as u32).max().unwrap();
    let written0 = log.events.iter().find(|e| e.0 == "flush").unwrap().3;
    eprintln!(
        "seek: pre-seek audio after the flush mark {tail_ms:.2} ms; {} of {} pre-seek frames never played (the cut)",
        written0 - last_idx as u64,
        written0
    );
    // The boundary is the first transfer after the mark, and ioplug
    // transfers once avail reaches avail_min, one period (Kodi: rate / 20);
    // the core signals that room on its tick (2 ms); then the core's tick for
    // the latch (2 ms), the holder's (1 ms), the 1 ms rewind margin and the
    // FIFO (32 frames) until the cut holds.
    let period_ms = log.opens[0].3 as f64 / 48.0;
    let bound = period_ms + 2.0 + 2.0 + 1.0 + 1.0 + 32.0 / 48.0;
    eprintln!("seek tail bound {bound:.2} ms");
    assert!(tail_ms < bound, "{tail_ms} >= {bound}");
    assert!(written0 - last_idx as u64 > 48000 / 10, "most of the buffered tail was cut");
}

/// A seek after H has landed. The flush's cut takes the H
/// inserted before with the tail, so the next flush inserts the whole H
/// again: after the second seek the sound is H later than told, exactly, as
/// after the first (it was short by the old H, and clamped at the floor)
#[test]
fn a_second_seek_keeps_h_whole() {
    let Some(mut rig) = Rig::new("second_seek", &fakes(), CORE).rt() else { return };
    let page = rig.page.display().to_string();
    let (out, log) = rig.client(
        "c",
        &["--device", "yse", "--mode", "pcm", "--seconds", "5", "--page", &page, "--delta-ms", "12", "--settle-after", "0.3", "--script", "2.0:flush,3.5:flush"],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    rig.stop();
    let played = Played::new(&rig.output());
    let h = 12e-3 * 48000.0;
    let floor = floor_of(&log, 0);
    for seg in [1u32, 2] {
        let (mut n, mut at_floor) = (0, 0);
        for s in log.samples.iter().filter(|s| s.seg == seg) {
            let Some(g) = played.global_of_after(seg, (s.written & 0xff_ffff) as u32, s.t1 as f64) else { continue };
            let reference = g as f64 - played.driver_at((s.t1 as f64 + s.t2 as f64) / 2.0);
            if (s.t2 - s.t1) as f64 * 48000.0 / 1e9 > 1.0 {
                continue;
            }
            if s.delay == floor && reference - h < floor as f64 {
                at_floor += 1;
                continue;
            }
            n += 1;
            let x = s.delay as f64 - reference;
            assert!((x + h).abs() < 1.0, "seek {seg}: told - true {x}, want -{h}");
        }
        eprintln!("after seek {seg}: {n} samples exactly H late, {at_floor} at the floor");
        assert!(n > 10);
        assert_eq!(at_floor, 0);
    }
}

/// A page generation without a flush (a LAND latch, no cut) in the display mode H was taken
/// for keeps H: the δ learned since (12 ms, the stream landed with none) goes in at the next
/// cut or stream, never as silence inside the programme (the rule since 11-30; before, the
/// LAND inserted the 576 frames). Every sample after it is told exactly, with the H in
/// effect (0), and nothing is inserted
#[test]
fn a_land_latch_is_told_once_applied() {
    let Some(mut rig) = Rig::new("land_latch", &fakes(), CORE).rt() else { return };
    let page = rig.page.display().to_string();
    let (out, log) = rig.client(
        "c",
        &["--device", "yse", "--mode", "pcm", "--seconds", "4", "--page", &page, "--delta-ms", "12", "--settle-after", "0.3", "--script", "2.0:gen"],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let core = rig.read("core.log");
    rig.stop();
    assert!(core.contains("settled at delta 12.000 ms"), "{core}");
    // nothing inserted while it plays (each status line until the stream ends; its close's cut
    // may take the learned H then, after the last frame, outside the programme)
    let playing: Vec<&str> = core.lines().filter(|l| l.contains("stream 0: rd ")).collect();
    assert!(playing.len() >= 2 && playing.iter().all(|l| l.contains("inserted_frames: 0,")), "the LAND inserted the learned delta: {core}");
    let played = Played::new(&rig.output());
    // the H in effect: the first landing's, before anything was learned
    let h = 0.0;
    let t_gen = log.events.iter().find(|e| e.0 == "gen").map(|e| e.2).unwrap() as f64;
    let (mut n, mut worst) = (0, 0.0f64);
    for s in log.samples.iter().filter(|s| s.seg == 0 && s.t1 as f64 > t_gen) {
        let Some(g) = played.global_of_after(0, (s.written & 0xff_ffff) as u32, s.t1 as f64) else { continue };
        if (s.t2 - s.t1) as f64 * 48000.0 / 1e9 > 1.0 {
            continue;
        }
        let reference = g as f64 - played.driver_at((s.t1 as f64 + s.t2 as f64) / 2.0);
        let x = s.delay as f64 - reference;
        worst = worst.max((x + h).abs());
        n += 1;
    }
    eprintln!("after the LAND latch: {n} samples, worst |told - true + H| {worst:.3} frames");
    assert!(n > 10);
    assert!(worst < 1.0, "{worst}");
}

/// told - true for every exact sample of a client segment (H-late check)
fn h_late(played: &Played, log: &ClientLog, seg: u32, h: f64) -> (usize, f64) {
    let (mut n, mut worst) = (0, 0.0f64);
    for s in log.samples.iter().filter(|s| s.seg == seg) {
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

/// δ_prev is the engine's, per display mode. A player that
/// reopens the device (a new stream) lands H at its first generation, and so
/// does one after a core restart (δ_prev kept in the holder's session)
#[test]
fn a_reopen_and_a_core_restart_keep_delta_prev() {
    let Some(mut rig) = Rig::new("delta_prev", &fakes(), CORE).rt() else { return };
    let page = rig.page.display().to_string();
    let args = |secs: &'static str, seg: &'static str| {
        ["--device", "yse", "--mode", "pcm", "--seconds", secs, "--page", &page, "--delta-ms", "12", "--settle-after", "0.3", "--seg", seg].map(String::from)
    };
    let run = |rig: &Rig, tag: &str, secs: &'static str, seg: &'static str| {
        let a = args(secs, seg);
        let a: Vec<&str> = a.iter().map(|s| s.as_str()).collect();
        let (out, log) = rig.client(tag, &a);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        log
    };
    let _first = run(&rig, "a", "2.5", "0");
    assert!(rig.read("core.log").contains("settled at delta 12.000 ms"), "{}", rig.read("core.log"));
    let reopened = run(&rig, "b", "1.5", "1");
    rig.reap_core();
    rig.start_core();
    let restarted = run(&rig, "c", "1.5", "2");
    let core = rig.read("core.log");
    rig.stop();
    assert!(core.contains("delta_prev from the session"), "{core}");
    let played = Played::new(&rig.output());
    let h = 12e-3 * 48000.0;
    for (what, log, seg) in [("reopened", &reopened, 1), ("after a core restart", &restarted, 2)] {
        let (n, worst) = h_late(&played, log, seg, h);
        eprintln!("{what}: {n} samples, worst |told - true + H| {worst:.3} frames");
        assert!(n > 10);
        assert!(worst < 1.0, "{what}: {worst}");
    }
}

/// Frames skipped by snd_pcm_forward, then the first write
/// after a flush mark. wpos covers the skipped frames before the flush latch
/// goes in at that point, so the write does not wait out the cut's 5 s bound
#[test]
fn a_flush_right_after_a_forward_does_not_stall_the_write() {
    let Some(mut rig) = Rig::new("forward_flush", &fakes(), CORE).rt() else { return };
    let page = rig.page.display().to_string();
    let (out, log) = rig.client("c", &["--device", "yse", "--mode", "pcm", "--seconds", "3", "--page", &page, "--script", "1.5:fwd:480,1.5:flush"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    rig.stop();
    let stall = log.samples.windows(2).map(|w| (w[1].t1 - w[0].t2) as f64 / 1e6).fold(0.0, f64::max);
    eprintln!("forward then flush: longest client stall {stall:.1} ms");
    assert!(stall < 200.0, "{stall}");
    assert!(log.samples.iter().any(|s| s.seg == 1), "the stream went on after the flush");
}

/// the pump's insertions and drops while stream 0 played: its last stats line
/// before it went (the close's prepare lands H for a generation that has no
/// audible sample, and its line, "gone", counts that)
fn stats_of(core: &str) -> (u64, u64) {
    let line = core.lines().rfind(|l| l.contains("stream 0:") && l.contains("Stats {")).unwrap_or("");
    let num = |k: &str| line.split(k).nth(1).and_then(|r| r.split(|c: char| !c.is_ascii_digit()).find(|x| !x.is_empty())).and_then(|x| x.parse().ok()).unwrap_or(0);
    (num("inserted_frames: "), num("dropped_frames: "))
}

/// A seamless clip join (a Blu-ray's next clip): the
/// player's clock and the picture's PTS jump together, no generation. Nothing
/// lands again, nothing is inserted or dropped, the told delay stays exact
#[test]
fn a_seamless_clip_join_moves_nothing() {
    let Some(mut rig) = Rig::new("clip_join", &fakes(), CORE).rt() else { return };
    let page = rig.page.display().to_string();
    let (out, log) = rig.client(
        "c",
        &["--device", "yse", "--mode", "pcm", "--seconds", "4", "--page", &page, "--delta-ms", "12", "--settle-after", "0.3", "--script", "2.0:join:5000000,3.0:join:-1200000"],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let core = rig.read("core.log");
    rig.stop();
    let played = Played::new(&rig.output());
    let e = delay_errors(&played, &log, clamp_of(&log));
    eprintln!("clip join: {} samples, |error| max {:.3} frames; insertions and drops {:?}", e.n, e.max_abs, stats_of(&core));
    assert_eq!(e.over_one_frame, 0, "{:?}", e.worst);
    assert_eq!(stats_of(&core), (0, 0), "nothing inserted or dropped");
    assert!(!core.contains("stepped"), "{core}");
}

/// Audio only (no picture, no page): a pause (Kodi's silence)
/// and the resume; the told delay is exact throughout, nothing to land
#[test]
fn an_audio_only_pause_and_resume_stay_exact() {
    let Some(mut rig) = Rig::new("audio_pause", &fakes(), CORE).rt() else { return };
    let (out, log) = rig.client("c", &["--device", "yse", "--mode", "pcm", "--seconds", "3", "--script", "1.0:pausez:700"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let core = rig.read("core.log");
    rig.stop();
    let played = Played::new(&rig.output());
    let e = delay_errors(&played, &log, clamp_of(&log));
    eprintln!("audio-only pause: {} samples, |error| max {:.3} frames; insertions and drops {:?}", e.n, e.max_abs, stats_of(&core));
    assert!(e.n > 30);
    assert_eq!(e.over_one_frame, 0, "{:?}", e.worst);
    assert_eq!(stats_of(&core), (0, 0));
    // the pause is Kodi's silence, untagged: what the checker counts missing is
    // exactly it (whole chunks of a period), nothing plays twice
    let (lost, dup) = content_holes(&played);
    let pause = log.events.iter().find(|e| e.0 == "pausez").map(|_| 700 * 48).unwrap();
    eprintln!("audio-only pause: tagged content missing {lost} (the pause {pause}), twice {dup}");
    assert_eq!(dup, 0);
    assert!(lost >= pause && lost < pause + 2400, "{lost}");
}

/// A join whose audio did not match its picture: the
/// picture's residual steps (12 -> 30 ms) with no generation. It is said in
/// the log with what the trim will take; nothing is inserted or dropped
/// while audible, and the told delay stays exact
#[test]
fn a_join_that_does_not_match_is_reported_and_left_to_the_trim() {
    let Some(mut rig) = Rig::new("bad_join", &fakes(), CORE).rt() else { return };
    let page = rig.page.display().to_string();
    let (out, log) = rig.client(
        "c",
        &["--device", "yse", "--mode", "pcm", "--seconds", "4", "--page", &page, "--delta-ms", "12", "--settle-after", "0.3", "--script", "2.5:delta:30"],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let core = rig.read("core.log");
    rig.stop();
    let line = core.lines().find(|l| l.contains("residual stepped")).unwrap_or_else(|| panic!("not reported: {core}"));
    eprintln!("bad join: {line}");
    assert!(line.contains("+18.0 ms"), "{line}");
    let played = Played::new(&rig.output());
    let e = delay_errors(&played, &log, clamp_of(&log));
    assert_eq!(e.over_one_frame, 0, "{:?}", e.worst);
    assert_eq!(stats_of(&core), (0, 0), "nothing inserted or dropped while audible");
}

/// On the box (slot 3, 2D on an MVC film): δ_prev -41.9 ms, a seek; the
/// stream counted 4026 dropped frames in one generation, twice H, over two
/// latches. Kodi moved the page's generation, then flushed: the LAND drops H
/// from the pre-seek tail, the flush cuts that tail and lands the whole H
/// on what follows. The counter says 2 H; the sound is H once. Here (the
/// rig counts 1152 = 2 H for the LAND then the flush, 576 the other way):
/// in either order every sample after them is H earlier than told, exactly.
#[test]
fn a_land_and_a_flush_together_land_h_once() {
    for (tag, script) in [("land_flush", "2.0:gen,2.02:flush"), ("flush_land", "2.0:flush,2.6:gen")] {
        flush_and_land(tag, script);
    }
}

fn flush_and_land(tag: &str, script: &str) {
    let Some(mut rig) = Rig::new(tag, &fakes(), CORE).rt() else { return };
    let page = rig.page.display().to_string();
    let (out, log) = rig.client(
        "c",
        &["--device", "yse", "--mode", "pcm", "--seconds", "5", "--page", &page, "--delta-ms", "-12", "--settle-after", "0.3", "--script", script],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let core = rig.read("core.log");
    rig.stop();
    let h = -12e-3 * 48000.0; // -576 frames: dropped
    assert!(core.contains("settled at delta -12.000 ms"), "{core}");
    let played = Played::new(&rig.output());
    let mut n = 0;
    let mut worst = 0f64;
    for s in log.samples.iter().filter(|s| s.seg == 1) {
        let Some(g) = played.global_of_after(1, (s.written & 0xff_ffff) as u32, s.t1 as f64) else { continue };
        if (s.t2 - s.t1) as f64 * 48000.0 / 1e9 > 1.0 {
            continue;
        }
        let reference = g as f64 - played.driver_at((s.t1 as f64 + s.t2 as f64) / 2.0);
        let x = s.delay as f64 - reference + h;
        n += 1;
        if x.abs() > worst.abs() {
            worst = x;
        }
    }
    eprintln!("{tag}: {n} samples after the seek, told - true - H: worst {worst:.2} frames");
    assert!(n > 10);
    assert!(worst.abs() < 1.0, "{tag}: H off by {worst} frames");
}

/// On the box (7.1 PCM): a seek landed on δ_prev -0.4 ms and settled at
/// -0.9 ms; Kodi's pause moved the page's generation, and its resume moved it
/// again. Those LANDs in the same display mode keep H (until 11-30 they moved
/// it by the difference, 24 frames dropped; a LAND mid-play put that into the
/// programme): every sample after the resume is the H in effect earlier than
/// told, exactly, as every one before the pause is
#[test]
fn a_pause_and_resume_between_generations_keep_h_exact() {
    let Some(mut rig) = Rig::new("pause_land", &fakes(), CORE).rt() else { return };
    let page = rig.page.display().to_string();
    let (out, log) = rig.client(
        "c",
        &[
            "--device", "yse", "--mode", "pcm", "--seconds", "5.5", "--page", &page, "--delta-ms", "-0.4", "--settle-after", "0.3", "--script",
            "2.5:flush,2.5:delta:-0.9,4.2:gen,4.2:pausez:1000,4.21:gen",
        ],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let core = rig.read("core.log");
    rig.stop();
    assert!(core.contains("settled at delta -0.400 ms") && core.contains("settled at delta -0.900 ms"), "{core}");
    let played = Played::new(&rig.output());
    let gens: Vec<f64> = log.events.iter().filter(|e| e.0 == "gen").map(|e| e.2 as f64).collect();
    let t_flush = log.events.iter().find(|e| e.0 == "flush").map(|e| e.2 as f64).unwrap();
    let errs = |from: f64, to: f64, h: f64| {
        let (mut n, mut worst) = (0, 0.0f64);
        for s in log.samples.iter().filter(|s| s.seg == 1 && s.t1 as f64 > from && (s.t1 as f64) < to) {
            let Some(g) = played.global_of_after(1, (s.written & 0xff_ffff) as u32, s.t1 as f64) else { continue };
            if (s.t2 - s.t1) as f64 * 48000.0 / 1e9 > 1.0 {
                continue;
            }
            let x = s.delay as f64 - (g as f64 - played.driver_at((s.t1 as f64 + s.t2 as f64) / 2.0)) - h;
            if std::env::var_os("YSE_DUMP").is_some() {
                eprintln!("sample {:.1} ms after the flush: written {} told {} x {x:.2}", (s.t1 as f64 - t_flush) / 1e6, s.written, s.delay);
            }
            if x.abs() > worst.abs() {
                worst = x;
            }
            n += 1;
        }
        (n, worst)
    };
    // the flush landed with the δ learned before it (-0.4 ms); the -0.9 ms learned after it
    // changes no H at the pause and resume (LANDs in the same display mode: no insertion
    // inside the programme), the trim takes the residual
    let h_old = (-0.4e-3f64 * 48000.0).round();
    let (n0, w0) = errs(t_flush, gens[0], -h_old);
    let (n1, w1) = errs(gens[1], f64::MAX, -h_old);
    eprintln!("pause between generations: before it {n0} samples, told - true - H worst {w0:.2}; after the resume {n1}, worst {w1:.2} frames; {:?}", stats_of(&core));
    assert!(n0 > 10 && n1 > 10, "{n0} {n1}");
    assert!(w0.abs() < 1.0 && w1.abs() < 1.0, "{w0} {w1}");
}

/// On the box a resume moved the picture 20.7 ms against Kodi's clock (the
/// driver's picture start with it), and that generation's settled δ became
/// δ_prev: the next film landed 20.4 ms off. A generation without a flush in
/// the same display mode (a pause, a resume, trick play) is never learned; a
/// seek after it lands on what the last seek or start learned
#[test]
fn a_pause_or_resume_generation_is_not_learned() {
    let Some(mut rig) = Rig::new("resume_not_learned", &fakes(), CORE).rt() else { return };
    let page = rig.page.display().to_string();
    let (out, _log) = rig.client(
        "c",
        &[
            "--device", "yse", "--mode", "pcm", "--seconds", "6", "--page", &page, "--delta-ms", "12", "--settle-after", "0.3", "--script",
            // Kodi's pause as the page shows it: its clock stopped (a generation), the zeros it
            // writes, the clock again (a generation); the picture 30 ms elsewhere after it. A
            // pause modelled by generations alone, its clock never stopping, is a film's start
            // to the engine (its clock starting: learned)
            "2.5:stopz:300,2.5:delta:30,4.6:gen,4.6:flush",
        ],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let core = rig.read("core.log");
    rig.stop();
    // the resume's generation settles at 30 ms (the trim's residual), unlearned
    assert!(core.contains("settled at delta 30.000 ms"), "{core}");
    // the seek after it lands on the 12 ms the start learned
    let after: Vec<&str> = core.lines().filter(|l| l.contains("landed with delta_prev")).collect();
    let last = after.last().unwrap_or(&"");
    eprintln!("after the resume and a seek: {last}");
    assert!(last.contains("landed with delta_prev 12.000 ms"), "{last}");
    assert!(!core.contains("landed with delta_prev 30.000 ms"), "{core}");
}

/// On the box (build 18), 24p on a 59.94 Hz display: under 3:2 pulldown the
/// picture's δ is -16.3 and -8.3 ms frame by frame, and the engine landed but
/// never settled (it wanted every sample within 1 ms). It settles on the
/// cadence's mean, and a seek after it lands H at that mean: every delay told
/// after the seek is H later than what plays, exactly
#[test]
fn a_pulldown_cadence_settles_on_its_mean_and_the_seek_lands_it() {
    let Some(mut rig) = Rig::new("pulldown", &fakes(), CORE).rt() else { return };
    let page = rig.page.display().to_string();
    let (out, log) = rig.client(
        "c",
        &["--device", "yse", "--mode", "pcm", "--seconds", "5", "--page", &page, "--delta-ms", "-16.3", "--pulldown-ms", "8.0", "--settle-after", "0.3", "--script", "2.5:flush"],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let core = rig.read("core.log");
    rig.stop();
    let settled: Vec<&str> = core.lines().filter(|l| l.contains("settled at delta")).collect();
    eprintln!("pulldown: {:?}", settled.first());
    assert!(core.contains("settled at delta -12.300 ms"), "{core}");
    assert!(!core.contains("residual stepped"), "the cadence is no step: {core}");
    let played = Played::new(&rig.output());
    let x: Vec<f64> = pulldown_told_errors(&played, &log).into_iter().map(|e| e.1).collect();
    let n = x.len();
    let worst = x.iter().fold(0f64, |m, v| m.max(v.abs()));
    eprintln!("after the seek: {n} samples, |told - true + H| max {worst:.3} frames, {}", spread(&x));
    assert!(n > 10);
    // H is 590.4 frames and the engine places whole frames: the errors sit
    // around the fraction (measured: mean -0.33 to -0.43), and each sample
    // is within its own frame of reading (+-0.5) around that. One bound for
    // both read 1.009 on an idle laptop with nothing wrong
    let mean = x.iter().sum::<f64>() / n as f64;
    let frac = h_frames() - h_frames().round();
    assert!((mean - frac).abs() < 0.25, "the mean {mean} is not H's fraction {frac} placed to the whole frame");
    let spread_max = x.iter().fold(0f64, |m, v| m.max((v - mean).abs()));
    assert!(spread_max < 1.0, "{spread_max}");
    assert!(worst < 1.0 + frac.abs(), "{worst}");
}

/// the settled cadence mean the seek lands with, in frames at 48 kHz
fn h_frames() -> f64 {
    -12.3e-3 * 48000.0
}

/// told - true + H, frames, for every sample after the seek
fn pulldown_told_errors(played: &Played, log: &ClientLog) -> Vec<(u64, f64)> {
    let h = h_frames();
    let mut v = Vec::new();
    for s in log.samples.iter().filter(|s| s.seg == 1) {
        let Some(g) = played.global_of_after(1, (s.written & 0xff_ffff) as u32, s.t1 as f64) else { continue };
        if (s.t2 - s.t1) as f64 * 48000.0 / 1e9 > 1.0 {
            continue;
        }
        v.push((s.t1, s.delay as f64 - (g as f64 - played.driver_at((s.t1 as f64 + s.t2 as f64) / 2.0)) + h));
    }
    v
}

fn spread(x: &[f64]) -> String {
    let n = x.len().max(1) as f64;
    let mean = x.iter().sum::<f64>() / n;
    let (lo, hi) = x.iter().fold((f64::MAX, f64::MIN), |(a, b), &v| (a.min(v), b.max(v)));
    format!("mean {mean:+.3} min {lo:+.3} max {hi:+.3}")
}

/// a kept pulldown rig read again (YSE_RIG_DIR=<its dir> cargo test --test
/// landing reread -- --ignored)
#[test]
#[ignore]
fn reread_a_kept_pulldown_rig() {
    let Some(dir) = std::env::var_os("YSE_RIG_DIR") else { return };
    let dir = std::path::PathBuf::from(dir);
    let played = Played::new(&Instance::load(&dir, "yfake_a").into_iter().filter(|i| i.t_start > 0).collect::<Vec<_>>());
    let log = ClientLog::parse(&std::fs::read_to_string(dir.join("c.client")).unwrap_or_default());
    let e = pulldown_told_errors(&played, &log);
    let x: Vec<f64> = e.iter().map(|e| e.1).collect();
    let t0 = e.first().map_or(0, |e| e.0);
    let by: Vec<String> = e.iter().map(|(t, v)| format!("{:.0}:{v:+.2}", (t - t0) as f64 / 1e6)).collect();
    eprintln!("kept rig: {} samples, {}\n{}", x.len(), spread(&x), by.join(" "));
}

/// On the box (2.0 PCM, Kodi's sink kept open between films): the next
/// film's first write found the output run dry (-EPIPE), Kodi's recovery
/// prepared the stream (a GEN landing a negative δ_prev: frames to drop), and
/// Kodi's clock start moved the page's generation before the sink's next
/// packet, so that write pushed a LAND at frame 0. The engine never read the
/// new generation: its ring filled, Kodi's write never returned, and every
/// later film was silent. Here δ_prev is -12 ms: the next film plays from the
/// drop on, H exact.
#[test]
fn a_film_change_on_an_open_sink_plays_the_next_film() {
    let Some(mut rig) = Rig::new("film_change", &fakes(), CORE).rt() else { return };
    let page = rig.page.display().to_string();
    let (out, log) = rig.client(
        "c",
        &["--device", "yse", "--mode", "pcm", "--seconds", "4", "--page", &page, "--delta-ms", "-12", "--settle-after", "0.3", "--script", "2.0:filmchange:600"],
    );
    let core = rig.read("core.log");
    rig.stop();
    assert!(out.status.success(), "{}\n{core}", String::from_utf8_lossy(&out.stderr));
    assert!(core.contains("settled at delta -12.000 ms"), "{core}");
    assert_eq!(log.xruns.len(), 1, "the film change's underrun: {:?}", log.xruns);
    let t_x = log.xruns[0].0;
    let after: Vec<&DelaySample> = log.samples.iter().filter(|s| s.t1 > t_x).collect();
    let stall = after.windows(2).map(|w| (w[1].t1 - w[0].t2) as f64 / 1e6).fold(0.0, f64::max);
    let written = after.last().map_or(0, |s| s.written);
    eprintln!("after the film change: {} samples, {written} frames written, longest stall {stall:.1} ms", after.len());
    assert!(stall < 200.0, "{stall}");
    let played = Played::new(&rig.output());
    let h = -12e-3 * 48000.0; // -576 frames: dropped
    let (n, worst) = h_late(&played, &log, 1, h);
    eprintln!("the next film: {n} samples, worst |told - true + H| {worst:.3} frames");
    assert!(n > 10, "the next film played");
    assert!(worst < 1.0, "{worst}");
}

/// A core restarted after a timed start was answered does not answer that
/// start again: on the box (29d, 12:11) a restarted core said "timed start
/// 21" for the player's request of minutes before, as if it were new
#[test]
fn a_restarted_core_does_not_answer_a_start_already_answered() {
    let Some(mut rig) = Rig::new("start_reseen", &fakes(), CORE).rt() else { return };
    let page = rig.page.display().to_string();
    let start = rig.start_file().display().to_string();
    let (out, _log) = rig.client("c", &["--device", "yse", "--mode", "pcm", "--seconds", "2.5", "--page", &page, "--start-file", &start, "--script", "1.0:stopt:300"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let first = rig.read("core.log");
    let seq = first.lines().find_map(|l| l.split("timed start ").nth(1)?.split(':').next()?.trim().parse::<u32>().ok()).unwrap_or_else(|| panic!("no timed start: {first}"));
    rig.reap_core();
    rig.start_core();
    // the new core reads the page (every tick) and settles: a second is plenty
    std::thread::sleep(std::time::Duration::from_millis(1000));
    // core.log is appended to: only what the restarted core said
    let second = rig.read("core.log")[first.len()..].to_string();
    rig.stop();
    eprintln!("restarted core: {}", second.lines().filter(|l| l.contains("timed start")).collect::<Vec<_>>().join(" | "));
    assert!(second.contains(&format!("timed start {seq}: answered before this core started")), "the new core saw the old request as answered: {second}");
    assert!(!second.lines().any(|l| l.contains(&format!("timed start {seq}:")) && !l.contains("answered before")), "the old request answered again: {second}");
}

/// δ_prev kept across boots (`--delta-file`): a holder and a core started anew (a reboot)
/// land the first stream in that display mode with the δ learned before, its told delay exact
/// from its first samples (the box, 11-30: after the install's reboot a 4K HDR film's picture
/// 25.7 ms behind Kodi's clock, landed with δ_prev 0, the audio early until the trim walked it).
/// A file of another version is ignored, not trusted.
#[test]
fn delta_prev_is_kept_across_a_reboot_in_its_file() {
    let file = std::env::temp_dir().join(format!("yse-delta-prev-{}", std::process::id()));
    let _ = std::fs::remove_file(&file);
    let f = file.display().to_string();
    let core: Vec<&str> = [CORE, &["--delta-file", &f]].concat();
    let args = |page: &str, secs: &str, seg: &str| ["--device", "yse", "--mode", "pcm", "--seconds", secs, "--page", page, "--delta-ms", "25", "--settle-after", "0.3", "--seg", seg].map(String::from);
    let run = |rig: &Rig, tag: &str, secs: &str, seg: &str| {
        let page = rig.page.display().to_string();
        let a = args(&page, secs, seg);
        let a: Vec<&str> = a.iter().map(|s| s.as_str()).collect();
        let (out, log) = rig.client(tag, &a);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        log
    };
    // the first boot learns it
    {
        let Some(mut rig) = Rig::new("delta_file_1", &fakes(), &core).rt() else { return };
        let _ = run(&rig, "a", "2.5", "0");
        assert!(rig.read("core.log").contains("settled at delta 25.000 ms"), "{}", rig.read("core.log"));
        // its file is written by the log's thread: given a moment
        std::thread::sleep(std::time::Duration::from_millis(300));
        rig.stop();
    }
    let kept = std::fs::read_to_string(&file).expect("the δ_prev file");
    assert!(kept.starts_with("yse-delta-prev 1\n"), "{kept}");
    // the next boot lands with it
    let Some(mut rig) = Rig::new("delta_file_2", &fakes(), &core).rt() else { return };
    let log = run(&rig, "b", "1.5", "1");
    let text = rig.read("core.log");
    rig.stop();
    assert!(text.contains("δ_prev from"), "{text}");
    let played = Played::new(&rig.output());
    // its rig (and the one-rig-at-a-time guard it holds) gone before the next boot's
    drop(rig);
    let (n, worst) = h_late(&played, &log, 1, 25e-3 * 48000.0);
    eprintln!("after the reboot: {n} samples, worst |told - true + H| {worst:.3} frames");
    assert!(n > 10);
    // (failed twice by exactly H, 1200.4 frames, their rigs not kept: what it landed with said)
    let said: Vec<&str> = text.lines().filter(|l| l.contains("δ_prev") || l.contains("landed with") || l.contains("settled at")).collect();
    assert!(worst < 1.0, "{worst}: {said:#?}");
    // a file of another version: ignored
    std::fs::write(&file, "yse-delta-prev 0\n7 1e9\n").unwrap();
    let Some(mut rig) = Rig::new("delta_file_3", &fakes(), &core).rt() else { return };
    let _ = run(&rig, "c", "1.0", "2");
    let text = rig.read("core.log");
    rig.stop();
    assert!(text.contains("not a δ_prev file of this version: ignored"), "{text}");
    let _ = std::fs::remove_file(&file);
}
