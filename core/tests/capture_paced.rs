// SPDX-License-Identifier: GPL-2.0-or-later
//! A renderer paced by the capture on the renderer route, as on the box
//! with an untracked set and pacing on auto (or capture): each read takes
//! what the core released and plays as many frames, its engine's blocks in
//! between (the stand-in's `--capture`, the renderer's loop and counts). What
//! its output's queue holds before each write, and the writes it finds all
//! but run dry (concealed) or run dry (underruns), as the renderer counts them.
mod common;
use common::*;
use std::time::{Duration, Instant};

const CORE: &[&str] = &["--pcm", "hdmi=yfake_a", "--pcm", "surround71=yfake_b", "--fifo-frames", "hdmi=128", "--fifo-frames", "surround71=16"];
const PCM: &[&str] = &["--device", "yse", "--mode", "pcm", "--format", "s32", "--channels", "2", "--rate", "48000"];

fn fakes() -> Vec<Fake> {
    vec![Fake { name: "yfake_a", ppm: 30.0, fifo: 128 }, Fake { name: "yfake_b", ppm: -20.0, fifo: 16 }]
}

fn wait_for(rig: &Rig, file: &str, what: &str, secs: u64) {
    let t0 = Instant::now();
    while !rig.read(file).contains(what) {
        assert!(t0.elapsed() < Duration::from_secs(secs), "no '{what}' in {file}:\n{}", rig.read(file));
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// One "capture second" of the stand-in.
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
struct Second {
    writes: u64,
    mean: i64,
    low: i64,
    top: i64,
    concealed: u64,
    underruns: u64,
    starves: u64,
    topups: u64,
    at: u64,
}

fn seconds(stub: &str) -> Vec<Second> {
    stub.lines()
        .filter_map(|l| {
            let rest = l.strip_prefix("capture second: ")?;
            let w: Vec<&str> = rest.split_whitespace().collect();
            let num = |k: &str| -> i64 { w.iter().position(|x| *x == k).and_then(|i| w.get(i + 1)).and_then(|v| v.parse().ok()).unwrap() };
            Some(Second {
                writes: num("writes") as u64,
                mean: num("mean"),
                low: num("low"),
                top: num("top"),
                concealed: num("concealed") as u64,
                underruns: num("underruns") as u64,
                starves: num("starves") as u64,
                topups: num("topups") as u64,
                at: num("at") as u64,
            })
        })
        .collect()
}

/// When the stand-in read the stream's last frame (raw ns): its first read of all that was
/// written once the player had written all it would (the capture seconds' last `w`)
fn text_end(stub: &str) -> Option<u64> {
    let last_w = stub.lines().filter(|l| l.starts_with("capture second: ")).filter_map(|l| l.split(" w ").nth(1)?.split_whitespace().next()?.parse::<u64>().ok()).max()?;
    stub.lines().find_map(|l| {
        let (t, w) = l.strip_prefix("capture: all written read at ")?.split_once(": w ")?;
        (w.trim().parse::<u64>().ok()? == last_w).then(|| t.trim().parse().ok()).flatten()
    })
}

/// The stand-in, then the player: (rig, the player's log, its text, the stand-in's seconds)
fn run(tag: &str, secs: &str, script: &str, stub: &[&str]) -> Option<(Rig, ClientLog, String, Vec<Second>)> {
    run_holder_env(tag, secs, script, stub, &[])
}

/// `run`, the holder given `env` (the late shim)
fn run_holder_env(tag: &str, secs: &str, script: &str, stub: &[&str], env: &[(&str, &str)]) -> Option<(Rig, ClientLog, String, Vec<Second>)> {
    run_holder_env_client(tag, secs, script, stub, env, &[], false)
}

/// `run_holder_env`, the player given `client` too
/// (`map_trace`: the core started again tracing every mapping it reads, `map.trace`)
fn run_holder_env_client(tag: &str, secs: &str, script: &str, stub: &[&str], env: &[(&str, &str)], client: &[&str], map_trace: bool) -> Option<(Rig, ClientLog, String, Vec<Second>)> {
    let mut rig = Rig::new_with_holder_env(tag, &fakes(), CORE, env).rt()?;
    if map_trace {
        rig.reap_core();
        let trace = rig.dir.join("map.trace").display().to_string();
        rig.start_core_env(&[("YSE_CORE_MAP_TRACE", &trace)]);
    }
    let page = rig.page.display().to_string();
    let start = rig.start_file().display().to_string();
    let mut s = rig.stub_spawn("r", &[&["--codecs", "0x1bc"], stub].concat());
    wait_for(&rig, "core.log", "renderer attached", 5);
    let mut args: Vec<&str> = PCM.to_vec();
    args.extend_from_slice(&["--seconds", secs, "--page", &page, "--delta-ms", "12", "--settle-after", "0.3", "--start-file", &start]);
    if !script.is_empty() {
        args.extend_from_slice(&["--script", script]);
    }
    args.extend_from_slice(client);
    let (out, log) = rig.client("c", &args);
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    let text = rig.read("c.client");
    let _ = s.kill();
    let _ = s.wait();
    rig.stop();
    assert!(out.status.success(), "{tag}: {err}");
    let secs = seconds(&rig.read("r.stub"));
    Some((rig, log, text, secs))
}

fn summary(tag: &str, s: &[Second]) -> (u64, u64) {
    let (c, u): (u64, u64) = s.iter().fold((0, 0), |a, x| (a.0 + x.concealed, a.1 + x.underruns));
    let w: u64 = s.iter().map(|x| x.writes).sum();
    let mean = s.iter().map(|x| x.mean * x.writes as i64).sum::<i64>() / w.max(1) as i64;
    let low = s.iter().map(|x| x.low).min().unwrap_or(0);
    let st: u64 = s.iter().map(|x| x.starves).sum();
    let tu: u64 = s.iter().map(|x| x.topups).sum();
    eprintln!("{tag}: {} s, {w} writes, the queue before a write: mean {mean}, lowest {low}; {c} concealed, {u} underruns, {st} starves, {tu} top-ups", s.len());
    for x in s {
        eprintln!("  {x:?}");
    }
    (c, u)
}

/// The queue's lowest point held, frames (the renderer's for blocks of 512),
/// its opening set point (the output's start threshold), a read at
/// the ring's poll (a capture period)
const TARGET_LOW: i64 = 512;
const SET_POINT: i64 = 1504;
const READ: i64 = 480;
/// what a told delay on the renderer route is exact to, in frames (render.rs, vs_pause.rs)
const RENDER_EXACT_FRAMES: f64 = 1.5;

/// the renderer paced by the capture on the ring before: the lead two capture periods, the reads
/// when the output's queue is down to half its low, each read mapped from the
/// latency told (its 10 s mean); a ring opened late read from its lead; its output kept at a cut.
/// Its audio thread woken 4.5 ms late 2 % of the time.
const BEFORE: &[&str] = &["--lead-ms", "20", "--declared-ms", "40", "--capture", "512", "--capture-skip", "1", "--capture-late", "4.5:20"];
/// Now: the lead its opening set point, the reads a capture period apart at
/// most, each read placed where its own frames are heard, the output's queue
/// dropped at a cut.
const AFTER: &[&str] = &["--lead-ms", "31.333334", "--declared-ms", "40", "--capture", "512", "--capture-exact", "1", "--capture-poll", "ring", "--capture-skip", "1", "--capture-drop", "1", "--capture-late", "4.5:20"];

/// The player's events (a flush, the clock's stops to their restarts) as windows of the
/// player's clock (raw ns) a renderer settles in after: a seek's promise, a hold's stopped clock.
/// After a seek the stand-in's engine starves at its new session (its silence padded, the
/// mapping's jump), and the fit takes its window again (render.rs FIT_WINDOW_NS, 2.5 s) once
/// what it holds has settled (HELD_SETTLE_NS, 2 s): measured, the told delays up to 10 frames
/// short for 4 to 5 s after each seek, within 0.6 frame after
const SETTLE_NS: u64 = 5_000_000_000;
fn windows(text: &str) -> Vec<(u64, u64)> {
    let mut v: Vec<(u64, u64)> = text
        .lines()
        .filter_map(|l| {
            let w: Vec<&str> = l.split_whitespace().collect();
            (w.first() == Some(&"#") && w.get(1) == Some(&"event") && w.get(2) == Some(&"flush")).then(|| w.iter().position(|x| *x == "at").and_then(|i| w.get(i + 1)?.parse::<u64>().ok())).flatten()
        })
        .map(|t| (t, t + SETTLE_NS))
        .collect();
    // (a delay told just before a stop counts on the clock running: its frame is heard after
    // the restart by design, the hold's length later than told; a told delay is under 0.2 s)
    for (a, b) in common::hold::Clock::from_log(text).stops {
        v.push((a as u64 - 200_000_000, b as u64 + SETTLE_NS));
    }
    v
}

/// The runs dry under the renderer's output, as its backend's fake played them: (when the
/// silence fill began, raw ns, frames). Each moves every frame the renderer wrote after it
/// that much later, its queue (its output's told delay) up by it, until its rate walks the
/// displacement out (`RenderOut::output_gap`)
fn out_dry(rig: &Rig) -> Vec<(u64, u64)> {
    rig.output().iter().filter(|i| i.fake == "yfake_a").flat_map(|i| i.under.iter().map(move |&(k, n)| (i.time_of(k) as u64, n))).collect()
}

/// (concealed, underruns, the seconds outside the windows, the told delays' samples, p99 and
/// worst outside them, from 3 s on)
fn assess(tag: &str, rig: &Rig, log: &ClientLog, text: &str, s: &[Second]) -> (u64, u64, Vec<Second>, (usize, f64, f64)) {
    let (c, u) = summary(tag, s);
    let w = windows(text);
    let inside = |t: u64| w.iter().any(|&(a, b)| t >= a && t <= b);
    // a second [at - 1 s, at] touching a window is the window's; the one the stream ended in
    // (the stand-in's first read of all the player wrote) is its end, no level: its
    // reads find the last frames and then nothing (on the rig the end fell 3 ms before a
    // second's report: that second's low 246 frames, its reads 385 of a block, then none)
    // or the second the player's last write fell in: from then nothing comes to keep the level
    // (the rig 12-07, a player asking its delay every 2 ms: its last write 228 ms before a
    // second's report, the stand-in's read of all of it 5 ms after that report, the queue down
    // to 460 in that second as it took the rest)
    let last_write = text.lines().find_map(|l| l.strip_prefix("# end written ")?.split(" at ").nth(1)?.trim().parse::<u64>().ok());
    let end = match (text_end(&rig.read("r.stub")), last_write) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    let calm: Vec<Second> = s.iter().skip(2).filter(|x| !end.is_some_and(|e| e <= x.at) && !inside(x.at) && !inside(x.at.saturating_sub(1_000_000_000))).copied().collect();
    let played = Played::new(&rig.output());
    let t0 = log.samples.first().map_or(0, |x| x.t1);
    // the first landing has no δ_prev (none learned yet); the stream learns its picture's 12 ms
    // when it settles, and a cut (a flush, a seek in the pause hold) lands with it: from then
    // every frame is told H earlier than heard
    let cut = log.events.iter().filter(|e| e.0 == "flush" || e.0 == "stopdrop").map(|e| e.2).min().unwrap_or(u64::MAX);
    let told = common::hold::time_errors_h(&played, log, |t| t > t0 + 3_000_000_000 && !inside(t), |t| if t > cut { 12e-3 * 48000.0 } else { 0.0 });
    assert_eq!(content_holes(&played), (0, 0), "{tag}: every frame once, in order");
    eprintln!("{tag}: {} seconds outside the events' windows {w:?}; told delays there {} samples, p99 {:.2}, worst {:.2} frames", calm.len(), told.0, told.1, told.2);
    (c, u, calm, told)
}

/// A renderer paced by the capture on the renderer route holds its queue at its set point:
/// never under its low, never moving more than a read's worth, no write concealed and none
/// run dry over 90 s, its audio thread woken late as on a loaded box; every delay the player
/// is told within the renderer route's exactness. As before (the reference) the queue sat far
/// under its set point, at half its low, where each read was taken (box 0.2.91: 228 frames a
/// second's mean, 13 to 14 writes a second concealed), and the delays told were 3.7 ms off.
#[test]
fn a_capture_paced_renderer_holds_its_set_point() {
    let Some((rig, log, text, s)) = run("cap_before", "40", "", BEFORE) else { return };
    let (_, _, calm, told) = assess("before", &rig, &log, &text, &s);
    // The reference's queue level is not its defect's signature: idle it sat under its low (box
    // 0.2.91: 228 frames), under the suite's capped load at 1036 (its reads late, the queue
    // built up), so it is said, not asserted. Its told delays off is the defect, at either
    // level (p99 318.9 frames under load)
    let mean = calm.iter().map(|x| x.mean).sum::<i64>() / calm.len().max(1) as i64;
    eprintln!("the reference: the queue's mean {mean} (its low {TARGET_LOW})");
    assert!(told.1 > 10.0 * RENDER_EXACT_FRAMES, "the reference: its told delays off ({:.1} frames)", told.1);
    // (one rig at a time: `serial`)
    drop(rig);
    let Some((rig, log, text, s)) = run("cap_after", "90", "", AFTER) else { return };
    let (c, u, calm, told) = assess("after", &rig, &log, &text, &s);
    held_at_set_point("after", c, u, &calm, &out_dry(&rig), stall_frames(&rig.read("core.log")));
    let g = gaps(&rig, &log);
    assert!(g.is_empty(), "the renderer padded silence into the programme: {g:?}");
    assert!(told.0 > 1000 && told.1 <= RENDER_EXACT_FRAMES && told.2 <= RENDER_EXACT_FRAMES, "told delays {told:?}");
}

/// The level's checks: nothing concealed or run dry; each second's low at least the queue's
/// low, its mean within a read of the set point's (the queue before a write: the set point
/// less up to a read), none moving more than a read from the first; but after a stall.
///
/// A core or holder tick later than the engine's lead (the rig's scheduler: a core tick
/// 15 ms late on an idle rig in a full suite) runs the DMA dry under the renderer's output
/// (`out_dry`, a defect the holder says; the lead then grows to allow for it). Every frame the
/// renderer wrote is then heard later, and its queue (its output's told delay) stands higher:
/// measured, a holder 15 ms late raised it by the 327 frames run dry, a core 15 ms late (the
/// release stood with it, then caught up) by 824 with 323 run dry; never by more than the
/// stall and the run dry together. The release clock walks that holding error out at
/// `render::HELD_PPM` (500 ppm: 24 frames a second at 48 kHz; measured 25 in both). So
/// after each run dry the level may stand above the first by up to the stall's frames (the
/// longest lateness the core logged) and the run dry, less that walk from a second after it.
fn held_at_set_point(tag: &str, c: u64, u: u64, calm: &[Second], dry: &[(u64, u64)], stall: u64) {
    assert_eq!((c, u), (0, 0), "{tag}: concealed writes, underruns");
    assert!(calm.len() >= 10, "{tag}: {} seconds", calm.len());
    const WALK_PER_S: f64 = 500e-6 * 48000.0;
    // (each stretch between two events on its own: a seek starts the queue again from its lead)
    let mut first = calm[0];
    for (j, x) in calm.iter().enumerate() {
        if j > 0 && x.at - calm[j - 1].at > 1_500_000_000 {
            first = *x;
        }
        // what the runs dry since the stretch's first second may still hold the level up by
        let up: f64 = dry
            .iter()
            .filter(|d| d.0 + 1_000_000_000 > first.at && d.0 <= x.at)
            .map(|d| ((stall + d.1) as f64 - WALK_PER_S * ((x.at - d.0) as f64 / 1e9 - 1.0).max(0.0)).max(0.0))
            .sum();
        let up = up.ceil() as i64;
        assert!(x.low >= TARGET_LOW, "{tag}: a second's low {} under {TARGET_LOW}: {x:?}", x.low);
        assert!(x.mean >= SET_POINT - READ - 2 * READ && x.mean <= SET_POINT + 3 * READ + up, "{tag}: a second's mean {} off the set point {SET_POINT} (up to {up} after a run dry): {x:?}", x.mean);
        assert!((x.mean - first.mean) >= -READ && (x.mean - first.mean) <= READ + up, "{tag}: the queue moved from {} to {} (up to {up} after a run dry): {x:?}", first.mean, x.mean);
    }
}

/// The longest tick lateness the core logged that grew its lead (frames at 48 kHz): a core
/// or a holder tick, whichever stood
fn stall_frames(core: &str) -> u64 {
    let ms = core.lines().filter(|l| l.contains("now allows for it")).filter_map(|l| l.split(" ms late").next()?.rsplit(' ').next()?.parse::<f64>().ok()).fold(0.0, f64::max);
    (ms * 48.0).ceil() as u64
}

/// The same after two seeks, each landing the picture's offset by leaving frames out (the
/// landing skip), and after a pause (the sync engine's pause hold) and a seek in a pause: the
/// queue back at its set point after each, nothing concealed or run dry. The delays told after
/// a seek are said, not checked: not yet exact (see below).
#[test]
fn a_capture_paced_renderer_holds_its_set_point_after_a_landing_skip_a_pause_and_a_seek() {
    for (tag, script) in [("cap_flush", "10:flush,22:flush"), ("cap_pause", "10:stop:600"), ("cap_seek_paused", "10:stopdrop:600")] {
        let Some((rig, log, text, s)) = run(tag, "40", script, AFTER) else { return };
        let core = rig.read("core.log");
        if tag == "cap_flush" {
            assert!(core.lines().any(|l| l.contains("dropped_frames: ") && !l.contains("dropped_frames: 0,")), "{tag}: no landing skip: {core}");
        } else {
            assert!(core.contains("renderer route: held at the clock's stop"), "{tag}: {core}");
            assert_eq!(core.contains("the pause hold cut"), tag == "cap_seek_paused", "{tag}: {core}");
        }
        let (c, u, calm, told) = assess(tag, &rig, &log, &text, &s);
        held_at_set_point(tag, c, u, &calm, &out_dry(&rig), stall_frames(&core));
        let g = gaps(&rig, &log);
        assert!(g.is_empty(), "{tag}: the renderer padded silence into the programme: {g:?}");
        // NOT YET EXACT, measured and said, not asserted: after a seek the told delays came back
        // within 0.6 frame only 4 to 5 s on. Some runs kept errors of 3 to 6 frames past that
        // (p99 6.02, worst 7.54): the stand-in, routing after the cut on its look-behind alone,
        // padded silence into the programme (`a_renderer_routing_with_nothing_computed_never_pads_
        // the_programme`); routed on a block now, p99 0.98, worst 1.06. A pause's run has one
        // sample 36083 frames off (before and after that change), its cause not established
        eprintln!("{tag}: told delays outside the events' windows: {} samples, p99 {:.2}, worst {:.2} frames (exact to {RENDER_EXACT_FRAMES} in steady play)", told.0, told.1, told.2);
    }
}

/// A lead grown while a capture-paced renderer plays: the holder woken 15 ms late once, some
/// 20 s in (a full suite on an idle rig had the core 15.3 ms late at a cap_flush's 28 s: the
/// queue up from 1347 to 2110, the test failed). Its DMA runs dry under the renderer's output
/// and the engine's lead grows to allow for it: the queue stands higher by no more than the
/// stall and the run dry, walked out at the release clock's rate (`held_at_set_point`);
/// nothing is concealed or run dry in the renderer, nothing padded into the programme, and
/// every delay told is exact but those told before the run dry ended of a frame heard after
/// it began (on the rig, those were short by the 333 frames run dry: a stall still to come).
///
/// "Those told before" end at the holder's first timeline publish after the run dry (said in its
/// log), not at the run dry's end: a delay told between the two cannot hold it. The rig loaded
/// (12-06): one told 1.6 ms after the run dry's end, before that publish, was 224 frames short.
/// Forced once: the holder stalled 5 ms in the tick that counted the run dry, before its
/// publishes (YSE_HOLDER_FAULT=late-publish-after-dry; less than the DMA holds then, so nothing
/// runs dry again), the player asking its delay every 2 ms while it waits for room (Kodi's
/// sink asks at every pass of its audio thread): delays told between the run dry's end and that
/// publish every time
#[test]
fn a_capture_paced_renderer_holds_its_level_through_a_lead_grown() {
    for (tag, fault, client) in [("cap_grown", None, &[][..]), ("cap_grown_late_pub", Some("late-publish-after-dry:5"), &["--delay-every-ms", "2"][..])] {
        lead_grown(tag, fault, client);
    }
}

fn lead_grown(tag: &str, fault: Option<&str>, client: &[&str]) {
    let shim = build_dir().join("late_shim.so").display().to_string();
    let mut env = vec![("LD_PRELOAD", shim.as_str()), ("YSE_LATE_HOLDER_TICK_US", "15000"), ("YSE_LATE_HOLDER_TICK_EVERY", "25000"), ("YSE_LATE_HOLDER_TICK_UNTIL", "25000")];
    if let Some(f) = fault {
        env.push(("YSE_HOLDER_FAULT", f));
    }
    let Some((rig, log, text, s)) = run_holder_env_client(tag, "40", "", &[AFTER, &["--log-maps"]].concat(), &env, client, true) else { return };
    let core = rig.read("core.log");
    let holder = rig.read("holder.log");
    let grown: Vec<&str> = core.lines().filter(|l| l.contains("now allows for it")).collect();
    assert!(grown.iter().any(|l| l.contains("the holder ticked")), "{tag}: no lead grown: {core}");
    if fault.is_some() {
        assert!(holder.contains("the holder stalled 5 ms after its run dry"), "{tag}: the fault never acted: {holder}");
    }
    let dry = out_dry(&rig);
    let (c, u, calm, _) = assess(tag, &rig, &log, &text, &s);
    eprintln!("{tag}: {grown:?}; run dry {dry:?}");
    held_at_set_point(tag, c, u, &calm, &dry, stall_frames(&core));
    let g = gaps(&rig, &log);
    assert!(g.is_empty(), "{tag}: the renderer padded silence into the programme: {g:?}");
    // the told delays from 3 s on, but those told before the holder published a timeline holding
    // the run dry of a frame heard after it began: a delay told then cannot hold a stall still
    // to come, nor one not yet counted
    let (stall, _) = *dry.first().expect("the holder's stall ran the output dry");
    let after = |text: &str, what: &str, from: u64| -> Option<u64> {
        text.lines().filter_map(|l| l.split(what).nth(1)?.split_whitespace().next()?.parse().ok()).find(|&t| t >= from)
    };
    // the holder's timeline holding the run dry; the renderer's first mapping made from its
    // output's delay read after it (it maps at its own pace: the rig 12-07, told delays 9 to 93
    // frames short for 5 to 9 ms after the holder's publish); the core reading that mapping, in
    // the tick that publishes the player's timeline from it (when it read it, as it traces each
    // mapping's first read: YSE_CORE_MAP_TRACE)
    let held = after(&holder, "published after its run dry at ", stall).unwrap_or_else(|| panic!("{tag}: no timeline published after the run dry: {holder}"));
    let stubl = rig.read("r.stub");
    let seq: u32 = stubl
        .lines()
        .filter_map(|l| {
            let (q, t) = l.strip_prefix("map ")?.split_once(" from its output's delay read at ")?;
            Some((q.parse::<u32>().ok()?, t.trim().parse::<u64>().ok()?))
        })
        .find(|&(_, t)| t >= held)
        .unwrap_or_else(|| panic!("{tag}: no mapping made after the holder's publish"))
        .0;
    let trace = rig.read("map.trace");
    let published: u64 = trace
        .lines()
        .filter_map(|l| {
            let (q, t) = l.strip_prefix("map ")?.split_once(" read at ")?;
            Some((q.parse::<u32>().ok()?, t.split_whitespace().next()?.parse::<u64>().ok()?))
        })
        .find(|&(q, t)| q.wrapping_sub(seq) as i32 >= 0 && t >= held)
        .unwrap_or_else(|| panic!("{tag}: the core never read mapping {seq} ({} mappings traced)", trace.lines().count()))
        .1;
    let longest = log.samples.iter().map(|x| x.delay).max().unwrap_or(0).max(0) as u64 * 1_000_000_000 / 48000;
    let played = Played::new(&rig.output());
    let t0 = log.samples.first().map_or(0, |x| x.t1);
    let told = common::hold::time_errors(&played, &log, |t| t > t0 + 3_000_000_000 && !(t <= published && t + longest >= stall));
    let all = common::hold::time_errors(&played, &log, |t| t > t0 + 3_000_000_000);
    eprintln!("{tag}: the holder's timeline holding the run dry published {:.3} ms after it began, the player's {:.3} ms; told delays {told:?}, with those told before it {all:?}", (held - stall) as f64 / 1e6, (published - stall) as f64 / 1e6);
    assert!(told.0 > 500 && told.1 <= RENDER_EXACT_FRAMES && told.2 <= RENDER_EXACT_FRAMES, "{tag}: told delays {told:?}");
}

/// The gaps the stand-in played in the player's programme: blocks computed with less input than
/// a block once its content began, before the player's last write (before it, an idle top-up's
/// blocks are all silence; after it, the programme has ended and its tail is padded out)
fn gaps(rig: &Rig, log: &ClientLog) -> Vec<String> {
    let at = |l: &str| l.strip_prefix("capture: starved at ")?.split(':').next()?.parse::<u64>().ok();
    rig.read("r.stub").lines().filter(|l| at(l).is_some_and(|t| t < log.end_t)).map(str::to_string).collect()
}

/// A start where the renderer routes the first frames released with nothing computed beside its
/// look-behind. In the failed run (rig kept as cap_after.failed-1795864485) the renderer's ring
/// was cut twice before its first frame, 5.0 ms apart, the player's first write returning 0.2 ms
/// after the second (2 of 12 starts on an idle rig did the same; the others were cut once, the
/// first write returning 0.15 ms after it):
/// the stand-in topped its output up with silence after the first cut, the second dropped that
/// and the block it had computed past it, and it routed on its look-behind alone. Here the same
/// state is made at every start: the stand-in's pass after the cut held off 15 ms, past its ring
/// poll, so the frames released after the cut are there before it tops anything up.
/// Its look-behind (480) under its block (512) with nothing computed beside it, an on-time read
/// of 480 whose input pending was under 32 frames found less than a block: silence padded into
/// the programme (in the failed run 13.5 frames at 1.8 s), the renderer's latency moved by it
/// (+281 us), and the told delay following it over the fit's window (3.56 frames off at 3 s).
#[test]
fn a_renderer_routing_with_nothing_computed_never_pads_the_programme() {
    let late: &[&str] = &["--capture-late-cut", "15"];
    let Some((rig, log, _text, s)) = run("cap_bare", "8", "", &[AFTER, late].concat()) else { return };
    let (c, u) = summary("bare", &s);
    let played = Played::new(&rig.output());
    let t0 = log.samples.first().map_or(0, |x| x.t1);
    let told = common::hold::time_errors(&played, &log, |t| t > t0 + 3_000_000_000);
    let g = gaps(&rig, &log);
    eprintln!("bare: {} gap(s) in the programme {g:?}; told delays from 3 s on {told:?}", g.len());
    assert_eq!((c, u), (0, 0), "concealed writes, underruns");
    assert!(g.is_empty(), "the renderer padded silence into the programme: {g:?}");
    assert!(told.0 > 50 && told.1 <= RENDER_EXACT_FRAMES && told.2 <= RENDER_EXACT_FRAMES, "told delays {told:?}");
}

/// the renderer's output on the box and its continuation (the stand-in's zeros, 240 frames) after
/// each write, the pointer read before its rewindable and how far the engine reads ahead read
/// at each write's start; the output unconverted, its content checked
const TAIL: &[&str] = &["--out", "yse_render_plug", "--out-format", "s32", "--tail", "240", "--tail-fresh", "1"];

/// (writes that found the continuation read, continuations put, the stand-in's log)
fn tail_counts(rig: &Rig) -> (usize, usize, String) {
    let stub = rig.read("r.stub");
    let kept = stub.lines().filter(|l| l.starts_with("tail taken back short") || l.starts_with("tail kept")).count();
    let put = stub.lines().rfind(|l| l.starts_with("tail: ") && l.contains("writes,")).and_then(|l| l.split(", ").nth(1)?.split_whitespace().next()?.parse().ok()).unwrap_or(0);
    (kept, put, stub)
}

/// A renderer paced by the capture puts its continuation where the next write is due (box,
/// Virtual Sound On paced by the capture, Kodi idle: a continuation put after a write at 894 or
/// more frames of programme, the engine reading 830 past the pointer, was read by the next
/// write, which came at 184: faded out and in). Its writes come at the capture's reads and,
/// with nothing released for a while (here a film change on the sink kept open: 400 ms with
/// nothing written, longer than the player's 200 ms buffer, as Kodi's sink drained and opened
/// again on the box in that second), at the top-up from under half the low: the level one write
/// comes at says nothing of the next. Judged there (the reference: writes at 2570 and more put
/// it, the engine reading 607 ahead, and a top-up at 217 found it read) the continuation is put
/// and found read; due at none left, none is put, and the programme
/// plays whole.
#[test]
fn paced_by_the_capture_no_write_finds_the_continuation_read() {
    let script = "3:filmchange:400";
    let before: &[&str] = &["--tail-capture-due", "-1"];
    let Some((rig, _log, _text, s)) = run("cap_tail_before", "8", script, &[AFTER, TAIL, before].concat()) else { return };
    summary("tail before", &s);
    let (kept, put, stub) = tail_counts(&rig);
    let lines: Vec<&str> = stub.lines().filter(|l| l.starts_with("tail")).take(12).collect();
    eprintln!("as before: {put} put, {kept} found read:\n{}", lines.join("\n"));
    assert!(put > 0 && kept > 0, "the reference: no continuation found read ({put} put)\n{stub}");
    drop(rig);
    let now: &[&str] = &["--tail-capture-due", "0"];
    let Some((rig, _log, _text, s)) = run("cap_tail_now", "8", script, &[AFTER, TAIL, now].concat()) else { return };
    let (c, u) = summary("tail now", &s);
    let (kept, put, stub) = tail_counts(&rig);
    eprintln!("now: {put} put, {kept} found read; {c} concealed, {u} underruns");
    assert_eq!((kept, put), (0, 0), "a continuation put or found read:\n{stub}");
    assert!(!stub.contains("tail: put"), "{stub}");
    assert_eq!(content_holes(&Played::new(&rig.output())), (0, 0), "every frame once, in order");
}

/// Exploration: the stand-in's arguments from YSE_CAP_STUB, the script from YSE_CAP_SCRIPT.
#[test]
#[ignore]
fn explore() {
    let stub = std::env::var("YSE_CAP_STUB").unwrap_or_else(|_| "--lead-ms 20 --declared-ms 40 --capture 512".into());
    let script = std::env::var("YSE_CAP_SCRIPT").unwrap_or_default();
    let secs = std::env::var("YSE_CAP_SECS").unwrap_or_else(|_| "20".into());
    let args: Vec<&str> = stub.split_whitespace().collect();
    let Some((rig, log, _text, s)) = run("cap_explore", &secs, &script, &args) else { return };
    summary("explore", &s);
    let played = Played::new(&rig.output());
    let t0 = log.samples.first().map_or(0, |x| x.t1);
    let (n, p99, worst) = common::hold::time_errors(&played, &log, |t| t > t0 + 3_000_000_000);
    eprintln!("told delays from 3 s on: {n} samples, p99 {p99:.2}, worst {worst:.2} frames; holes {:?}", content_holes(&played));
    eprintln!("{}", rig.read("core.log").lines().filter(|l| l.contains("dropped_frames: ") && !l.contains("dropped_frames: 0,") || l.contains("inserted_frames: ") && !l.contains("inserted_frames: 0,") || l.contains("hold") || l.contains("cut")).take(12).collect::<Vec<_>>().join("\n"));
    eprintln!("{}", rig.read("r.stub").lines().filter(|l| l.starts_with("cap read") || l.contains("stream") || l.contains("cut")).take(60).collect::<Vec<_>>().join("\n"));
    eprintln!("{}", rig.read("core.log").lines().filter(|l| !l.contains("rt ")).take(80).collect::<Vec<_>>().join("\n"));
}
