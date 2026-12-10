// SPDX-License-Identifier: GPL-2.0-or-later
//! The renderer route (Virtual Sound) against what the fake backends
//! played. The stand-in renderer (test/yse_render_stub.c) plays the player's
//! content unchanged through its own YSE output, so the player's content
//! index is still in what the fakes played: the told delay of every player
//! sample is checked against when its next frame was actually heard, through
//! the renderer.
mod common;
use common::hold::time_errors;
use common::*;
use std::time::{Duration, Instant};

fn fakes() -> Vec<Fake> {
    vec![Fake { name: "yfake_a", ppm: 30.0, fifo: 32 }, Fake { name: "yfake_b", ppm: -20.0, fifo: 16 }]
}
const CORE: &[&str] = &["--pcm", "hdmi=yfake_a", "--pcm", "surround71=yfake_b", "--fifo-frames", "hdmi=32", "--fifo-frames", "surround71=16"];
const PCM: &[&str] = &["--device", "yse", "--mode", "pcm", "--format", "s32", "--channels", "2", "--rate", "48000"];

/// what a told delay on the renderer route is exact to, in frames: the
/// renderer's mapping is its output's delay, a whole frame (half a frame of
/// rounding), the told delay a whole frame again (another half), and the
/// mapping's instant the middle of its delay call (the call's own length):
/// a frame and that, which half a frame more covers
const RENDER_EXACT_FRAMES: f64 = 1.5;

fn wait_for(rig: &Rig, file: &str, what: &str, n: usize, secs: u64) {
    let t0 = Instant::now();
    while rig.read(file).matches(what).count() < n {
        assert!(t0.elapsed() < Duration::from_secs(secs), "no '{what}' in {file}:\n{}", rig.read(file));
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn renderer_file(rig: &Rig) -> (u32, u32) {
    let b = std::fs::read(&rig.renderer_file).unwrap();
    let w = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
    assert_eq!(w(0), yse_core::shm::RENDERER_MAGIC);
    (w(8), w(12))
}

/// (lost, played twice) content frames, and the content holes (index, frames)
fn holes(p: &Played) -> (u64, u64, Vec<(u32, u64)>) {
    let (mut lost, mut dup, mut at) = (0u64, 0u64, Vec::new());
    let mut seen = std::collections::HashSet::new();
    for r in &p.runs {
        for i in 0..r.3 as u32 {
            if !seen.insert((r.0, r.1 + i)) {
                dup += 1;
            }
        }
    }
    for w in p.runs.windows(2) {
        let (a, b) = (w[0], w[1]);
        if a.0 != b.0 {
            continue;
        }
        let end = a.1 as u64 + a.3;
        if b.1 as u64 > end {
            lost += b.1 as u64 - end;
            at.push((a.1 + a.3 as u32, b.1 as u64 - end));
        }
    }
    (lost, dup, at)
}

/// a gap in the heard content: from the last frame played before it to the
/// first after it (raw ns), and the frames of time between them
#[derive(Clone, Copy, Debug)]
struct Gap {
    t_from: f64,
    t_to: f64,
    frames: f64,
}

/// the time each hole of `holes` took, in its order
fn heard_gaps(p: &Played) -> Vec<Gap> {
    let mut v = Vec::new();
    for w in p.runs.windows(2) {
        let (a, b) = (w[0], w[1]);
        if a.0 != b.0 || b.1 as u64 <= a.1 as u64 + a.3 {
            continue;
        }
        let (Some(t_from), Some(t_to)) = (p.time_of(a.2 + a.3 - 1), p.time_of(b.2)) else { continue };
        v.push(Gap { t_from, t_to, frames: (t_to - t_from) * 48000.0 / 1e9 - 1.0 });
    }
    v
}

/// The two holes of a Virtual Sound On and Off, each exactly the time its
/// gap in the heard content took (the told delay holds across it: nothing
/// more is lost than that time), and what each gap is made of:
/// - On, the landing gap: from the old backend's last content frame to the
///   renderer's output running (its backend's open-to-run time when it opens
///   one: the fake's own record), then the measuring: the renderer is fed
///   silence until LAND_SAMPLES mappings of its running output say when it
///   plays, and its content is heard its latency after that;
/// - Off, the reopen gap (the receiver relocks at a Virtual
///   Sound switch, so the renderer's backend closes and a fresh one opens):
///   the close, the fresh backend's open-to-run time, its start fill and FIFO.
///
/// Returns the two gaps in frames
/// An Off in the renderer's own format takes its backend over (make before break): no Off
/// hole and no Off gap, the On's alone (Off 0)
fn switch_gaps(tag: &str, inst: &[Instance], at: &[(u32, u64)], gaps: &[Gap]) -> (f64, f64) {
    assert!(at.len() == gaps.len() && at.len() <= 2, "{tag}: {at:?} {gaps:?}");
    for (h, g) in at.iter().zip(gaps) {
        assert!((h.1 as f64 - g.frames).abs() <= 2.0, "{tag}: hole {h:?} against its heard gap {g:?}");
    }
    if at.is_empty() {
        // On and Off both make before break (engine/mbb.rs, the takeover): no gap at either
        eprintln!("{tag}: On spliced and Off taken over: no gap");
        return (0.0, 0.0);
    }
    if at.len() == 1 {
        let on = gaps[0];
        eprintln!("{tag}: On skipped {} frames, the landing gap {:.2} ms; Off taken over: no gap", at[0].1, (on.t_to - on.t_from) / 1e6);
        return (on.frames, 0.0);
    }
    // the instance a gap's first content frame played on
    let on_inst = |g: &Gap| inst.iter().filter(|i| i.t_start != 0 && i.t_start as f64 <= g.t_to).max_by_key(|i| i.t_start).unwrap();
    let (on, off) = (gaps[0], gaps[1]);
    let ro = on_inst(&on);
    let ms = |a: f64, b: f64| (b - a) / 1e6;
    let (ro_run, ro_open) = if ro.t_start as f64 > on.t_from {
        (ro.t_start as f64, ms(ro.t_open as f64, ro.t_start as f64))
    } else {
        (on.t_from, 0.0) // the renderer's output already running (a carrier kept)
    };
    let fresh = on_inst(&off);
    eprintln!(
        "{tag}: On skipped {} frames, the landing gap {:.2} ms: {:.2} ms to the renderer's output running (its backend's open-to-run {ro_open:.2} ms), {:.2} ms measuring and the renderer's latency; \
         Off skipped {} frames, the reopen gap {:.2} ms: {:.2} ms closing, the fresh backend's open-to-run {:.2} ms, {:.2} ms start fill and FIFO",
        at[0].1,
        ms(on.t_from, on.t_to),
        ms(on.t_from, ro_run),
        ms(ro_run, on.t_to),
        at[1].1,
        ms(off.t_from, off.t_to),
        ms(off.t_from, fresh.t_open as f64),
        ms(fresh.t_open as f64, fresh.t_start as f64),
        ms(fresh.t_start as f64, off.t_to)
    );
    (on.frames, off.frames)
}

/// The player's prefill is written before the stream starts, before the
/// renderer has read or placed anything: its delay is the renderer's declared
/// latency. These are the samples after it (30 ms past the first one).
fn after_prefill(log: &ClientLog) -> ClientLog {
    let t0 = log.samples.first().map_or(0, |s| s.t1);
    ClientLog { samples: log.samples.iter().copied().filter(|s| s.t1 > t0 + 30_000_000).collect(), opens: log.opens.clone(), ..Default::default() }
}

fn summary(e: &DelayErrors) -> String {
    format!("{} samples, |error| p99 {:.2} max {:.2} frames, mean {:+.2}, {} at or over a frame, {} unplayed, {} wide", e.n, e.p99_abs, e.max_abs, e.mean, e.over_one_frame, e.skipped_unplayed, e.wide)
}

#[test]
fn on_the_renderer_route_the_delay_is_exact() {
    let Some(mut rig) = Rig::new("render_exact", &fakes(), CORE).rt() else { return };
    assert_eq!(renderer_file(&rig).1, 0, "no renderer: no codecs");
    let mut stub = rig.stub_spawn("r", &["--lead-ms", "10", "--declared-ms", "20", "--codecs", "0x1bc"]);
    wait_for(&rig, "core.log", "renderer attached", 1, 5);
    let (generation, codecs) = renderer_file(&rig);
    assert_eq!(codecs, 0x1bc);
    assert!(generation >= 1);
    let (out, log) = rig.client("c", &[PCM, &["--seconds", "4"]].concat());
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let _ = stub.kill();
    let _ = stub.wait();
    assert!(rig.read("core.log").contains("on the renderer route"), "{}", rig.read("core.log"));
    rig.stop();
    let played = Played::new(&rig.output());
    let all = delay_errors(&played, &log, clamp_of(&log));
    let started = after_prefill(&log);
    let e = delay_errors(&played, &started, clamp_of(&started));
    let (lost, dup, _) = holes(&played);
    eprintln!(
        "renderer route: from the renderer's first mapping on {}; with the prefill (the declared 20 ms told) {}; content lost {lost}, played twice {dup}; silence fill inside a stream {}",
        summary(&e),
        summary(&all),
        played.inner_underrun
    );
    assert_eq!((lost, dup), (0, 0));
    // one sample a period (50 ms) over 4 s, the prefill's four aside
    assert!(e.n >= 70, "{}", e.n);
    assert!(e.p99_abs < RENDER_EXACT_FRAMES, "{}", summary(&e));
    // the last sample's next frame is never written (the stream ends there)
    assert!(e.skipped_unplayed <= 1, "{}", e.skipped_unplayed);
}

/// An Off whose takeover of the renderer's output backend comes late (YSE_CORE_FAULT=
/// late-takeover:3: the player's stream posts its ASSIGN 3 ms after the output went), as the
/// rig under load met (12-07: the output let go, its STREAM_GONE, then the ASSIGN; "a switch
/// left a hole: [(192148, 84)]"). The output's DMA plays on meanwhile and the holder pads it as
/// it runs low; those pads are no frame of the renderer's: the player's stream follows the
/// renderer's last frame, the pads not yet played cut, nothing skipped. Taken for the end of
/// what was committed (the ASSIGN's), they played before its first frame, which the told
/// timeline had placed after them: the content skipped as many frames as the pads
#[test]
fn a_late_takeover_at_an_off_skips_no_content() {
    let Some(mut rig) = Rig::new("render_late_takeover", &fakes(), CORE).rt() else { return };
    rig.reap_core();
    rig.start_core_env(&[("YSE_CORE_FAULT", "late-takeover:3")]);
    let mut stub = rig.stub_spawn_gated("r", &["--lead-ms", "10", "--declared-ms", "20", "--bye-after-ms", "1500"]);
    let mut c = rig.client_spawn("c", &[PCM, &["--seconds", "4"]].concat());
    std::thread::sleep(Duration::from_millis(1000));
    rig.go("r");
    wait_for(&rig, "core.log", "to the renderer", 1, 5);
    wait_for(&rig, "core.log", "from the renderer", 1, 8);
    let _ = stub.wait();
    assert!(c.wait().unwrap().success());
    let rig_core = rig.read("core.log");
    rig.stop();
    let played = Played::new(&rig.output());
    let (lost, dup, at) = holes(&played);
    let fault: Vec<&str> = rig_core.lines().filter(|l| l.contains("fault: the takeover")).collect();
    eprintln!("late takeover: {fault:?}; content lost {lost} in {at:?}, played twice {dup}");
    assert!(!fault.is_empty(), "{rig_core}");
    assert!(rig_core.contains("from the renderer: its next frame plays"), "{rig_core}");
    assert_eq!(dup, 0, "no content plays twice");
    // nothing skipped at the splice or the takeover (as the test below)
    assert!(at.is_empty(), "a switch left a hole: {at:?}");
}

/// The On's splice at every phase of the renderer's output frames against the direct
/// backend's (YSE_CORE_FAULT=shadow-phase:F; the landing's fraction follows it). The splice put
/// the renderer's output frame the clock gave for the direct write end, rounded: off by the
/// landing's own rounding and, with the integer pointer, by up to a frame more, so it stepped a
/// frame whenever those passed half a frame (2 runs in 4 on the rig, "(74494, 1)"). Corrected by
/// the landing's rounding, on the pointer's line, it lands on the content frame that follows
/// the direct stream's last at every phase: nothing skipped or played twice at either switch
#[test]
fn the_on_splice_skips_and_doubles_no_frame_at_any_phase() {
    for f in ["0.05", "0.3", "0.5", "0.7", "0.95"] {
        let tag = format!("render_on_phase_{}", &f[2..]);
        let Some(mut rig) = Rig::new(&tag, &fakes(), CORE).rt() else { return };
        rig.reap_core();
        let fault = format!("shadow-phase:{f}");
        rig.start_core_env(&[("YSE_CORE_FAULT", &fault)]);
        let mut stub = rig.stub_spawn_gated("r", &["--lead-ms", "10", "--declared-ms", "20", "--bye-after-ms", "1500"]);
        let mut c = rig.client_spawn("c", &[PCM, &["--seconds", "4"]].concat());
        std::thread::sleep(Duration::from_millis(1000));
        rig.go("r");
        wait_for(&rig, "core.log", "to the renderer", 1, 5);
        wait_for(&rig, "core.log", "from the renderer", 1, 8);
        let _ = stub.wait();
        assert!(c.wait().unwrap().success());
        let rig_core = rig.read("core.log");
        rig.stop();
        let played = Played::new(&rig.output());
        let (lost, dup, at) = holes(&played);
        let splice = rig_core.lines().find(|l| l.contains("spliced to the renderer at client frame")).unwrap_or("").to_string();
        eprintln!("phase {f}: content lost {lost} in {at:?}, played twice {dup}; {splice}");
        assert!(!splice.is_empty() && !splice.contains("(idle)"), "{tag}: {rig_core}");
        assert_eq!((lost, dup), (0, 0), "{tag}: a switch skipped or doubled content: {at:?}");
    }
}

#[test]
fn virtual_sound_on_and_off_mid_stream_keep_the_timeline() {
    let Some(mut rig) = Rig::new("render_switch", &fakes(), CORE).rt() else { return };
    // the stand-in made real-time before the player starts, let go at 1.5 s
    // (rtkit's burst limit, reached by the suite's rigs, delayed a grant 4.5 s:
    // the On came after the player's end)
    let mut stub = rig.stub_spawn_gated("r", &["--lead-ms", "10", "--declared-ms", "20", "--bye-after-ms", "2500"]);
    let mut c = rig.client_spawn("c", &[PCM, &["--seconds", "6"]].concat());
    std::thread::sleep(Duration::from_millis(1500));
    // On at 1.5 s, Off (the renderer says bye) 2.5 s later
    let t_on = now_ns();
    rig.go("r");
    wait_for(&rig, "core.log", "to the renderer", 1, 5);
    wait_for(&rig, "core.log", "from the renderer", 1, 8);
    let t_off = now_ns();
    let _ = stub.wait();
    assert!(c.wait().unwrap().success());
    let codecs_after = renderer_file(&rig).1;
    let holder = rig.read("holder.log");
    let rig_core = rig.read("core.log");
    rig.stop();
    eprintln!("switch: dry {:?}", holder.lines().filter(|l| l.contains("ran dry")).collect::<Vec<_>>());
    let log = rig.client_log("c");
    let inst = rig.output();
    let played = Played::new(&inst);
    let (lost, dup, at) = holes(&played);
    let gaps = heard_gaps(&played);
    // the samples away from the two switches (100 ms each side)
    let near = |t: u64| [t_on, t_off].iter().any(|&s| t + 100_000_000 > s && t < s + 400_000_000);
    let far = ClientLog { samples: log.samples.iter().copied().filter(|s| !near(s.t1)).collect(), opens: log.opens.clone(), ..Default::default() };
    let e = delay_errors(&played, &far, clamp_of(&far));
    let all = delay_errors(&played, &log, clamp_of(&log));
    let t0 = log.samples.first().map_or(0, |s| s.t1);
    let (tn, tp99, tmax) = time_errors(&played, &log, |t| t > t0 + 30_000_000);
    eprintln!("switch: told delay against the time each frame was heard, every sample: {tn} samples, |error| p99 {tp99:.2} max {tmax:.2} frames");
    eprintln!(
        "switch: away from the switches {}; all samples {}; content lost {lost} in {at:?}, played twice {dup}; silence fill inside a stream {}",
        summary(&e),
        summary(&all),
        played.inner_underrun
    );
    eprintln!("core:\n{}", rig.read("core.log").lines().filter(|l| l.contains("renderer") || l.contains("to backend")).collect::<Vec<_>>().join("\n"));
    assert_eq!(codecs_after, 0, "Off: the file says no renderer");
    assert_eq!(dup, 0, "no content plays twice");
    // The Off in the renderer's own format takes its backend over, make before break: no gap in
    // what played, and the content goes on from the frame after the renderer's last. The On in
    // the renderer's own format is make before break too (engine/mbb.rs): the player plays
    // direct until the renderer's output carries it, then the splice, on the frame after the
    // direct stream's last. No frame skipped or played twice at either (a step of one at the On
    // was allowed here, 2 runs in 4: the splice's rounding, `the_on_splice_skips_and_doubles_no_frame_at_any_phase`)
    assert!(at.is_empty(), "a switch left a hole: {at:?}");
    let at: Vec<(u32, u64)> = at.iter().copied().filter(|h| h.1 > 1).collect();
    // (and the heard-time step of that frame, none: under a frame, its content's step is not one)
    // (the takeover's instant stays one of the switches the samples across it are judged at)
    let holes_gaps: Vec<Gap> = gaps.iter().copied().filter(|g| g.frames > 1.0).collect();
    assert!(rig_core.contains("continues on backend") || rig_core.contains("from the renderer: its next frame plays"), "{rig_core}");
    // what the two switches skip: each hole the time its gap took (switch_gaps)
    let (on_gap, off_gap) = switch_gaps("switch", &inst, &at, &holes_gaps);
    assert!((lost as f64 - on_gap - off_gap).abs() <= 4.0, "{lost}");
    // a frame is heard when the told delay says, to RENDER_EXACT_FRAMES on
    // the renderer route; a sample taken across a switch to half a frame
    // more, the two timelines' rounding each: its delay read on one side of
    // the switch, its frame heard on the other. That is every sample whose
    // frame is heard after a gap it was told before (up to its delay, about
    // 205 ms, ahead of it: a sample 90 ms before the Off, its frame heard
    // after it, was told 1.57 frames off and taken for one away from the
    // switches), with 50 ms either side
    let delay_ns = |t: u64| log.samples.iter().find(|s| s.t1 == t).map_or(0.0, |s| s.delay as f64 * 1e9 / 48000.0);
    let straddles = |t: u64| gaps.iter().any(|g| (t as f64) + delay_ns(t) > g.t_from - 50e6 && (t as f64) < g.t_to + 50e6);
    let (fn_, _, fmax) = time_errors(&played, &log, |t| t > t0 + 30_000_000 && !straddles(t));
    let (sn, _, smax) = time_errors(&played, &log, |t| t > t0 + 30_000_000 && straddles(t));
    eprintln!("switch: away from the switches {fn_} samples, max {fmax:.2} frames; across them {sn} samples, max {smax:.2}");
    assert!(fmax < RENDER_EXACT_FRAMES, "away from the switches: {fmax}");
    assert!(smax < RENDER_EXACT_FRAMES + 0.5, "across the switches: {smax}");
    let _ = tmax;
    let _ = e;
}

/// Virtual Sound On mid-stream with a renderer slow to say when it plays (the
/// box, batch 2: 3.0 s from the renderer's first read to its latency measured).
/// Before the make-before-break On the switch held the player's ring until the
/// latency was measured (on the box Kodi's write waited 3.5 s, its audio player
/// timed out and resynchronised by -2268 ms; later an underrun said instead).
/// Now the player plays direct all that time (engine/mbb.rs): it writes on at
/// its pace, no underrun, nothing held
#[test]
fn a_switch_to_a_renderer_slow_to_measure_never_holds_the_players_write() {
    let Some(mut rig) = Rig::new("render_slow_map", &fakes(), CORE).rt() else { return };
    // a write waiting for two periods of room: on the box Kodi's write waited
    // with less than its period free, and nothing the hold moved woke it (in
    // the rig a write waiting for one period is woken by the few frames the
    // switch still takes, by chance)
    // the stand-in made real-time before the player starts, let go at 1.5 s
    let mut stub = rig.stub_spawn_gated("r", &["--lead-ms", "10", "--declared-ms", "20", "--map-after-ms", "3000"]);
    let mut c = rig.client_spawn("c", &[PCM, &["--buffer-ms", "200", "--avail-min-periods", "2", "--seconds", "6"]].concat());
    std::thread::sleep(Duration::from_millis(1500));
    rig.go("r");
    wait_for(&rig, "core.log", "to the renderer", 1, 5);
    // its exit says the write errors: the underrun is one
    let _ = c.wait();
    let _ = stub.kill();
    let _ = stub.wait();
    rig.stop();
    let log = rig.client_log("c");
    let core = rig.read("core.log");
    // the player writes a period at a time and reads its delay after each
    // write: the longest time between two is the longest a write waited
    let (gap, at) = log.samples.windows(2).map(|w| (w[1].t1.saturating_sub(w[0].t2), w[0].t2)).max().unwrap();
    eprintln!(
        "slow renderer: the longest wait between two writes {:.1} ms (from {at}), xruns {:?}\ncore:\n{}",
        gap as f64 / 1e6,
        log.xruns,
        core.lines().filter(|l| l.contains("renderer")).collect::<Vec<_>>().join("\n")
    );
    assert!(core.contains("make before break"), "{core}");
    // its writes at its own pace, never the 3 s the renderer took to say when it plays
    assert!(gap < 600_000_000, "a write waited {:.1} ms", gap as f64 / 1e6);
    assert!(log.xruns.is_empty(), "the player direct while the renderer is measured: no underrun: {:?}", log.xruns);
}

/// the raw instant a test saw `what` appear in a log (polled every 5 ms)
fn seen_at(rig: &Rig, file: &str, what: &str, secs: u64) -> u64 {
    let t0 = std::time::Instant::now();
    while !rig.read(file).contains(what) {
        assert!(t0.elapsed() < std::time::Duration::from_secs(secs), "no '{what}' in {file}: {}", rig.read(file));
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    yse_core::shm::now_raw_ns()
}

/// client content heard in [from, to) (raw ns)
fn content_heard(p: &Played, from: u64, to: u64) -> u64 {
    p.runs.iter().map(|r| (r.2..r.2 + r.3).filter(|&g| p.time_of(g).is_some_and(|t| t >= from as f64 && t < to as f64)).count() as u64).sum()
}

/// an instant the stub stamped in its own log ("dies at <raw ns>", "attached
/// at <raw ns>"): when it happened, not when the test read a log line about
/// it (the core's log is written by a thread at normal priority, and the test
/// polls it at normal priority: under a build both ran 90 ms behind)
fn stub_at(dir: &std::path::Path, tag: &str, what: &str) -> u64 {
    let log = std::fs::read_to_string(dir.join(format!("{tag}.stub"))).unwrap_or_default();
    log.lines().find_map(|l| l.strip_prefix(what).and_then(|v| v.trim().parse().ok())).unwrap_or_else(|| panic!("no '{what}' in {tag}.stub: {log}"))
}

/// what was heard while the renderer was gone: from the dead renderer's last
/// output out (its ring, the DMA buffer and a tick after its death) to the
/// instant the new one attached, which nothing of it can precede
fn heard_while_gone(dir: &std::path::Path, played: &Played) -> (u64, u64) {
    let died = stub_at(dir, "r1", "dies at");
    let back = stub_at(dir, "r2", "attached at");
    (content_heard(played, died + 60_000_000, back), content_heard(played, back, u64::MAX))
}

/// A renderer that dies (no BYE) mid-stream. Never silence while the content can play
/// (12-01): the stream goes direct at once, the dead output's backend taken over from
/// its last frame, until a renderer is back, which takes it again make before break; the
/// player never stalls. Its death is timed from the player's stream (its first ring): timed
/// from its own start, it died before the player existed in a full suite (12-06), the
/// renderer coming back spawned before the player waiting 2.6 s for rtkit's burst limit.
/// Forced once (that renderer's grant held 3 s)
#[test]
fn a_renderer_that_dies_sends_the_stream_direct_until_it_is_back() {
    for (tag, held) in [("render_dies", 0), ("render_dies_rt_late", 3000)] {
        let Some(mut rig) = Rig::new(tag, &fakes(), CORE).rt() else { return };
        let mut r1 = rig.stub_spawn("r1", &["--lead-ms", "10", "--declared-ms", "20", "--die-after-ms", "1500", "--from-ring"]);
        wait_for(&rig, "core.log", "renderer attached", 1, 5);
        // the renderer that comes back: real-time now, connecting when told (in a
        // full suite run rtkit's burst limit made one spawned here wait 4.1 s for
        // its grant: it came back after the stream had ended)
        if held > 0 {
            rig.hold_rt("r2", held);
        }
        let mut r2 = rig.stub_spawn_gated("r2", &["--lead-ms", "10", "--declared-ms", "20"]);
        let mut c = rig.client_spawn("c", &[PCM, &["--seconds", "5"]].concat());
        seen_at(&rig, "core.log", "renderer lost", 10);
        let _ = r1.wait();
        std::thread::sleep(std::time::Duration::from_millis(1000));
        rig.go("r2");
        seen_at(&rig, "core.log", "renderer back", 10);
        let st = c.wait().unwrap();
        assert!(st.success(), "{tag}: {}", rig.read("c.stderr"));
        let _ = r2.kill();
        let _ = r2.wait();
        let core = rig.read("core.log");
        let log = rig.client_log("c");
        rig.stop();
        assert!(core.contains("from the renderer"), "{tag}: the stream went direct: {core}");
        assert!(!core.contains("renderer detached"), "{tag}: {core}");
        let played = Played::new(&rig.output());
        let (during, after) = heard_while_gone(&rig.dir, &played);
        let stall = log.samples.windows(2).map(|w| (w[1].t1 - w[0].t2) as f64 / 1e6).fold(0.0, f64::max);
        eprintln!("{tag}: content heard while it was gone {during}, after it was back {after}; the client's longest stall {stall:.1} ms");
        assert!(during > 24_000, "{tag}: the stream heard direct while the renderer was gone: {during}");
        assert!(after > 48_000, "{tag}: it plays again once a renderer is back: {after}");
        assert!(stall < 200.0, "{tag}: the player never stalled: {stall}");
        assert_eq!((log.write_errors, log.negative), (0, 0), "{tag}");
    }
}

/// a kept rig of the test above read again (YSE_RIG_DIR=<its dir> cargo test
/// --test render reread -- --ignored)
#[test]
#[ignore]
fn reread_a_kept_render_dies_rig() {
    let Some(dir) = std::env::var_os("YSE_RIG_DIR") else { return };
    let dir = std::path::PathBuf::from(dir);
    let played = Played::new(&Instance::load(&dir, "yfake_a").into_iter().filter(|i| i.t_start > 0).collect::<Vec<_>>());
    let (during, after) = heard_while_gone(&dir, &played);
    eprintln!("kept rig: content heard while the renderer was gone {during}, after it was back {after}");
}

/// A renderer that dies (no BYE) mid-stream, and Virtual Sound turned off
/// while its renderer is gone: the add-on says BYE for it; the stream goes
/// direct, as at an ordinary Off
#[test]
fn a_lost_renderer_and_virtual_sound_off_send_the_stream_direct() {
    let Some(mut rig) = Rig::new("render_lost_off", &fakes(), CORE).rt() else { return };
    let mut r1 = rig.stub_spawn("r1", &["--lead-ms", "10", "--declared-ms", "20", "--die-after-ms", "1500", "--from-ring"]);
    wait_for(&rig, "core.log", "renderer attached", 1, 5);
    let mut c = rig.client_spawn("c", &[PCM, &["--seconds", "4"]].concat());
    seen_at(&rig, "core.log", "renderer lost", 10);
    let _ = r1.wait();
    std::thread::sleep(std::time::Duration::from_millis(500));
    let mut off = rig.stub_spawn("off", &["--bye-only"]);
    let _ = off.wait();
    let t_off = seen_at(&rig, "core.log", "from the renderer", 10);
    let st = c.wait().unwrap();
    assert!(st.success(), "{}", rig.read("c.stderr"));
    let core = rig.read("core.log");
    let log = rig.client_log("c");
    rig.stop();
    assert!(core.contains("renderer detached"), "{core}");
    assert_eq!(renderer_file(&rig).1, 0, "Off: the file says no renderer");
    let played = Played::new(&rig.output());
    let after = content_heard(&played, t_off, u64::MAX);
    eprintln!("lost renderer, then Off: content heard direct after the Off {after}");
    assert!(after > 24_000, "{after}");
    assert_eq!((log.write_errors, log.negative), (0, 0));
}

fn now_ns() -> u64 {
    yse_core::shm::now_raw_ns()
}

/// Virtual Sound On and Off under a 6-channel stream: the renderer's output
/// is 2 channels (as the renderer's), another route class, so it opens a
/// backend of its own (on the box: a 5.1 film, or a bitstream, to Virtual
/// Sound). The told delay against when each frame was heard, every sample
fn on_off_fresh(tag: &str, client: &[&str]) {
    let Some(mut rig) = Rig::new(tag, &fakes(), CORE).rt() else { return };
    // the stand-in made real-time before the player starts, let go at 1.5 s
    // (rtkit's burst limit delayed a grant past the player's end once)
    let mut stub = rig.stub_spawn_gated("r", &["--lead-ms", "10", "--declared-ms", "20", "--bye-after-ms", "2500", "--out-channels", "2"]);
    let mut c = rig.client_spawn("c", &[client, &["--seconds", "6"]].concat());
    std::thread::sleep(Duration::from_millis(1500));
    rig.go("r");
    wait_for(&rig, "core.log", "to the renderer", 1, 5);
    wait_for(&rig, "core.log", "from the renderer", 1, 8);
    let _ = stub.wait();
    assert!(c.wait().unwrap().success(), "{}", rig.read("c.stderr"));
    let core = rig.read("core.log");
    let holder = rig.read("holder.log");
    rig.stop();
    eprintln!("{tag}: holder at the switches: {:#?}", holder.lines().filter(|l| l.contains("DEFECT") || l.contains("pad") || l.contains("cut") || l.contains("open") || l.contains("clos")).collect::<Vec<_>>());
    let log = rig.client_log("c");
    let inst = rig.output();
    let played = Played::new(&inst);
    let (lost, dup, at) = holes(&played);
    let gaps = heard_gaps(&played);
    let t0 = log.samples.first().map_or(0, |s| s.t1);
    let (tn, tp99, tmax) = time_errors(&played, &log, |t| t > t0 + 30_000_000);
    eprintln!("{tag}: told against heard, every sample: {tn} samples, |error| p99 {tp99:.2} max {tmax:.2} frames; lost {lost} in {at:?}, twice {dup}");
    eprintln!("core:\n{}", core.lines().filter(|l| l.contains("renderer") || l.contains("to backend") || l.contains("opening") || l.contains("continues")).collect::<Vec<_>>().join("\n"));
    assert_eq!(dup, 0);
    let (on_gap, off_gap) = switch_gaps(tag, &inst, &at, &gaps);
    assert!((lost as f64 - on_gap - off_gap).abs() <= 4.0, "{lost}");
    // Judged as `virtual_sound_on_and_off_mid_stream_keep_the_timeline` is: a sample whose
    // frame is heard after a gap it was told before (50 ms either side) carries the two
    // timelines' rounding, half a frame more. All samples were held to the steady bound, and
    // one run in the suite went over it. Measured in 10 runs under load: away from the
    // switches max 0.76-0.91 frames, across them max 0.63-1.40, so the largest errors are
    // the samples across a switch
    let delay_ns = |t: u64| log.samples.iter().find(|s| s.t1 == t).map_or(0.0, |s| s.delay as f64 * 1e9 / 48000.0);
    let straddles = |t: u64| gaps.iter().any(|g| (t as f64) + delay_ns(t) > g.t_from - 50e6 && (t as f64) < g.t_to + 50e6);
    let (fn_, _, fmax) = time_errors(&played, &log, |t| t > t0 + 30_000_000 && !straddles(t));
    let (sn, _, smax) = time_errors(&played, &log, |t| t > t0 + 30_000_000 && straddles(t));
    eprintln!("{tag}: away from the switches {fn_} samples, max {fmax:.2} frames; across them {sn} samples, max {smax:.2}");
    assert!(fmax < RENDER_EXACT_FRAMES, "away from the switches: {fmax}");
    assert!(smax < RENDER_EXACT_FRAMES + 0.5, "across the switches: {smax}");
    let _ = tmax;
}

#[test]
fn virtual_sound_on_and_off_under_a_6_channel_stream_keep_the_timeline() {
    on_off_fresh("render_fresh_pcm", &["--device", "yse", "--mode", "pcm", "--format", "s32", "--channels", "6", "--rate", "48000"]);
}

/// On the box Virtual Sound was silent: the renderer writes FLOAT into
/// yse_render, a plug over the engine's plugin, and ALSA's plug puts its
/// converters only over a slave that offers MMAP access, which the plugin did
/// not: every conversion failed at hw_params (EINVAL), the renderer had no
/// output. The stand-in writes FLOAT into the plug (a format the engine does
/// not offer, as the renderer's): its output opens, attaches, and reaches the card
#[test]
fn the_renderers_output_through_a_plug_converts_and_plays() {
    let Some(mut rig) = Rig::new("render_plug", &fakes(), CORE).rt() else { return };
    let mut stub = rig.stub_spawn("r", &["--lead-ms", "10", "--declared-ms", "20", "--out", "yse_render_plug", "--out-format", "float"]);
    wait_for(&rig, "core.log", "renderer attached", 1, 5);
    let (out, _) = rig.client("c", &["--device", "yse", "--mode", "pcm", "--format", "s16", "--channels", "2", "--seconds", "2"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let _ = stub.kill();
    let stub_err = rig.read("r.stub.stderr");
    let core = rig.read("core.log");
    rig.stop();
    assert!(!stub_err.contains("hw_params"), "the plug did not open: {stub_err}");
    assert!(core.contains("on the renderer route") || core.contains("to the renderer"), "{core}");
    // the renderer's own output stream, converted by the plug, on a backend
    assert!(core.lines().any(|l| l.contains("core: stream 1 (id")), "{core}");
    let played: u64 = rig.output().iter().map(|i| i.data().len() as u64 / i.fb as u64).sum();
    eprintln!("render through a plug: {played} frames played");
    assert!(played > 48000, "{played}");
}

/// On the box (E-AC-3 to Virtual Sound): after a seek the picture's δ
/// settled 5.6 ms off the one before it. A seek on the renderer route: the
/// flush cuts the render ring, the renderer drops what its output holds and
/// starts over, and every delay the player is told after the seek, as
/// before it, is when that frame is heard
#[test]
fn a_seek_on_the_renderer_route_keeps_the_delay_exact() {
    let Some(mut rig) = Rig::new("render_seek", &fakes(), CORE).rt() else { return };
    let page = rig.page.display().to_string();
    let mut stub = rig.stub_spawn("r", &["--lead-ms", "10", "--declared-ms", "20"]);
    wait_for(&rig, "core.log", "renderer attached", 1, 5);
    let (out, log) = rig.client("c", &[PCM, &["--seconds", "4", "--page", &page, "--settle-after", "0.3", "--script", "1.5:gen,1.5:flush"]].concat());
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let _ = stub.kill();
    let _ = stub.wait();
    rig.stop();
    let played = Played::new(&rig.output());
    let t_flush = log.events.iter().find(|e| e.0 == "flush").map(|e| e.2).unwrap();
    let t0 = log.samples.first().map_or(0, |s| s.t1);
    let (nb, pb, mb) = time_errors(&played, &log, |t| t > t0 + 30_000_000 && t < t_flush);
    let (na, pa, ma) = time_errors(&played, &log, |t| t > t_flush);
    eprintln!("renderer route seek: before it {nb} samples, |told - heard| p99 {pb:.2} max {mb:.2}; after it {na}, p99 {pa:.2} max {ma:.2} frames");
    assert!(nb > 10 && na > 10, "{nb} {na}");
    assert!(mb < RENDER_EXACT_FRAMES && ma < RENDER_EXACT_FRAMES, "{mb} {ma}");
}

/// The timed start on the renderer route with a renderer that does not
/// pause (no YSE_RFLAG_PAUSES): nothing is held there, so an un-pause gets
/// its answer at once with no lead-in and the clock restarts now; the player
/// never waits its whole lead-in. (With one that pauses: vs_pause.rs.)
#[test]
fn an_unpause_on_the_renderer_route_is_answered_at_once_with_no_lead_in() {
    let Some(mut rig) = Rig::new("render_tstart", &fakes(), CORE).rt() else { return };
    let mut stub = rig.stub_spawn("r", &["--lead-ms", "10", "--declared-ms", "20", "--no-pause"]);
    wait_for(&rig, "core.log", "renderer attached", 1, 5);
    let page = rig.page.display().to_string();
    let start = rig.start_file().display().to_string();
    let (out, _log) = rig.client("c", &[PCM, &["--seconds", "3", "--page", &page, "--start-file", &start, "--script", "1.5:stopt:300"]].concat());
    let _ = stub.kill();
    let _ = stub.wait();
    let text = rig.read("c.client");
    let core = rig.read("core.log");
    rig.stop();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let w: Vec<String> = text.lines().find(|l| l.contains("timedstart")).unwrap_or_else(|| panic!("no answer: {text}")).split_whitespace().map(String::from).collect();
    let (at, n, asked, answered): (f64, u64, f64, f64) = (w[5].parse().unwrap(), w[7].parse().unwrap(), w[12].parse().unwrap(), w[14].parse().unwrap());
    eprintln!("renderer route un-pause: answered in {:.2} ms, lead-in {n}, at_ns {:+.2} ms from the answer", (answered - asked) / 1e6, (at - answered) / 1e6);
    assert!(core.contains("on the renderer route") || core.contains("to the renderer"), "{core}");
    assert_eq!(n, 0, "no lead-in without a renderer that pauses");
    assert!((answered - asked) / 1e6 < 10.0, "answered {:.2} ms after the request", (answered - asked) / 1e6);
    // the clock restarts at the display's next refresh (29_16): on the grid the
    // engine said, at or after the request and less than one refresh after the
    // answer; with no grid known, now
    let line = core.lines().find(|l| l.contains("un-pause with no stream held")).unwrap_or_else(|| panic!("{core}"));
    if let Some(g) = line.split("(grid ").nth(1) {
        let mut f = g.split([',', ' ']);
        let g: f64 = f.next().unwrap().parse().unwrap();
        let p: f64 = g_refresh(line) * 1e6;
        let off = (at - g).rem_euclid(p);
        eprintln!("renderer route un-pause: on the grid to {:.4} ms, refresh {:.3} ms", off.min(p - off) / 1e6, p / 1e6);
        // the same bound as soft_hold.rs's timed un-pause on the grid
        assert!(off.min(p - off) < 0.1e6, "at_ns on the display's grid: {:.4} ms off", off.min(p - off) / 1e6);
        assert!(at >= asked && at - answered < p, "at the next refresh: {:+.2} ms from the answer, refresh {:.3} ms", (at - answered) / 1e6, p / 1e6);
    } else {
        assert!(at <= answered, "no grid known: the clock restarts now, not later");
    }
}

/// the refresh (ms) in a "timed start … (grid G, refresh P ms)" line
fn g_refresh(line: &str) -> f64 {
    line.split("refresh ").nth(1).and_then(|r| r.split(" ms").next()).and_then(|v| v.parse().ok()).unwrap_or_else(|| panic!("no refresh in: {line}"))
}

/// The box (29d): Virtual Sound went Off while a cut of the player's new
/// generation waited for the renderer. The landing behind it waited for ever,
/// the stream was never moved to a backend, nothing read it, and Kodi's sink
/// waited in poll (its flushes and inits timing out) until Kodi restarted.
/// Here the renderer stops taking anything (frozen), the player flushes (a
/// cut for it), then the renderer says bye: the core takes the cut, the
/// landing finishes, the stream goes to a backend and plays (Off), or stays
/// silent on the renderer route (a renderer that died, as today); the player
/// is never left waiting, and no safety net fires
#[test]
fn virtual_sound_off_with_a_cut_untaken_moves_the_stream_to_a_backend() {
    for (tag, how) in [("render_off_cut", "--bye-after-ms"), ("render_dies_cut", "--die-after-ms")] {
        let Some(mut rig) = Rig::new(tag, &fakes(), CORE).rt() else { return };
        let mut stub = rig.stub_spawn("r", &["--lead-ms", "10", "--declared-ms", "20", "--freeze-after-ms", "1800", how, "2300", "--from-ring"]);
        wait_for(&rig, "core.log", "renderer attached", 1, 5);
        let page = rig.page.display().to_string();
        let (out, log) = rig.client("c", &[PCM, &["--seconds", "5", "--page", &page, "--script", "2.0:flush"]].concat());
        let _ = stub.wait();
        let core = rig.read("core.log");
        let err = String::from_utf8_lossy(&out.stderr).to_string();
        rig.stop();
        let played = Played::new(&rig.output());
        let after: u64 = played.runs.iter().filter(|r| r.0 == 1).map(|r| r.3).sum();
        eprintln!("{tag}: after the flush {after} frames heard; write errors {}; core: {}", log.write_errors, core.lines().filter(|l| l.contains("renderer") || l.contains("taken here") || l.contains("DEFECT") || l.contains("from the renderer")).collect::<Vec<_>>().join(" | "));
        assert!(out.status.success() && !err.contains("no acknowledgement") && !err.contains("DEFECT"), "{tag}: {err}");
        assert!(!core.contains("DEFECT"), "{tag}: a safety net fired: {core}");
        assert_eq!(log.write_errors, 0, "{tag}: the player never stalled");
        if how == "--bye-after-ms" {
            // Off: the stream goes direct and plays
            assert!(core.contains("from the renderer"), "{tag}: the stream went to a backend: {core}");
            assert!(after > 48_000, "{tag}: it plays after the flush: {after}");
        } else {
            // lost (died, Virtual Sound still On): direct until a renderer is back, never
            // silence while the content can play
            assert!(core.contains("from the renderer"), "{tag}: {core}");
            assert!(after > 48_000, "{tag}: it plays direct after the flush: {after}");
        }
    }
}

/// Virtual Sound Off at the two other moments a stream on the renderer route
/// waits on the engine: during the soft hold of a pause (the clock stopped,
/// the player's stream held), and just after a timed start (the un-pause
/// answered, the release on its way). Either way the engine finishes what it
/// was doing without the renderer: the timed start is answered, the stream
/// goes to a backend and plays, the player never stalls, no safety net fires.
/// The BYE is timed from the player's stream (the renderer's first ring), not from the
/// renderer's start: in a full suite (12-06) the player's real-time grant waited 6.7 s for
/// rtkit's burst limit, the BYE timed from the renderer's start came before the player played,
/// and the moment asked for was never reached. Forced here once (the player's grant held 3 s)
#[test]
fn virtual_sound_off_during_a_hold_or_after_a_timed_start_never_leaves_the_player_waiting() {
    // (tag, the player's pause: at s, for ms, then a timed restart; the renderer's bye, ms after
    // its first ring; how long its output stays open after its BYE; the player's real-time grant
    // held, ms)
    for (tag, script, bye, linger, held) in [
        ("render_off_held", "1.5:stopt:900", "1900", "0", 0),
        ("render_off_held_linger", "1.5:stopt:900", "1900", "30", 0),
        ("render_off_tstart", "1.0:stopt:300", "1500", "0", 0),
        ("render_off_held_rt_late", "1.5:stopt:900", "1900", "0", 3000),
    ] {
        let Some(mut rig) = Rig::new(tag, &fakes(), CORE).rt() else { return };
        let mut stub = rig.stub_spawn("r", &["--lead-ms", "10", "--declared-ms", "20", "--bye-after-ms", bye, "--linger-ms", linger, "--from-ring"]);
        if held > 0 {
            rig.hold_rt("c", held);
        }
        wait_for(&rig, "core.log", "renderer attached", 1, 5);
        let page = rig.page.display().to_string();
        let start = rig.start_file().display().to_string();
        let (out, log) = rig.client("c", &[PCM, &["--seconds", "5", "--page", &page, "--start-file", &start, "--script", script]].concat());
        let _ = stub.wait();
        let core = rig.read("core.log");
        let text = rig.read("c.client");
        let err = String::from_utf8_lossy(&out.stderr).to_string();
        rig.stop();
        let played = Played::new(&rig.output());
        let heard: u64 = played.runs.iter().map(|r| r.3).sum();
        let at = |what: &str| core.find(what).unwrap_or_else(|| panic!("{tag}: no \"{what}\": {core}"));
        let (stopped, detached, started, restarted) =
            (at("the player's clock stopped"), at("renderer detached"), at("timed start"), at("the player's clock restarted"));
        let (lost, dup, hole_at) = holes(&played);
        eprintln!("{tag}: {heard} frames heard on the backend, lost {lost} at {hole_at:?}, twice {dup}; write errors {}", log.write_errors);
        // the moment asked for was the moment reached: Off while the pause hold
        // holds the renderer's output (the stream then held on the backend
        // before the restart), or after the timed start
        if tag.starts_with("render_off_held") {
            assert!(stopped < detached && detached < started, "{tag}: Off came while paused: {core}");
            assert!(core.contains("the pause hold ends (the renderer detached)"), "{tag}: {core}");
            assert!(core.rfind("held at the clock's stop").is_some_and(|h| h > detached && h < started), "{tag}: held on the backend before the restart: {core}");
        } else {
            assert!(restarted < detached, "{tag}: Off came after the timed start: {core}");
        }
        // Off during the pause hold: on from the first frame not heard, none
        // lost, none twice (the renderer's held output, cut with it, was
        // never heard). Off after a timed start: the un-pause replayed
        // nothing, and the move to the backend keeps the timeline: taken over
        // in the same format (make before break), the player's next frame
        // placed where the renderer's last ends, none lost and none twice
        let leadin: u64 = text.lines().find_map(|l| l.split_whitespace().skip_while(|w| *w != "leadin").nth(1)?.parse().ok()).unwrap_or(0);
        if !tag.starts_with("render_off_held") {
            assert_eq!(leadin, 0, "{tag}: nothing replayed: {text}");
        }
        assert_eq!((lost, dup), (0, 0), "{tag}: content lost or played twice at the move");
        assert!(text.contains("timedstart"), "{tag}: the un-pause was answered: {text}");
        assert!(out.status.success() && !err.contains("no acknowledgement") && !err.contains("DEFECT"), "{tag}: {err}");
        assert!(!core.contains("DEFECT"), "{tag}: a safety net fired: {core}");
        assert_eq!(log.write_errors, 0, "{tag}: the player never stalled");
        assert!(core.contains("from the renderer"), "{tag}: the stream went to a backend: {core}");
        assert!(heard > 48_000, "{tag}: it plays on the backend after Off: {heard} frames");
    }
}

/// A renderer paced by its output as on the box (its delay held
/// at 384 frames, a block of 512 written each time it is down to that, the
/// delay read every millisecond, silence for what its input lacks) never
/// underruns: the engine's told delay never steps down past what a writer on
/// time sees (box 11-26: the renderer on the renderer route underran about once
/// in 44 s while its blocks took 1.5-3 ms of their 10.7). YSE_PACED_SECS
/// runs it longer.
#[test]
fn a_renderer_paced_by_its_output_never_underruns() {
    let fakes = vec![Fake { name: "yfake_a", ppm: 30.0, fifo: 128 }, Fake { name: "yfake_b", ppm: -20.0, fifo: 16 }];
    let core = &["--pcm", "hdmi=yfake_a", "--pcm", "surround71=yfake_b", "--fifo-frames", "hdmi=128", "--fifo-frames", "surround71=16"];
    let Some(mut rig) = Rig::new("render_paced", &fakes, core).rt() else { return };
    let mut stub = rig.stub_spawn("r", &["--lead-ms", "20", "--declared-ms", "100", "--codecs", "0x1bc", "--paced", "384", "--block", "512"]);
    wait_for(&rig, "core.log", "renderer attached", 1, 5);
    let secs = std::env::var("YSE_PACED_SECS").unwrap_or_else(|_| "20".into());
    let (out, _log) = rig.client("c", &[PCM, &["--seconds", &secs]].concat());
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let _ = stub.kill();
    let _ = stub.wait();
    rig.stop();
    let s = rig.read("r.stub");
    let underruns = s.matches("output underrun").count();
    eprintln!("paced renderer: {underruns} underrun(s) over {secs} s\n{}", s.lines().filter(|l| l.contains("underrun")).take(20).collect::<Vec<_>>().join("\n"));
    assert_eq!(underruns, 0, "{}", rig.read("holder.log"));
}

/// The box (two-listeners, renderer route, Virtual Sound On): at film starts
/// and stops Kodi's sink opens a stream, prepares it and drains it with
/// nothing written. Each such drain took 1127 ms (the renderer's declared
/// 127.2 ms + 1 s) or 1156 ms (156.5 + 1 s): the plugin's bound, d0 + 1 s,
/// 11 of 15 drains in one run, and the sink's open at a film start 1.1 s
/// with it. Here the same on the rig, the stand-in renderer declaring the
/// box's 127 ms: a drain right after the prepare (the film start), the
/// film's content and its own drain, then a stream opened and drained with
/// nothing written (the stop). A drain with nothing written has nothing to
/// play out: it ends at once (ALSA's own drain of a prepared PCM with an
/// empty buffer returns at once), well under the 10 ms the plugin says as a
/// slow step. The film's drain ends when its last frame is heard: the delay
/// told just before it, never sooner than the told delay's exactness on
/// this route (RENDER_EXACT_FRAMES) allows, and later only by the drain's
/// poll of the timeline (0.5 ms) and a wake-up's lateness on this host
/// (its kernel is PREEMPT_VOLUNTARY: 2.73 ms the worst measured for a FIFO
/// thread beside a build)
#[test]
fn a_drain_on_the_renderer_route_ends_when_the_last_frame_is_heard() {
    let Some(mut rig) = Rig::new("render_drain", &fakes(), CORE).rt() else { return };
    let mut stub = rig.stub_spawn("r", &["--lead-ms", "10", "--declared-ms", "127"]);
    wait_for(&rig, "core.log", "renderer attached", 1, 5);
    let (out, film) = rig.client("film", &[PCM, &["--seconds", "1.5", "--script", "0:drain"]].concat());
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let (out, idle) = rig.client("idle", &[PCM, &["--seconds", "0"]].concat());
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let _ = stub.kill();
    let _ = stub.wait();
    rig.stop();
    let drains: Vec<(i64, u64, f64)> = film.drains.iter().chain(&idle.drains).copied().collect();
    eprintln!("renderer route drains (told frames, written, ms): {drains:?}");
    assert_eq!(drains.len(), 3, "{drains:?}");
    let ms = |frames: f64| frames * 1000.0 / 48000.0;
    for &(told, written, took) in &drains {
        if written == 0 {
            assert!(took < 10.0, "a drain with nothing written took {took:.1} ms (told {told} frames)");
        } else {
            let heard = ms(told as f64);
            assert!(
                took >= heard - ms(RENDER_EXACT_FRAMES) && took <= heard + ms(RENDER_EXACT_FRAMES) + 0.5 + 2.73,
                "the film's drain took {took:.2} ms, its last frame told heard in {heard:.2} ms"
            );
        }
    }
}

/// what a told delay before the renderer's mapping is exact to, in frames,
/// on top of RENDER_EXACT_FRAMES: the core places the renderer's reads at
/// its declared latency from its own tick (1 ms, 48 frames), which sees a
/// read up to a tick after it came, half a tick off its middle, and a
/// renderer paced by its output reads in the pass after its level was
/// reached (its read-to-heard latency that much longer, up to half a pass of
/// its 1 ms either side of its mean)
const READ_TICK_FRAMES: f64 = 48.0;
/// the core's tick and the lateness it is allowed (engine.rs Config: tick_ns, core_late_ns):
/// a mapping the renderer published is in the told delay from this long after at the latest
const MAP_TAKEN_NS: u64 = 1_000_000 + 4_000_000;

/// The told delay's steps, sample to sample: the instant the next frame is
/// told heard (the delay call's middle plus the delay) moves by the frames
/// written between the two calls, nothing else, while the stream plays.
/// Each step (the later sample's instant, frames), and what it is exact to:
/// the two told delays' own exactness (`exact` of each instant) and the two
/// calls' lengths (the instant of each is its middle)
fn told_steps(log: &ClientLog, from: u64, to: u64, exact: impl Fn(u64) -> f64) -> Vec<(u64, f64, f64)> {
    let s: Vec<&DelaySample> = log.samples.iter().filter(|s| s.t1 >= from && s.t1 < to).collect();
    s.windows(2)
        .map(|w| {
            let rate = log.opens[w[0].open].0 as f64;
            let at = |x: &DelaySample| (x.t1 as f64 + x.t2 as f64) / 2.0 * rate / 1e9 + x.delay as f64;
            let step = at(w[1]) - at(w[0]) - (w[1].written as f64 - w[0].written as f64);
            let calls = ((w[0].t2 - w[0].t1) + (w[1].t2 - w[1].t1)) as f64 * rate / 2e9;
            (w[1].t1, step, exact(w[0].t1) + exact(w[1].t1) + calls)
        })
        .collect()
}

/// A film's start on the renderer route, the renderer slow to say when it
/// plays and its declared latency moving meanwhile, as the renderer at every
/// start on the box (batch 4): declared 127.2 ms, its
/// mapping about a second after its first read, 156.5 ms declared 0.5 to
/// 2 s in. Kodi syncs its clock from the first sample's delay on the
/// engine's device; the delay told then jumped by about the declared
/// latency a second in (ActiveAE: "average error -128.743587 above
/// threshold of 100", 128 ms of the film's audio skipped). The contract
/// (yse_shm.h): the told delay is the time until frame wpos is heard,
/// continuous, the renderer's latency counted from the first sample. Before
/// its mapping the delay told was its declared latency behind the frame it
/// last read, standing between two reads: it sawed by a read (+96, +96, -160
/// frames at the player's samples, the stand-in reading 256 frames at a time).
/// The stand-in is paced at 6096 frames, a read's mean frame heard 129.1 ms
/// after the read (the pace, half its block, the fake's FIFO: measured on the
/// rig), which it declares; at 600 ms it declares 156 ms (its output holding
/// no more: what a renderer declares for its next session is no move of this
/// one), its mapping from 1 s on
#[test]
fn a_start_on_a_renderer_slow_to_map_tells_a_continuous_delay() {
    let Some(mut rig) = Rig::new("render_start_told", &fakes(), CORE).rt() else { return };
    let mut stub = rig.stub_spawn(
        "r",
        &["--lead-ms", "10", "--declared-ms", "129.1", "--map-after-ms", "1000", "--declare-after-ms", "600:156", "--paced", "6096", "--block", "256", "--buffer", "16384"],
    );
    wait_for(&rig, "core.log", "renderer attached", 1, 5);
    let (out, log) = rig.client("c", &[PCM, &["--seconds", "4"]].concat());
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let _ = stub.kill();
    let _ = stub.wait();
    let core = rig.read("core.log");
    let stub_log = rig.read("r.stub");
    assert!(core.contains("on the renderer route"), "{core}");
    assert!(core.contains("latency 156.0 ms"), "{core}");
    let t_map = stub_at(&rig.dir, "r", "first mapping at");
    rig.stop();
    let played = Played::new(&rig.output());
    let t0 = log.samples.first().map_or(0, |s| s.t1);
    // A delay read before the mapping reads the reads' line; one read after the core took it,
    // the mapping. The core reads the stand-in's mapping at its next tick, which comes within a
    // tick and the lateness it is allowed (MAP_TAKEN_NS) after the stand-in published it: a
    // delay read in between still reads the line. Given the mapping's exactness from the
    // instant it was published, the step from the last read on the line (a read 30 us after
    // it, the core not ticked yet) to the first on the mapping was bound to 3.02 frames where
    // the line's own exactness allows 51: +3.76 failed it, whenever one of the delay reads, 50 ms
    // apart, fell into that window
    let exact = |t: u64| if t < t_map + MAP_TAKEN_NS { RENDER_EXACT_FRAMES + READ_TICK_FRAMES } else { RENDER_EXACT_FRAMES };
    let steps = told_steps(&log, t0 + 30_000_000, t0 + 3_000_000_000, exact);
    let worst = steps.iter().copied().max_by(|a, b| (a.1.abs() - a.2).partial_cmp(&(b.1.abs() - b.2)).unwrap()).unwrap();
    let part = |f: &dyn Fn(u64) -> bool| ClientLog { samples: log.samples.iter().copied().filter(|s| s.t1 > t0 + 30_000_000 && f(s.t1)).collect(), opens: log.opens.clone(), ..Default::default() };
    let (before, after) = (part(&|t| t < t_map + MAP_TAKEN_NS), part(&|t| t >= t_map + MAP_TAKEN_NS));
    let (eb, ea) = (delay_errors(&played, &before, clamp_of(&before)), delay_errors(&played, &after, clamp_of(&after)));
    let (lost, dup, at) = holes(&played);
    eprintln!(
        "start: {} steps over the first 3 s, the worst {:+.2} frames at {:.1} ms (exact to {:.2}); the mapping from {:.1} ms; told against heard before it {}, after it {}; lost {lost} in {at:?}, twice {dup}",
        steps.len(),
        worst.1,
        (worst.0 - t0) as f64 / 1e6,
        worst.2,
        (t_map as f64 - t0 as f64) / 1e6,
        summary(&eb),
        summary(&ea),
    );
    for s in steps.iter().filter(|s| s.1.abs() > s.2) {
        eprintln!("  step {:+.2} frames at {:.1} ms (exact to {:.2})", s.1, (s.0 - t0) as f64 / 1e6, s.2);
    }
    eprintln!("core:\n{}\nstub:\n{}", core.lines().filter(|l| l.contains("renderer")).collect::<Vec<_>>().join("\n"), stub_log.lines().take(8).collect::<Vec<_>>().join("\n"));
    assert!(steps.len() >= 50 && eb.n >= 15 && ea.n >= 30, "{} {} {}", steps.len(), eb.n, ea.n);
    assert!(steps.iter().all(|s| s.1.abs() <= s.2), "a step of {:+.2} frames at {:.1} ms", worst.1, (worst.0 - t0) as f64 / 1e6);
    // before the mapping the renderer's latency is in the told delay, as declared
    assert!(eb.max_abs <= RENDER_EXACT_FRAMES + READ_TICK_FRAMES, "before the mapping: {}", summary(&eb));
    assert!(ea.p99_abs < RENDER_EXACT_FRAMES, "after the mapping: {}", summary(&ea));
    assert_eq!((lost, dup), (0, 0));
}

/// Exploration (soak 12-10): Virtual Sound Off at moments around a seek or a pause on the
/// renderer route; does the stream leave the renderer route at the detach?
#[test]
#[ignore]
fn explore_off_after_a_route_step() {
    let only = std::env::var("YSE_EXPLORE").ok();
    let mut cases = vec![];
    for keeps in ["iec"] {
        for (script, byes) in [
            ("1.0:spot:200", ["1100", "1400", "2000", "3500"]),
            ("1.0:stopt:300", ["1100", "1400", "1700", "3000"]),
            ("1.0:stopdrop:300", ["1100", "1400", "1700", "3000"]),
            ("1.0:flush", ["1020", "1100", "1400", "2500"]),
            ("1.0:stop:1500", ["1100", "1400", "2000", "2400"]),
        ] {
            for bye in byes {
                cases.push((keeps, script, bye));
            }
        }
    }
    for (keeps, script, bye) in cases {
        let tag = format!("explore_off_k{keeps}_{}_{bye}", script.replace([':', '.'], "_"));
        if only.as_ref().is_some_and(|o| !tag.contains(o.as_str())) {
            continue;
        }
        let Some(mut rig) = Rig::new(&tag, &fakes(), CORE).rt() else { return };
        let mut stub = rig.stub_spawn("r", &["--lead-ms", "40", "--declared-ms", "60", "--out", "yfake_b", "--paced", "384", "--paced-floor", "1", "--block", "512", "--bye-after-ms", bye, "--from-ring", "--keeps", "1", "--codecs", "0x1bc"]);
        wait_for(&rig, "core.log", "renderer attached", 1, 5);
        let page = rig.page.display().to_string();
        let start = rig.start_file().display().to_string();
        let (_out, log) = rig.client("c", &["--device", "yse_hdmi", "--mode", "eac3", "--seconds", "5", "--page", &page, "--start-file", &start, "--script", script]);
        let _ = stub.wait();
        let core = rig.read("core.log");
        rig.stop();
        let det = core.find("renderer detached");
        let moved = det.is_some_and(|d| core[d..].contains("from the renderer"));
        let stuck: Vec<&str> = core.lines().filter(|l| l.contains("Off not followed") || l.contains("no renderer to take it")).collect();
        eprintln!("RESULT {tag}: detached {} moved {moved} write_errors {} stuck {:?}", det.is_some(), log.write_errors, stuck.first());
    }
}

/// Exploration (box 12-10, 06:42): Kodi's GUI sounds with Virtual Sound On and no player: the
/// sink writes a click, drains and prepares, then nothing until the next click
#[test]
#[ignore]
fn explore_gui_sounds_on_the_renderer_route() {
    let script = std::env::var("YSE_GUI_SCRIPT").unwrap();
    for (tag, renderer) in [("explore_gui_direct", false), ("explore_gui_render", true)] {
        let Some(mut rig) = Rig::new(tag, &fakes(), CORE).rt() else { return };
        let mut stub = renderer.then(|| rig.stub_spawn("r", &["--lead-ms", "40", "--declared-ms", "60", "--out", "yfake_b", "--paced", "384", "--paced-floor", "1", "--block", "512", "--keeps", "1"]));
        if renderer {
            wait_for(&rig, "core.log", "renderer attached", 1, 5);
        }
        let (out, log) = rig.client("c", &[PCM, &["--seconds", "1.3", "--script", &script]].concat());
        if let Some(s) = stub.as_mut() {
            let _ = s.kill();
        }
        let core = rig.read("core.log");
        let err = String::from_utf8_lossy(&out.stderr).to_string();
        rig.stop();
        eprintln!("RESULT {tag}: write_errors {} err:\n{err}\nCORE:\n{}", log.write_errors, core.lines().filter(|l| !l.contains("tick lateness") && !l.contains("lead 10.000")).collect::<Vec<_>>().join("\n"));
    }
}
