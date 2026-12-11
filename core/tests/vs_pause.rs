// SPDX-License-Identifier: GPL-2.0-or-later
//! The renderer route's pause hold (Virtual Sound, engine/vshold.rs): Kodi
//! stops its clock while the renderer plays its stream. The renderer's own
//! output is held as a direct stream is (soft_hold.rs), the ring releases
//! nothing more, the renderer freezes (the stand-in: it reads nothing,
//! writes nothing and pauses its output, as the renderer does on a PAUSE). At
//! the restart the held output is placed as a direct stream's, the renderer
//! goes on, and the ring is released on from where it stopped, moved by the
//! time the clock stood. What the fakes played is the reference: the
//! stand-in plays the player's content unchanged, so its index is in it.
mod common;
use common::hold::*;
use common::*;
use std::time::{Duration, Instant};

fn fakes() -> Vec<Fake> {
    vec![Fake { name: "yfake_a", ppm: 30.0, fifo: 32 }, Fake { name: "yfake_b", ppm: -20.0, fifo: 16 }]
}
const CORE: &[&str] = &["--pcm", "hdmi=yfake_a", "--pcm", "surround71=yfake_b", "--fifo-frames", "hdmi=32", "--fifo-frames", "surround71=16"];
/// (`--ramp`: the stand-in renderer resamples by the rate asked, as a renderer does: its frames
/// read between two are read as places, `common::places`)
const PCM: &[&str] = &["--device", "yse", "--mode", "pcm", "--format", "s32", "--channels", "2", "--rate", "48000", "--ramp"];

/// what a told delay on the renderer route is exact to, in frames (render.rs)
const RENDER_EXACT_FRAMES: f64 = 1.5;

fn wait_for(rig: &Rig, file: &str, what: &str, secs: u64) {
    let t0 = Instant::now();
    while !rig.read(file).contains(what) {
        assert!(t0.elapsed() < Duration::from_secs(secs), "no '{what}' in {file}:\n{}", rig.read(file));
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// the stand-in renderer attached first (the player's stream goes to it from
/// its start), then the player with its script; (rig, the player's log, its text)
fn run_vs(tag: &str, secs: &str, script: &str, extra: &[&str], stub_extra: &[&str]) -> Option<(Rig, ClientLog, String)> {
    run_vs_core(tag, secs, script, extra, stub_extra, &[])
}

/// `run_vs`, the core with more arguments
fn run_vs_core(tag: &str, secs: &str, script: &str, extra: &[&str], stub_extra: &[&str], core_extra: &[&str]) -> Option<(Rig, ClientLog, String)> {
    run_vs_env(tag, secs, script, extra, stub_extra, core_extra, &[])
}

/// `run_vs_core`, the holder with an environment (its faults)
fn run_vs_env(tag: &str, secs: &str, script: &str, extra: &[&str], stub_extra: &[&str], core_extra: &[&str], holder_env: &[(&str, &str)]) -> Option<(Rig, ClientLog, String)> {
    run_vs_go(tag, secs, script, extra, stub_extra, core_extra, holder_env, &|_| {})
}

/// `run_vs_env`, the player's go given once `before_go` returns (the rig given)
#[allow(clippy::too_many_arguments)]
fn run_vs_go(tag: &str, secs: &str, script: &str, extra: &[&str], stub_extra: &[&str], core_extra: &[&str], holder_env: &[(&str, &str)], before_go: &dyn Fn(&Rig)) -> Option<(Rig, ClientLog, String)> {
    let mut rig = Rig::new_with_holder_env(tag, &fakes(), &[CORE, core_extra].concat(), holder_env).rt()?;
    let page = rig.page.display().to_string();
    let start = rig.start_file().display().to_string();
    let mut stub = rig.stub_spawn("r", &[&["--lead-ms", "10", "--declared-ms", "20"], stub_extra].concat());
    wait_for(&rig, "core.log", "renderer attached", 5);
    let mut args: Vec<&str> = PCM.to_vec();
    args.extend_from_slice(&["--seconds", secs, "--page", &page, "--settle-after", "0.3", "--script", script, "--start-file", &start]);
    args.extend_from_slice(extra);
    let (out, log) = rig.client_go_after("c", &args, &[], &|| before_go(&rig));
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    let text = rig.read("c.client");
    let _ = stub.kill();
    let _ = stub.wait();
    rig.stop();
    assert!(out.status.success(), "{tag}: {err}");
    assert_eq!((log.write_errors, log.negative), (0, 0), "{tag}");
    Some((rig, log, text))
}

/// the stand-in's log: when it paused and resumed (raw ns), and its snd_pcm_pause results
fn stub_pauses(rig: &Rig) -> Vec<(String, u64, i32)> {
    rig.read("r.stub")
        .lines()
        .filter_map(|l| {
            let w: Vec<&str> = l.split_whitespace().collect();
            matches!(w.first(), Some(&"paused") | Some(&"resumed")).then(|| (w[0].to_string(), w[2].parse().unwrap(), w.last().unwrap().parse().unwrap()))
        })
        .collect()
}

/// A pause on the renderer route, Kodi's snd_pcm_pause 140 ms (60 ms, its
/// caching pause) after its clock stops: the sound stops with the clock, as
/// on the direct route; nothing is lost or played twice; the content stands
/// where it stood on the clock before; while stopped the player is told what
/// its next frame takes on the stopped clock, and after the restart every
/// frame is heard when the told delay says
#[test]
fn a_pause_on_the_renderer_route_stops_the_sound_at_the_clock_stop() {
    for (tag, late) in [("vs_pause_140", "140"), ("vs_pause_caching_60", "60")] {
        let Some((rig, log, text)) = run_vs(tag, "3", "1.5:stop:600", &["--late-ms", late], &[]) else { return };
        let core = rig.read("core.log");
        let (_, _, errs) = pause_log(&text);
        assert!(errs.iter().all(|&e| e == 0), "{errs:?}");
        assert!(core.contains("renderer route: held at the clock's stop"), "{core}");
        assert!(core.contains("released (the clock restarted)"), "{core}");
        let p = stub_pauses(&rig);
        assert_eq!(p.iter().map(|x| (x.0.as_str(), x.2)).collect::<Vec<_>>(), vec![("paused", 0), ("resumed", 0)], "{tag}: the renderer froze once and went on");
        let played = Played::new(&rig.output());
        assert_eq!(content_holes(&played), (0, 0), "{tag}: every frame once, in order");
        let clock = Clock::from_log(&text);
        let (t_stop, t_restart) = clock.stops[0];
        let (heard, told) = pcm_heard(&played, &log, 0);
        let h = assess(&heard, &clock, &told, 48000.0);
        // after the restart: every frame heard when told
        let (n, p99, worst) = time_errors(&played, &log, |t| t as f64 > t_restart + 50e6);
        eprintln!(
            "{tag}: sound until {:.2} ms after the stop, back {:+.2} ms from the restart; content moved {:+.3} ms on the clock; told while stopped worst {:+.2} frames ({} samples); after the restart {n} samples p99 {p99:.2} max {worst:.2} frames; renderer paused {:.2} ms after the stop, resumed {:.2} ms after the restart",
            h.tail_ms,
            h.back_ms,
            h.moved_ms,
            h.held_told_worst,
            h.held_told_n,
            (p[0].1 as f64 - t_stop) / 1e6,
            (p[1].1 as f64 - t_restart) / 1e6
        );
        assert!(h.tail_ms < TAIL_MS, "{tag}: the sound went on {:.2} ms after the stop", h.tail_ms);
        assert!(h.moved_ms.abs() < 0.5, "{tag}: the content moved {:.3} ms on the clock", h.moved_ms);
        let pad = hold_pad(&rig.read("holder.log"));
        assert!(h.told_while_stopped_ok(pad, 2.0), "{tag}: told while stopped off by {:.1} to {:.1} frames (the pad {pad:.1})", h.held_told_lo, h.held_told_hi);
        assert!(n > 20 && worst < RENDER_EXACT_FRAMES, "{tag}: told after the restart: {n} samples, worst {worst:.2} frames");
        assert_eq!(played.inner_underrun, 0, "{tag}: no silence fill inside the stream");
    }
}

/// a seek while the renderer route is held: the drop, the flush mark, new
/// content at the restart. The hold ends as a cut (the route measures its
/// renderer again after a seek, which needs the output running): what the
/// renderer's output held never plays, the new content does, and every
/// delay told after the restart is when its frame is heard
#[test]
fn a_seek_during_the_renderer_routes_hold_cuts_what_is_held() {
    let Some((rig, log, text)) = run_vs("vs_seek", "3", "1.5:stopdrop:600", &["--late-ms", "140"], &[]) else { return };
    let core = rig.read("core.log");
    let played = Played::new(&rig.output());
    let clock = Clock::from_log(&text);
    let (t_stop, t_restart) = clock.stops[0];
    let late0 = played.runs.iter().filter(|r| r.0 == 0).filter_map(|r| played.time_of(r.2 + r.3 - 1)).fold(f64::MIN, f64::max);
    let seg1: u64 = played.runs.iter().filter(|r| r.0 == 1).map(|r| r.3).sum();
    let (n, p99, worst) = time_errors(&played, &log, |t| t as f64 > t_restart + 50e6);
    eprintln!(
        "vs seek while held: seg 0 last heard {:.2} ms after the stop; {seg1} frames after the seek; told after the restart {n} samples p99 {p99:.2} max {worst:.2} frames",
        (late0 - t_stop) / 1e6
    );
    assert!(core.contains("the pause hold cut (a cut on the player's stream (a seek))"), "{core}");
    assert!(late0 - t_stop < TAIL_MS * 1e6, "a held frame played after the seek");
    assert!(seg1 > 48000, "{seg1}");
    assert!(n > 20 && worst < RENDER_EXACT_FRAMES, "told after the seek: {n} samples, worst {worst:.2}");
}

/// The clock stopped and no pause comes, the sink writing content longer
/// than the ring holds (3 s): said loudly, the hold ends and the content
/// plays from the hold point, nothing dropped, the player's writes never
/// stop and its pointer keeps the real-time pace
#[test]
fn a_long_hold_overflowing_with_content_ends_it_and_drops_nothing() {
    let Some((rig, log, text)) = run_vs("vs_over_real", "7", "1.0:stopw:4000", &[], &[]) else { return };
    let core = rig.read("core.log");
    let clock = Clock::from_log(&text);
    let (a, b) = clock.stops[0];
    let w_at = |t: f64| log.samples.iter().filter(|s| (s.t1 as f64) <= t).map(|s| s.written).max().unwrap_or(0) as f64;
    let wrote = w_at(b) - w_at(a);
    let played = Played::new(&rig.output());
    let mut worst = 0u64;
    for w in log.samples.windows(2) {
        worst = worst.max(w[1].t1.saturating_sub(w[0].t2));
    }
    eprintln!(
        "vs overflow with content: wrote {wrote} frames in {:.3} s ({:.3} x real time); holes {:?}; longest wait between two delays {:.1} ms",
        (b - a) / 1e9,
        wrote / ((b - a) / 1e9 * 48000.0),
        content_holes(&played),
        worst as f64 / 1e6
    );
    assert!(core.contains("PAUSE HOLD OVERFLOW (renderer route)"), "{core}");
    assert!(core.contains("released (the player's content overflowed the ring)"), "{core}");
    assert_eq!(content_holes(&played), (0, 0), "nothing dropped");
    assert!(wrote < ((b - a) / 1e9 * 48000.0 + 9600.0) * 1.02, "the pointer ran ahead of the real-time rate");
    assert!(worst < 200_000_000, "{worst}");
}

/// The clock stopped and no pause comes, the sink writing silence longer than
/// the ring holds: the silence past it is dropped (counted), the hold holds,
/// and after the restart every frame is heard when told
#[test]
fn a_long_hold_overflowing_with_silence_drops_only_the_silence() {
    let Some((rig, log, text)) = run_vs("vs_over_sil", "3", "1.0:stopz:4000", &[], &[]) else { return };
    let core = rig.read("core.log");
    let clock = Clock::from_log(&text);
    let (a, b) = clock.stops[0];
    let played = Played::new(&rig.output());
    let stats = core.lines().rfind(|l| l.contains("stream 0") && l.contains("dropped_frames")).unwrap_or("").to_string();
    let silence: f64 = text.lines().find(|l| l.starts_with("# clockstart")).and_then(|l| l.split_whitespace().nth(4)).unwrap().parse().unwrap();
    let (n, _, worst) = time_errors(&played, &log, |t| t as f64 > b + 50e6);
    eprintln!("vs overflow with silence: {silence} frames of silence written in {:.3} s; holes {:?}; {stats}; told after the restart {n} samples max {worst:.2}", (b - a) / 1e9, content_holes(&played));
    assert!(!core.contains("PAUSE HOLD OVERFLOW"), "{core}");
    assert!(core.contains("released (the clock restarted)"), "{core}");
    assert!(!stats.contains("dropped_frames: 0,"), "the silence past the ring was dropped: {stats}");
    // the silence takes its frames' places in the client's content count
    // (the stand-in's index), so the one hole is the silence written: no
    // content lost
    assert!(holes_are_the_silence(content_holes(&played), silence as u64), "{:?} for {silence}", content_holes(&played));
    assert!(silence < ((b - a) / 1e9 * 48000.0 + 9600.0) * 1.02, "the pointer ran ahead of the real-time rate");
    assert!(n > 10 && worst < RENDER_EXACT_FRAMES, "{n} {worst}");
}

/// The renderer's own output paused through a hold longer than its plugin's stall bound
/// (2.018 s for its 1920-frame ring): the time paused is no stall. The stand-in reads its
/// output's pointer just before its snd_pcm_pause(1) and just after its snd_pcm_pause(0)
/// (--pointer-at-pause), and the holder acts on the release 5 ms late
/// (YSE_HOLDER_FAULT=late-release), so the read after the resume finds the output still held.
/// The order the rig under load met by chance (12-06, in
/// `a_long_hold_overflowing_with_silence_drops_only_the_silence`): the plugin counted the
/// 4.0 s paused, said "DEFECT: the engine took nothing from this stream" and put the output in
/// XRUN; the stand-in prepared it again and what it held was cut. The order needs the engine
/// to take nothing of the output between the two reads; a stand-in preempted between its
/// first read and its pause (under load: the core took 50 frames there once in 20 runs) misses
/// it, so the run is made again until it is met, at most 5 times. Every run: nothing is cut,
/// the one hole is the silence the player wrote, as in the unforced test
#[test]
fn a_renderers_output_paused_longer_than_the_stall_bound_is_no_stall() {
    let tag = "vs_paused_bound";
    let mut met = 0;
    for attempt in 0..5 {
        let Some((rig, _log, text)) = run_vs_env(tag, "3", "1.0:stopz:4000", &[], &["--pointer-at-pause"], &[], &[("YSE_HOLDER_FAULT", "late-release:5000")]) else { return };
        let stub = rig.read("r.stub");
        let stub_err = rig.read("r.stub.stderr");
        let core = rig.read("core.log");
        let silence: f64 = text.lines().find(|l| l.starts_with("# clockstart")).and_then(|l| l.split_whitespace().nth(4)).unwrap().parse().unwrap();
        let played = Played::new(&rig.output());
        let holes = content_holes(&played);
        let p: Vec<&str> = stub.lines().filter(|l| l.starts_with("pointer at")).collect();
        eprintln!("{tag} run {attempt}: {p:?}; {silence} frames of silence written; holes {holes:?}");
        assert_eq!(p.len(), 2, "{tag}: {stub}");
        assert!(!stub_err.contains("DEFECT"), "{tag}: {stub_err}");
        assert!(!stub.contains("output underrun"), "{tag}: {stub}");
        assert!(core.contains("released (the clock restarted)"), "{core}");
        assert!(holes_are_the_silence(holes, silence as u64), "{tag}: only the silence written is a hole: {holes:?} for {silence}");
        // the order forced: the engine took nothing of the output between the two reads (an
        // xrun at the second says no room, -32)
        let avail = |l: &str| l.split("avail ").nth(1).and_then(|r| r.split_whitespace().next()).and_then(|v| v.parse::<i64>().ok()).unwrap();
        if avail(p[1]) == avail(p[0]) || avail(p[1]) == -32 {
            met += 1;
            break;
        }
    }
    assert_eq!(met, 1, "{tag}: the engine took the output between the reads in 5 runs");
}

/// The renderer's output started over at the hold's release (dropped and prepared again right
/// after its RESUME: a new generation, what it held gone), as the stand-in recovering from the
/// xrun its plugin said there did on the rig under load (12-06), the holder acting on the
/// release 20 ms late (YSE_HOLDER_FAULT=late-release) so the start-over comes before the
/// release is placed. The stop's frame then never plays, and the output's client frames count
/// from the new generation's start: no place of the release. Read as one, it ran a frame later
/// with each frame of the holder's silence fill under the empty output, the release clock
/// waiting on it at every tick: the renderer was fed nothing more and the player's stream was
/// never read again (on the rig its write blocked until the 120 s timeout). The player's
/// content plays on to its end, every frame of it once, but what the output held
#[test]
fn a_renderer_output_started_over_at_the_release_is_fed_on() {
    let tag = "vs_restart_out";
    let Some((rig, _log, text)) = run_vs_env(tag, "3", "1.0:stop:600", &["--late-ms", "140"], &["--restart-at-resume"], &[], &[("YSE_HOLDER_FAULT", "late-release:20000")]) else { return };
    let core = rig.read("core.log");
    let stub = rig.read("r.stub");
    let played = Played::new(&rig.output());
    let written: u64 = text.lines().filter(|l| l.starts_with("d ")).filter_map(|l| l.split_whitespace().nth(4)?.parse().ok()).max().unwrap_or(0);
    let last = played.runs.iter().filter(|r| r.0 == 0).map(|r| r.1 as u64 + r.3).max().unwrap_or(0);
    let (lost, dup) = content_holes(&played);
    eprintln!("{tag}: the player wrote {written} frames, the last heard {last}; holes {lost} lost, {dup} doubled");
    assert!(stub.contains("output started over at resume"), "{stub}");
    assert!(core.contains("the renderer's output started over before the release was placed"), "{core}");
    assert!(written >= 144000 && last + 9600 >= written, "{tag}: the player's content stopped at {last} of {written}");
    assert_eq!(dup, 0, "{tag}: nothing doubled");
    // lost: what the output held when it started over, no more than its ring and the DMA hold
    assert!(lost > 0 && lost < 1920 + 768, "{tag}: {lost} lost");
}

/// The renderer on its own device that does not pause (no pause hold: one that pauses holds its
/// own output, below), the player paused 3 s and resumed, with Kodi's own restart and with a
/// timed one. The renderer reads on through the pause and plays out all that was released, its
/// lead with it. The release clock went on at the real-time rate from where the player's
/// content stopped, so the lead (released ahead of what the renderer has read) never came back:
/// on the box (12-07, S/PDIF, TrueHD) the renderer starved once at every resume ("101.3 ms since
/// a read was published"), going on in the session that ran dry with no prime. The release
/// clock now stops when the content has run out and the renderer has read it all; at the
/// content's return the ring is cut where the renderer has read (nothing of the programme
/// dropped: every frame once) and the clock starts again with the lead, as at a start, the
/// renderer starting over. Measured from every release (YSE_CORE_RELEASE_TRACE): the restart's
/// first release reaches the lead past where the content stopped
#[test]
fn a_renderer_on_its_own_device_has_its_lead_again_after_a_resume() {
    for (tag, script) in [("vs_own_resume", "1.5:stop:3000"), ("vs_own_resume_t", "1.5:stopt:3000")] {
        let Some(mut rig) = Rig::new(tag, &fakes(), CORE).rt() else { return };
        rig.reap_core();
        let trace = rig.dir.join("release.trace").display().to_string();
        rig.start_core_env(&[("YSE_CORE_RELEASE_TRACE", &trace)]);
        let page = rig.page.display().to_string();
        let start = rig.start_file().display().to_string();
        let mut stub = rig.stub_spawn("r", &["--lead-ms", "40", "--declared-ms", "60", "--out", "yfake_b", "--paced", "384", "--paced-floor", "1", "--block", "512", "--no-pause"]);
        wait_for(&rig, "core.log", "renderer attached", 5);
        let args = [PCM, &["--seconds", "6", "--page", &page, "--settle-after", "0.3", "--script", script, "--start-file", &start, "--late-ms", "140"]].concat();
        let (out, _log) = rig.client_go_after("c", &args, &[], &|| {});
        let text = rig.read("c.client");
        let _ = stub.kill();
        let _ = stub.wait();
        let core = rig.read("core.log");
        let stubl = rig.read("r.stub");
        rig.stop();
        assert!(out.status.success(), "{tag}");
        // the renderer started over at the resume: one cut, at what it had read
        let cuts: Vec<&str> = stubl.lines().filter(|l| l.starts_with("cut to")).collect();
        let played = Played::new(&rig.output());
        eprintln!("{tag}: the renderer's cuts {cuts:?}; holes {:?}", content_holes(&played));
        assert_eq!(content_holes(&played), (0, 0), "{tag}: every frame once");
        assert!(core.contains("the renderer does not pause"), "{tag}: {core}");
        let stop: f64 = text.lines().find_map(|l| l.strip_prefix("# clockstop ").and_then(|v| v.trim().parse().ok())).unwrap();
        let rels: Vec<(f64, f64, f64)> = rig
            .read("release.trace")
            .lines()
            .filter_map(|l| {
                let w: Vec<&str> = l.split_whitespace().collect();
                Some((w.get(1)?.parse().ok()?, w.get(2)?.parse().ok()?, w.get(6)?.parse().ok()?))
            })
            .collect();
        // the restart: the first release past what was released at the stop's end, and how
        // far it reaches at once past that (the lead: 40 ms, 1920 frames)
        let at_stop = rels.iter().filter(|x| x.0 < stop + 1.0e9).map(|x| x.1).fold(0.0, f64::max);
        let first = rels.iter().find(|x| x.0 > stop && x.1 > at_stop).map(|x| x.1).unwrap();
        eprintln!("{tag}: at the restart {:.0} frames released at once past the stop's {at_stop:.0}", first - at_stop);
        assert!(first - at_stop >= 1920.0, "{tag}: the restart released {:.0} frames at once, not the lead's 1920", first - at_stop);
        // and the renderer started over there: a cut where the content had stopped, all read
        let at = format!("cut to {} ", at_stop as u64);
        assert!(cuts.iter().any(|c| c.starts_with(&at)), "{tag}: no cut at {at_stop} for the renderer to start over: {cuts:?}");
        assert!(core.contains("the renderer starts over with its lead"), "{tag}: {core}");
    }
}

/// The timed start's un-pause on the renderer route: the renderer's held
/// output goes on from its first held frame, then the renderer from its
/// frozen state, nothing played again; the player's clock reads its stop at
/// at_ns, when that frame plays. Everything plays once, in order; the content
/// keeps its place on the clock; the sound had stopped at the stop and comes
/// back at at_ns (Olivier, 12-07: an ordinary un-pause replays no lead-in)
#[test]
fn an_unpause_with_the_timed_start_goes_on_from_the_renderers_held_output() {
    let tag = "vs_tstart";
    let Some((rig, log, text)) = run_vs(tag, "3", "1.5:stopt:600", &["--late-ms", "140"], &[]) else { return };
    let core = rig.read("core.log");
    let (seq, at, n, ms) = timed_log(&text).unwrap_or_else(|| panic!("{tag}: no timed start: {text}"));
    assert_eq!(seq, 1);
    assert!(core.contains("renderer route: timed start 1"), "{core}");
    let played = Played::new(&rig.output());
    let (lost, dup) = content_holes(&played);
    let clock = Clock::from_log(&text);
    let (heard, told) = pcm_heard(&played, &log, 0);
    let h = assess(&heard, &clock, &told, 48000.0);
    let back: Vec<u64> = played.back();
    let t_stop = clock.stops[0].0;
    let tail = heard.iter().filter(|x| x.0 < at - 5e6).map(|x| x.0).fold(f64::MIN, f64::max);
    let came = heard.iter().filter(|x| x.0 > t_stop + 50e6).map(|x| x.0).fold(f64::MAX, f64::min);
    let (tn, _, tworst) = time_errors(&played, &log, |t| t as f64 > at + 50e6);
    eprintln!(
        "{tag}: lead-in {n} frames ({ms} ms); lost {lost}, twice {dup}, jumps back {back:?}; content moved {:+.3} ms; sound until {:.2} ms after the stop, back {:+.2} ms from at_ns; told after at_ns {tn} samples max {tworst:.2}",
        h.moved_ms,
        (tail - t_stop) / 1e6,
        (came - at) / 1e6
    );
    assert_eq!((ms, n), (0, 0), "{tag}: nothing replayed");
    assert_eq!((lost, dup), (0, 0), "{tag}: every frame once");
    assert!(back.is_empty(), "{tag}: the content went back {back:?}");
    assert!(h.moved_ms.abs() < 0.5, "{tag}: the content moved {:.3} ms on the clock", h.moved_ms);
    assert!((tail - t_stop) / 1e6 < TAIL_MS, "{tag}: the sound went on {:.2} ms after the stop", (tail - t_stop) / 1e6);
    assert!(((came - at) / 1e6).abs() < TAIL_MS, "{tag}: the sound came back {:+.2} ms from at_ns", (came - at) / 1e6);
    assert!(tn > 20 && tworst < RENDER_EXACT_FRAMES, "{tag}: told after the restart: {tn} samples, worst {tworst:.2}");
}

/// The renderer route's timed start on the display's grid, as the direct
/// route's (soft_hold.rs): Kodi puts its clock's stop on at_ns, the display
/// draws on its refresh grid. On the box (batch 2, run p5) at_ns came 510 ms
/// after the un-pause asked, whatever the grid: 510 ms is 12 refreshes of a
/// 23.976 Hz display and 9.5 ms, and the picture moved 9 to 10.5 ms against
/// the clock at every pause (delta_drv +1.8, -9.1, -17.9, -27.9, -38.0 ms),
/// the audio staying on the clock
#[test]
fn a_timed_unpause_on_the_renderer_route_lands_the_clock_on_the_display_grid() {
    for (tag, given) in [("vs_tstart_grid", "0"), ("vs_tstart_grid_given", "1")] {
        let Some((_rig, _log, text)) = run_vs(tag, "3", "1.5:stopt:600", &["--late-ms", "140", "--refresh-ms", "41.708", "--start-grid", given], &[]) else { return };
        let (_, at, n, ms) = timed_log(&text).unwrap_or_else(|| panic!("{tag}: no timed start: {text}"));
        let stop: f64 = text.lines().find_map(|l| l.strip_prefix("# clockstop ").and_then(|v| v.trim().parse().ok())).unwrap();
        let p = 41.708e6;
        let r = (at - stop) % p;
        let off = r.min(p - r) / 1e6;
        eprintln!("{tag}: at_ns {:.3} ms after the stop: {:.3} refreshes, off the grid {off:.3} ms; lead-in {n} frames ({ms} ms)", (at - stop) / 1e6, (at - stop) / p);
        assert!(off < 0.1, "{tag}: at_ns {off:.3} ms off the display's grid");
        assert_eq!(n, 0, "{tag}: nothing replayed");
    }
}

/// the player closes while the renderer route is held (Kodi's stop): what
/// the renderer's output held never plays, and the next stream plays
#[test]
fn a_stop_during_the_renderer_routes_hold_cuts_what_is_held() {
    let Some(mut rig) = Rig::new("vs_close", &fakes(), CORE).rt() else { return };
    let page = rig.page.display().to_string();
    let mut stub = rig.stub_spawn("r", &["--lead-ms", "10", "--declared-ms", "20"]);
    wait_for(&rig, "core.log", "renderer attached", 5);
    let (out, _) = rig.client("c", &[PCM, &["--seconds", "3", "--page", &page, "--script", "1.5:stopclose:400", "--late-ms", "140"]].concat());
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let text = rig.read("c.client");
    let clock_stop: f64 = text.lines().find(|l| l.starts_with("# clockstop")).unwrap().split_whitespace().nth(2).unwrap().parse().unwrap();
    let (out2, _) = rig.client("c2", &[PCM, &["--seconds", "1", "--seg", "1", "--page", &page]].concat());
    assert!(out2.status.success(), "{}", String::from_utf8_lossy(&out2.stderr));
    let core = rig.read("core.log");
    let _ = stub.kill();
    let _ = stub.wait();
    rig.stop();
    let played = Played::new(&rig.output());
    let late0 = played.runs.iter().filter(|r| r.0 == 0).filter_map(|r| played.time_of(r.2 + r.3 - 1)).fold(f64::MIN, f64::max);
    let next: u64 = played.runs.iter().filter(|r| r.0 == 1).map(|r| r.3).sum();
    eprintln!("vs stop while held: seg 0 last heard {:.2} ms after the stop; the next stream played {next}", (late0 - clock_stop) / 1e6);
    assert!(core.contains("the pause hold cut"), "{core}");
    assert!(late0 - clock_stop < TAIL_MS * 1e6, "a held frame played after the stop");
    assert!(next > 40000, "{next}");
}

/// Eight pauses on the renderer route, each release acted on a whole core tick
/// after its restart (YSE_HOLDER_FAULT=late-release:1000: a restart the core
/// saw on the page at the end of its tick, the worst one comes). Where the
/// first held frame can go at the earliest moves with the DMA pointer's phase
/// (36 to 79 frames past the driver point on the rig), so a release told with
/// only what was heard past its stop came 2 to 5 frames late now and then (the
/// rig 12-06: "+2.8", "+4.5 frames placed", every delay told while stopped
/// that much early); told with what a release can place, none does.
/// The release places the first held frame where the clock puts it, the pad told while stopped
/// no part of it (hold_end): a release acted on that late comes as late as it really is and no
/// later (0.02 ms on the rig), and the delay told while stopped is long by the pad at most, never
/// short (before, placed with the pad: never late, the content later by the whole pad)
#[test]
fn releases_acted_on_late_place_the_first_held_frame_where_it_was_told() {
    let tag = "vs_late_release";
    let script = "0.8:stop:300,1.8:stop:300,2.8:stop:300,3.8:stop:300,4.8:stop:300,5.8:stop:300,6.8:stop:300,7.8:stop:300";
    let Some((rig, log, text)) = run_vs_env(tag, "9", script, &["--late-ms", "140"], &[], &[], &[("YSE_HOLDER_FAULT", "late-release:1000")]) else { return };
    let holder = rig.read("holder.log");
    let played = Played::new(&rig.output());
    assert_eq!(content_holes(&played), (0, 0), "{tag}: every frame once, in order");
    let clock = Clock::from_log(&text);
    let (_, told) = pcm_heard(&played, &log, 0);
    // each hold's delays told while stopped against when the frame written next was heard
    let mut worst: Vec<f64> = Vec::new();
    for &(t_stop, t_restart) in &clock.stops {
        let w = told
            .iter()
            .filter(|x| x.0 > t_stop + TAIL_MS * 1e6 && x.0 < t_restart)
            .map(|&(t, th, d, _)| d as f64 - (clock.at(th) - clock.at(t)) * 48000.0 / 1e9)
            .fold(0.0f64, |m, e| if e.abs() > m.abs() { e } else { m });
        worst.push(w);
    }
    // each hold's pad, in order (the holder's "frames of pad for what a release can place")
    let pads: Vec<f64> = holder.lines().filter(|l| l.contains("held at the clock's stop:")).map(hold_pad).collect();
    let late: Vec<f64> = holder.lines().filter_map(|l| l.split("released ").nth(1)?.strip_suffix(" ms late for the clock's restart")?.parse().ok()).collect();
    eprintln!("{tag}: {} holds, told while stopped worst per hold {worst:.2?}, pads {pads:.1?}; releases late (ms) {late:?}", clock.stops.len());
    assert_eq!(clock.stops.len(), 8, "{tag}: {:?}", clock.stops);
    assert_eq!(pads.len(), 8, "{tag}: {holder}");
    // acted on 1 ms after the restart: never later than that
    assert!(late.iter().all(|&l| l <= 1.0), "{tag}: a release later than it was acted on: {late:?}");
    assert!(worst.iter().zip(&pads).all(|(&e, &p)| e > -2.0 && e < p + 2.0), "{tag}: told while stopped off: {worst:.2?} (pads {pads:.1?})");
}

/// (released, heard) of the renderer route's ring in the core's report
/// lines (every second), with the instant order they came in. A report with
/// all the player wrote released is none of the renderer's level: the
/// release stands at the stream's end, and what it held plays out (the rig
/// under load 12-07, a report 1 s after the last ones fell in the
/// drain: "held 902 before the stop, 802 after the restart", there
/// written 144000 released 144000)
fn ring_reports(core: &str) -> Vec<(f64, f64)> {
    core.lines()
        .filter(|l| l.contains("renderer route: written"))
        .filter_map(|l| {
            let written: f64 = l.split("written ").nth(1)?.split_whitespace().next()?.parse().ok()?;
            let rel: f64 = l.split("released ").nth(1)?.split_whitespace().next()?.parse().ok()?;
            let heard: f64 = l.split("heard Some(").nth(1)?.split(')').next()?.parse().ok()?;
            (rel < written).then_some((rel, heard))
        })
        .collect()
}

/// The restart published 30 ms after the instant it stamps (a player that
/// stalled between its SetSpeed and the publish): the release cannot be
/// placed in the past, so the renderer's held output plays from when it
/// can; where it was placed is read back from the output's timeline and the
/// ring's timing moves with it. Every delay told after the restart is when
/// its frame is heard, nothing is lost or doubled, and the renderer is fed
/// as before the stop: it holds what it held then (released, not heard)
///
/// The player keeps its device open 1.1 s after its drain (--close-after-ms), so a report of the
/// core's always falls after its stream's end, where the release has nothing more to take: the
/// renderer's level is read from the reports before it
#[test]
fn a_restart_published_late_is_followed_where_the_release_took_effect() {
    let tag = "vs_late_restart";
    let Some((rig, log, text)) = run_vs(tag, "3", "1.5:stop:600", &["--late-ms", "140", "--restart-late-ms", "30", "--close-after-ms", "1100"], &[]) else { return };
    let core = rig.read("core.log");
    let played = Played::new(&rig.output());
    let clock = Clock::from_log(&text);
    let t_restart = clock.stops[0].1;
    let took: f64 = core
        .lines()
        .find_map(|l| l.split("the release took effect ").nth(1).and_then(|r| r.split(" ms").next()).and_then(|x| x.parse().ok()))
        .unwrap_or_else(|| panic!("{tag}: no correction said: {core}"));
    let (n, p99, worst) = time_errors(&played, &log, |t| t as f64 > t_restart + 80e6);
    let reps = ring_reports(&core);
    let held: Vec<f64> = reps.iter().map(|(r, h)| r - h).collect();
    eprintln!("{tag}: the release took effect {took:+.2} ms from where it was asked; told after the restart {n} samples p99 {p99:.2} max {worst:.2} frames; holes {:?}; the renderer held (released, not heard) {held:?} frames", content_holes(&played));
    assert!(took > 25.0 && took < 40.0, "{tag}: {took}");
    assert_eq!(content_holes(&played), (0, 0), "{tag}");
    assert!(n > 20 && worst < RENDER_EXACT_FRAMES, "{tag}: told after the restart: {n} samples, worst {worst:.2}");
    // before the stop and after the restart: the same within a millisecond
    assert!(held.len() >= 3, "{reps:?}");
    let (before, after) = (held[0], *held.last().unwrap());
    assert!((after - before).abs() < 48.0, "{tag}: the renderer held {before} frames before the stop, {after} after the restart");
}

/// the renderer's capture-paced player turned linked in the hold for a second
/// listener holds this many frames more input (its prime and a block)
const DEEPEN: u64 = 5312;

/// The told delays' mean over [a, b) (raw ns), the client's own clean
/// samples, less what each found still in the player's own ring (its buffer
/// less snd_pcm_avail): what the engine and the renderer hold ahead of the
/// driver point. The player's ring is full after each write but for where
/// its wakeup fell (the plugin wakes it every half period taken: up to 1200
/// frames here), which the told delay alone carries
fn ahead_mean(log: &ClientLog, a: f64, b: f64) -> (f64, usize) {
    let buffer = log.opens[0].4 as i64;
    let v: Vec<f64> = log
        .samples
        .iter()
        .filter(|s| (s.t1 as f64) >= a && (s.t1 as f64) < b && s.seg == 0 && (s.t2 - s.t1) < 20_000)
        .filter_map(|s| Some((s.delay - (buffer - s.avail?)) as f64))
        .collect();
    (v.iter().sum::<f64>() / v.len().max(1) as f64, v.len())
}

/// what the renderer holds (released, not heard), from the core's report lines: (instant order, frames)
fn renderer_held(core: &str) -> Vec<f64> {
    core.lines().filter(|l| l.contains("renderer route: written")).filter_map(|l| l.split("held Some(").nth(1)?.split(')').next()?.parse().ok()).collect()
}

/// The core's report lines on the renderer route, in order, and where the hold's
/// release fell among them: (written, released, held) of each, and the index of the
/// first report after the release ("the held output plays again")
fn render_reports(core: &str) -> (Vec<(f64, f64, f64)>, Option<usize>) {
    let num = |l: &str, k: &str| -> Option<f64> { l.split(k).nth(1)?.split_whitespace().next()?.trim_end_matches(',').parse().ok() };
    let (mut v, mut after) = (Vec::new(), None);
    for l in core.lines() {
        if l.contains("the held output plays again") {
            after.get_or_insert(v.len());
            continue;
        }
        if !l.contains("renderer route: written") {
            continue;
        }
        let held = l.split("held Some(").nth(1).and_then(|x| x.split(')').next()?.parse().ok());
        if let (Some(w), Some(r), Some(h)) = (num(l, "written "), num(l, "released "), held) {
            v.push((w, r, h));
        }
    }
    (v, after)
}

/// The renderer's level after the restart, once the hold's backlog is
/// released: what the core took of the player in the hold (a deepening's
/// frames, taken at once, among it) is released at the release clock after
/// the restart, the core taking no more of the player meanwhile, so a report
/// then reads the core's ring longer by what is left of it (on the rig 1083
/// frames 241 ms after the restart, 364 in another run; the next report on
/// the level). The core takes the player again once the backlog is out: the
/// first report after the release whose written count is past the report
/// before it, that one after the release too. Not past the last report
/// before the release: the hold takes what Kodi writes until its pause
/// lands (Kodi's snd_pcm_pause 140 ms after the clock's stop), and a report
/// before that reads less than the hold took. On the rig (1 run in about 7
/// loaded) the report 28.9 ms after the stop read 69247 written, the hold
/// took 75200, and the next report, 274 ms after the restart and inside the
/// 538 ms lead-in, read 75200, past 69247: held 26416 frames, the backlog,
/// against 1093 before the stop
fn renderer_held_released(core: &str) -> Option<f64> {
    let (v, after) = render_reports(core);
    let after = &v[after?..];
    after.windows(2).find(|w| w[1].0 > w[0].0).map(|w| w[1].2)
}

/// What the core makes of the stand-in's DEEPEN
#[derive(Clone, Copy, PartialEq, Debug)]
enum Answer {
    /// all of it released in the hold, then granted
    Granted,
    /// refused: the player wrote less and writes no more
    Refused,
    /// taken, but the hold ended before the grant was said: withdrawn
    Withdrawn,
}

/// One hold with the stand-in's DEEPEN, and its reference with none: (tag,
/// the script, the client's extra arguments, the core's, the answer
/// expected); the assertions every case shares. Returns the two runs' (core
/// log, client text, client log).
fn deepened(tag: &str, script: &str, client: &[&str], core_extra: &[&str], answer: Answer) -> Option<[(String, String, ClientLog); 2]> {
    deepened_with(tag, script, client, core_extra, &[], answer)
}

/// `deepened`, the stand-in given `stub_extra` too (`--deepen-after-ms`)
fn deepened_with(tag: &str, script: &str, client: &[&str], core_extra: &[&str], stub_extra: &[&str], answer: Answer) -> Option<[(String, String, ClientLog); 2]> {
    deepened_aimed(tag, script, client, core_extra, stub_extra, answer, false)
}

/// The core's once-a-second report (engine.rs, from its first tick on): the instant one
/// is seen landing in the rig's core.log (raw ns), waited for up to two periods
fn report_seen(rig: &Rig) -> u64 {
    let n = |r: &Rig| r.read("core.log").matches("tick lateness:").count();
    let (n0, t0) = (n(rig), Instant::now());
    while n(rig) == n0 {
        assert!(t0.elapsed() < Duration::from_secs(2), "no report from the core in 2 s");
        std::thread::sleep(Duration::from_millis(1));
    }
    yse_core::shm::now_raw_ns()
}

/// A client log's raw ns stamp of its first line starting `key`
fn stamp(text: &str, key: &str) -> f64 {
    let l = text.lines().find(|l| l.starts_with(key)).unwrap_or_else(|| panic!("no '{key}' in the client's log"));
    l[key.len()..].split_whitespace().next().unwrap().parse().unwrap()
}

/// `deepened_with`; `aimed`: the deepened run's player started so that the core's
/// report falls where the hold's last report before the release reads less than the
/// hold took and the first one after it falls in the backlog's release: from the
/// reference run, measured, the player's go to its clock's stop, and the window of
/// the report's phase past the stop that does it, from the release (the clock's
/// restart published) to a report period past Kodi's pause landing (reports one
/// period apart, so no report between them, or one before Kodi's pause landed), its
/// middle aimed at
#[allow(clippy::too_many_arguments)]
fn deepened_aimed(tag: &str, script: &str, client: &[&str], core_extra: &[&str], stub_extra: &[&str], answer: Answer, aimed: bool) -> Option<[(String, String, ClientLog); 2]> {
    const PERIOD: f64 = 1e9;
    let mut out = Vec::new();
    // (the reference's go to its clock's stop, the report's phase past the stop aimed at), ns
    let aim = std::cell::Cell::new(None::<(f64, f64)>);
    for (t, stub) in [(format!("{tag}_ref"), vec![]), (tag.to_string(), [&["--deepen", "5312"][..], stub_extra].concat())] {
        let deep = !stub.is_empty();
        let go_at = std::cell::Cell::new(0u64);
        let before_go = |rig: &Rig| {
            if let (true, Some((go_stop, x))) = (deep && aimed, aim.get()) {
                let rep = report_seen(rig) as f64;
                let now = yse_core::shm::now_raw_ns() as f64;
                let base = rep - go_stop - x;
                let go = base + ((now - base) / PERIOD).ceil() * PERIOD;
                std::thread::sleep(Duration::from_nanos((go - now).max(0.0) as u64));
            }
            go_at.set(yse_core::shm::now_raw_ns());
        };
        // a display of its own (23.976 Hz, its grid given): the timed start lands the
        // clock's restart on it, the two runs each on theirs
        let (rig, log, text) = run_vs_go(&t, "3.5", script, &[client, &["--log-avail", "--refresh-ms", "41.708", "--start-grid", "1"]].concat(), &stub, if deep { core_extra } else { &[] }, &[], &before_go)?;
        let core = rig.read("core.log");
        if aimed && !deep {
            let stop = stamp(&text, "# clockstop ");
            let (released, paused) = (stamp(&text, "# clockstart ") - stop, stamp(&text, "# held at ") - stop);
            aim.set(Some((stop - go_at.get() as f64, (released + PERIOD + paused) / 2.0)));
            eprintln!("{t}: the player's go {:.1} ms before its clock's stop; the window {:.1} .. {:.1} ms past the stop", (stop - go_at.get() as f64) / 1e6, released / 1e6, (PERIOD + paused) / 1e6);
        }
        if aimed && deep {
            // the reproduction reached: the first report after the release in the backlog
            // (the core's ring longer than at any report before) and past the last before it
            let (v, i) = render_reports(&core);
            let i = i.expect("the hold's release");
            let level = v[..i].iter().map(|r| r.0 - r.1).fold(f64::MAX, f64::min);
            assert!(i > 0 && i < v.len() && v[i].0 > v[i - 1].0 && v[i].0 - v[i].1 > level, "{t}: the aim missed the window: reports {v:?}, the release before #{i}");
        }
        let stubl = rig.read("r.stub");
        let played = Played::new(&rig.output());
        let clock = Clock::from_log(&text);
        let (t_stop, t_restart) = clock.stops[0];
        let timed = timed_log(&text);
        let back: Vec<u64> = played.back();
        let (lost, dup) = content_holes(&played);
        let (heard, told) = pcm_heard(&played, &log, 0);
        let h = assess(&heard, &clock, &told, 48000.0);
        let (n, p99, worst) = time_errors(&played, &log, |x| x as f64 > t_restart + 50e6);
        let (before, nb) = ahead_mean(&log, t_stop - 1.0e9, t_stop - 0.2e9);
        let (after, na) = ahead_mean(&log, t_restart + 0.6e9, t_restart + 1.6e9);
        let held = renderer_held(&core);
        let written_past = core.lines().find(|l| l.contains("written past the renderer's release")).unwrap_or("").to_string();
        eprintln!(
            "{t}: lost {lost} twice {dup} (jumps back {back:?}); content moved {:+.3} ms on the clock; told after the restart {n} samples p99 {p99:.2} max {worst:.2} frames; told less the player's ring: mean {before:.1} ({nb}) before the stop, {after:.1} ({na}) after the restart: {:+.1} frames; renderer held {held:?}; timed {timed:?}; inner underruns {}; {written_past}",
            h.moved_ms,
            after - before,
            played.inner_underrun
        );
        assert_eq!(lost, 0, "{t}: nothing lost");
        // the stand-in writes what it reads: once it has read the player's last frame its output
        // runs dry, after that frame (the programme's end, said as such), never a DEFECT (the rig
        // 12-06: every run said one, 43 to 101 frames after the last frame heard); a renderer
        // starved mid-stream still is one (tests/set_switch.rs)
        let holder = rig.read("holder.log");
        assert!(!holder.contains("DEFECT"), "{t}: {holder}");
        assert_eq!(played.inner_underrun, 0, "{t}: no silence fill inside the programme");
        // an un-pause replays nothing, timed or not
        assert_eq!((dup, back), (0, vec![]), "{t}: nothing twice ({timed:?})");
        assert!(h.moved_ms.abs() < 0.5, "{t}: the content moved {:.3} ms on the clock", h.moved_ms);
        assert!(n > 20 && worst < RENDER_EXACT_FRAMES, "{t}: told after the restart: {n} samples, worst {worst:.2} frames");
        assert_eq!(played.inner_underrun, 0, "{t}: no silence inside the stream");
        assert!(!stubl.contains("underrun"), "{t}: the renderer's output ran dry:\n{stubl}");
        assert!(!core.contains("DEFECT"), "{t}: {core}");
        // (the reports once a second: the one before the stop, and the first after the
        // restart; the hold's own reads its stopped mapping, the last can fall in the drain)
        let hb = held.first().copied().unwrap_or(0.0);
        let ha = renderer_held_released(&core).unwrap_or(0.0);
        if deep {
            match answer {
                Answer::Granted => {
                    assert!(stubl.contains("deepen granted 5312"), "{t}: {stubl}");
                    assert!(core.contains("frames (110.7 ms) deeper in the pause hold: all of it written past the release"), "{t}: {core}");
                    // the renderer holds N more from the resume on, within a millisecond
                    assert!((ha - hb - DEEPEN as f64).abs() < 48.0, "{t}: the renderer held {hb} frames before the stop, {ha} after");
                }
                Answer::Refused | Answer::Withdrawn => {
                    let said = if answer == Answer::Refused { "refused (the player wrote" } else { "withdrawn" };
                    assert!(core.contains(said), "{t}: {core}");
                    assert!(stubl.contains("deepen granted 0") && !stubl.contains("deepen granted 5312"), "{t}: {stubl}");
                    assert!((ha - hb).abs() < 48.0, "{t}: the renderer held {hb} frames before the stop, {ha} after: nothing deeper");
                }
            }
        }
        out.push((core, text, log));
    }
    let [r, d]: [(String, String, ClientLog); 2] = out.try_into().ok()?;
    // the told delay longer by N from then on (the player's own ring as full), against the
    // same run with no deepening; as long when there is none
    let dt = |x: &(String, String, ClientLog)| {
        let c = Clock::from_log(&x.1);
        let (a, b) = c.stops[0];
        ahead_mean(&x.2, b + 0.6e9, b + 1.6e9).0 - ahead_mean(&x.2, a - 1.0e9, a - 0.2e9).0
    };
    let (gr, gd) = (dt(&r), dt(&d));
    let want = if answer == Answer::Granted { DEEPEN as f64 } else { 0.0 };
    eprintln!("{tag}: the told delay moved {gr:+.1} frames across the hold with no deepening, {gd:+.1} with it: {:+.1} frames (asked {DEEPEN}, {answer:?})", gd - gr);
    assert!((gd - gr - want).abs() < 48.0, "{tag}: the told delay longer by {:.1}, not {want}", gd - gr);
    // a timed start: the restart that much later than the reference's
    if timed_log(&d.1).is_some() {
        let (wr, wd) = (timed_wait_ms(&r.1), timed_wait_ms(&d.1));
        eprintln!("{tag}: the clock restarts {wr:.3} ms after the timed start's ask with no deepening, {wd:.3} with it: {:+.3} ms", wd - wr);
        // each restart on its display's grid: N later to within a refresh
        assert!((wd - wr - want / 48.0).abs() < 41.708, "{tag}: the restart {:+.3} ms later, not {:.3} (to a refresh)", wd - wr, want / 48.0);
    }
    Some([r, d])
}

/// The box's /run/yse files (the page, the timed start's answer, the renderer's file) are on
/// tmpfs in the rig, as on the box. On the rig's disk (ext4) the core's rename of the answer,
/// on its real-time tick, waited up to 73 ms behind the machine's other writes: past the
/// holder's 18 ms bound with the stand-in renderer, the holder killed the core at a timed
/// start's release (this binary's deepening test: "core gone (no beat)", the answer never
/// written, the content after the player's own restart never heard)
#[test]
fn the_rigs_run_files_are_on_tmpfs_as_on_the_box() {
    let rig = Rig::new("vs_run_tmpfs", &fakes(), CORE);
    for p in [rig.page.clone(), rig.start_file(), rig.renderer_file.clone()] {
        let d = p.parent().unwrap();
        assert!(on_tmpfs(d), "{} is not on tmpfs", d.display());
    }
}

/// The timed start's restart: (the answer's at_ns less when it was asked) ms
fn timed_wait_ms(text: &str) -> f64 {
    let l = text.lines().find(|l| l.starts_with("# timedstart")).unwrap();
    let w: Vec<&str> = l.split_whitespace().collect();
    (w[5].parse::<f64>().unwrap() - w[12].parse::<f64>().unwrap()) / 1e6
}

/// The renderer's input made N frames deeper in the hold (YSE_RMSG_DEEPEN:
/// the renderer's capture-paced master turned linked for a second listener),
/// Kodi's sink holding more than N written ahead (its 200 ms): the N frames
/// are released in the hold from what it wrote, granted once all are, and
/// the timed start places the release, the held output and the clock's
/// restart N later. Nothing lost, nothing twice, no silence, the
/// renderer never dry; the content where the clock says it is; every delay
/// told after the restart exact; the told delay longer by N from then on;
/// the restart N later than the same run's with no deepening
#[test]
fn a_renderer_deepened_in_the_hold_resumes_with_the_picture_n_later() {
    let Some([_, d]) = deepened("vs_deepen", "1.5:stopt:600", &["--late-ms", "140"], &[], Answer::Granted) else { return };
    assert!(d.0.contains("(the renderer's deepening: 110.667 ms later)"), "{}", d.0);
}

/// The DEEPEN asked once Kodi's own pause has landed (the renderer asks at its next pass in the
/// hold: on the box 100 ms after the clock's stop), all N written before it: granted, as above.
/// Before, the core took the ask and released what it had in its ring, but its pump reads
/// nothing from a paused player: the rest never came, and the hold's end withdrew it (on the
/// box: 2639 of 4288 released at once, nothing more in 90 s)
#[test]
fn a_deepening_asked_after_kodis_pause_landed_is_granted() {
    let Some([_, d]) = deepened_with("vs_deepen_after", "1.5:stopt:600", &["--late-ms", "40"], &[], &["--deepen-after-ms", "300"], Answer::Granted) else { return };
    assert!(d.0.contains("(the renderer's deepening: 110.667 ms later)"), "{}", d.0);
}

/// Kodi's sink holding less than N written ahead when it pauses (a 40 ms
/// buffer, its pause 10 ms after the clock's stop): Kodi may restart its
/// clock itself (a source run dry, a sync wait, an un-pause not answered in
/// time: patches-yacer 29_15, VideoPlayer and AMLSyncEngine::TimedUnpause),
/// and a restart the core cannot place cannot wait for frames not written,
/// so the DEEPEN is refused once the player writes no more: nothing moves,
/// the run is the reference's
#[test]
fn a_deepening_past_what_kodi_wrote_is_refused() {
    deepened("vs_deepen_short", "1.5:stopt:600", &["--late-ms", "10", "--buffer-ms", "40"], &[], Answer::Refused);
}

/// `a_deepening_not_granted_by_the_restart_is_withdrawn` with the core's report placed
/// where the renderer's level after the restart was misread (1 run in about 7 loaded,
/// at 887161e): the player's start aimed so that the last report before the release
/// reads less than the hold took and the first after it falls in the backlog's release.
/// The level is read once the core takes the player again, the renderer holding what it
/// held before the stop
#[test]
fn a_withdrawn_deepening_is_measured_past_the_holds_backlog_wherever_the_core_reports() {
    deepened_aimed("vs_deepen_aimed", "1.5:stopt:600", &["--late-ms", "140"], &["--test-deepen-untold"], &[], Answer::Withdrawn, true);
}

/// The player's own restart (no timed start), Kodi having written all N
/// before the stop: the deepening is in the renderer's hand, nothing moves,
/// everything is exact as above
#[test]
fn a_renderer_deepened_in_the_hold_takes_a_players_own_restart_as_it_comes() {
    deepened("vs_deepen_plain", "1.5:stop:600", &["--late-ms", "140"], &[], Answer::Granted);
}

/// The grant coming after the restart (forced: the core says no grant in the
/// hold, --test-deepen-untold): at the hold's end the deepening is withdrawn
/// (its release taken back, the renderer read none of it), the renderer told
/// it is refused, and nothing moves: the run is the reference's, the told
/// delay as long, the restart where it was, the renderer holding what it held
#[test]
fn a_deepening_not_granted_by_the_restart_is_withdrawn() {
    deepened("vs_deepen_late", "1.5:stopt:600", &["--late-ms", "140"], &["--test-deepen-untold"], Answer::Withdrawn);
}

/// A seek while the renderer route is held, the renderer as on the box: paced
/// by its output (a block when its delay is down to T), one output kept as it
/// is at the cut (the core drops what it holds of the content cut,
/// `RenderOut`'s renderer output: `vs_end`), and a continuation after each
/// write taken back before a pause (the plugin's wpos still counts it: no
/// transfer since). What it had written and the core had not taken at the
/// stop is dropped; the told delay must stop counting it at once. Counted on
/// (the cut's commit made before the drop), the renderer's delay stood over T
/// with nothing written: it wrote nothing, the core took nothing, nothing was
/// committed, for good (the box, 2026-11-27: no block after a seek, the input
/// left out a second a second, until Virtual Sound Off). The continuation
/// here is longer than T, so the frames dropped always are.
#[test]
fn a_seek_in_the_hold_with_an_output_paced_renderer_plays_on() {
    let tag = "vs_seek_paced";
    let stub: &[&str] = &["--paced", "384", "--block", "1024", "--buffer", "8192", "--tail", "960", "--keep-out", "1"];
    let Some((rig, log, text)) = run_vs(tag, "4", "1.5:stopdrop:600", &["--late-ms", "140"], stub) else { return };
    let core = rig.read("core.log");
    let stubl = rig.read("r.stub");
    let played = Played::new(&rig.output());
    let seg1: u64 = played.runs.iter().filter(|r| r.0 == 1).map(|r| r.3).sum();
    let _ = (log, text);
    eprintln!("{tag}: {seg1} frames heard after the seek");
    assert!(core.contains("the pause hold cut (a cut on the player's stream (a seek))"), "{core}");
    assert!(!stubl.contains("taken back short"), "{tag}: the continuation taken back whole: {stubl}");
    // the client plays 2.5 s after the seek's hold (4 s, the stop at 1.5 s, 0.6 s held)
    // (the paced stand-in's own mapping is not exact to a frame: its told delays are not checked here)
    assert!(seg1 > 48000, "{tag}: {seg1} frames heard after the seek:\n{stubl}\n{core}");
}


/// The same seek with the renderer's own figures on the box (paced 384, a 512-frame block, its
/// 240-frame continuation): after the cut nothing of the renderer's is left in its output (the
/// core dropped it), and what its delay tells is the release's lead, the pads the holder put
/// before the next frame. The next block goes after them, as told: the output never ran dry.
/// Before, the holder counted a release's pads in the told delay (e) but not in the frames
/// still to play (e_client, the plugin's xrun rule): once they were in, nothing was unplayed,
/// and the block the renderer wrote in time for its threshold was an underrun (the box,
/// 2026-11-27, 4 seeks of 4: "queue 361 then 280 frames 1.4 ms apart, dry 3.0 ms after"; the
/// rig: the stand-in's first read after the cut an xrun, its told delay 383)
#[test]
fn a_seek_in_the_hold_leaves_an_output_paced_renderer_its_release_lead() {
    let tag = "vs_seek_paced_box";
    let stub: &[&str] = &["--paced", "384", "--block", "512", "--buffer", "8192", "--tail", "240", "--keep-out", "1"];
    let Some((rig, _, _)) = run_vs(tag, "4", "1.5:stopdrop:600", &["--late-ms", "140"], stub) else { return };
    let core = rig.read("core.log");
    let stubl = rig.read("r.stub");
    let played = Played::new(&rig.output());
    let seg1: u64 = played.runs.iter().filter(|r| r.0 == 1).map(|r| r.3).sum();
    let after: Vec<&str> = stubl.lines().filter(|l| l.starts_with("after the cut") || l.starts_with("output underrun") || l.starts_with("cut to")).collect();
    eprintln!("{tag}: {seg1} frames heard after the seek; the stand-in after each cut:\n{}", after.join("\n"));
    assert!(core.contains("the pause hold cut (a cut on the player's stream (a seek))"), "{core}");
    assert!(!stubl.contains("output underrun"), "{tag}: the renderer's output ran dry after the cut:\n{stubl}");
    // the hold's cut and the route's own after it: each cut's first block found the output running
    let firsts = stubl.lines().filter(|l| l.starts_with("after the cut: the first block written")).collect::<Vec<_>>();
    assert!(firsts.len() >= 2 && firsts.iter().all(|l| l.ends_with("running")), "{tag}: {firsts:?}\n{stubl}");
    assert!(seg1 > 48000, "{tag}: {seg1} frames heard after the seek:\n{stubl}\n{core}");
}

/// The renderer on its own device (S/PDIF on the box, Olivier's) that pauses: the pause hold is
/// the renderer's own, as binaurald's (`audio/run.rs vs_frozen`): it freezes and pauses its
/// output at the PAUSE and goes on at the RESUME's instant, as long after it as it paused after
/// the stop. Kodi's un-pause (timed) and its caching restart: the sound stops at the clock's
/// stop and goes on from the paused sample where the clock reads its stop, every frame once,
/// the content where it stood on the clock. Before, no hold was taken there: the renderer
/// started over at the resume with its lead (the box 12-07: the clock stepped +134.7 ms
/// TrueHD, +52.6 ms E-AC-3 after the un-pause)
#[test]
fn a_renderer_on_its_own_device_holds_the_pause_and_goes_on_from_the_paused_sample() {
    for (tag, script) in [("vs_own_hold_t", "1.5:stopt:600"), ("vs_own_hold", "1.5:stop:600")] {
        let Some(mut rig) = Rig::new(tag, &fakes(), CORE).rt() else { return };
        let page = rig.page.display().to_string();
        let start = rig.start_file().display().to_string();
        let mut stub = rig.stub_spawn("r", &["--lead-ms", "40", "--declared-ms", "60", "--out", "yfake_b", "--paced", "384", "--paced-floor", "1", "--block", "512"]);
        wait_for(&rig, "core.log", "renderer attached", 5);
        let args = [PCM, &["--seconds", "3", "--page", &page, "--settle-after", "0.3", "--script", script, "--start-file", &start, "--late-ms", "140"]].concat();
        let (out, log) = rig.client_go_after("c", &args, &[], &|| {});
        let text = rig.read("c.client");
        let _ = stub.kill();
        let _ = stub.wait();
        let core = rig.read("core.log");
        rig.stop();
        assert!(out.status.success(), "{tag}");
        assert!(core.contains("the renderer's output is on its own device: the renderer holds it"), "{tag}: {core}");
        let p = stub_pauses(&rig);
        assert_eq!(p.iter().map(|x| (x.0.as_str(), x.2)).collect::<Vec<_>>(), vec![("paused", 0), ("resumed", 0)], "{tag}: the renderer froze once and went on");
        let played = Played::new(&rig.output());
        let clock = Clock::from_log(&text);
        let (t_stop, t_restart) = clock.stops[0];
        let (heard, told) = pcm_heard(&played, &log, 0);
        let h = assess(&heard, &clock, &told, 48000.0);
        // the told delay's error after the restart against the same before the stop: what the
        // hold changed in it (the stand-in on its own device tells its mapping without its
        // device's FIFO, 16 frames here, before and after alike: not the hold's)
        let mean = |from: f64, to: f64| {
            let v = told_errs(&played, &log, |t| (t as f64) > from && (t as f64) < to);
            (v.len(), v.iter().sum::<f64>() / v.len().max(1) as f64, v.iter().cloned().fold(f64::MIN, f64::max) - v.iter().cloned().fold(f64::MAX, f64::min))
        };
        // (before: frames written then play before the stop, the player's queue, 200 ms, ahead)
        let (nb, before, spread_b) = mean(t_stop - 0.7e9, t_stop - 0.3e9);
        let (n, after, spread_a) = mean(t_restart + 50e6, t_restart + 1.2e9);
        eprintln!(
            "{tag}: sound until {:.2} ms after the stop, back {:+.2} ms from the restart; content moved {:+.3} ms; told error before the stop {before:.2} frames ({nb}, spread {spread_b:.2}), after the restart {after:.2} ({n}, spread {spread_a:.2}); renderer paused {:.2} ms after the stop, resumed {:.2} ms after the restart",
            h.tail_ms,
            h.back_ms,
            h.moved_ms,
            (p[0].1 as f64 - t_stop) / 1e6,
            (p[1].1 as f64 - t_restart) / 1e6
        );
        assert_eq!(content_holes(&played), (0, 0), "{tag}: every frame once");
        assert!(h.tail_ms < TAIL_MS, "{tag}: the sound went on {:.2} ms after the stop", h.tail_ms);
        assert!(h.moved_ms.abs() < 0.5, "{tag}: the content moved {:.3} ms on the clock\n{core}", h.moved_ms);
        assert!(nb > 5 && n > 10 && (after - before).abs() < RENDER_EXACT_FRAMES && spread_a < 2.0 * RENDER_EXACT_FRAMES, "{tag}: the told delay moved by the hold: before {before:.2}, after {after:.2} frames (spread {spread_a:.2})");
    }
}

/// every told delay's error against when its frame was heard, frames (`time_errors`' each)
fn told_errs(p: &Played, log: &ClientLog, keep: impl Fn(u64) -> bool) -> Vec<f64> {
    let mut v = Vec::new();
    for s in &log.samples {
        if !keep(s.t1) {
            continue;
        }
        let Some(g) = p.global_of_after(s.seg, (s.written & 0xff_ffff) as u32, s.t1 as f64) else { continue };
        let Some(t) = p.time_of(g) else { continue };
        let rate = log.opens[s.open].0 as f64;
        if (s.t2 - s.t1) as f64 * rate / 1e9 > 1.0 {
            continue;
        }
        v.push(s.delay as f64 - (t - (s.t1 as f64 + s.t2 as f64) / 2.0) * rate / 1e9);
    }
    v
}

/// On the renderer route, a pause whose restart the core learns only from the page after one
/// late wake of the core (`YSE_CORE_FAULT=stall-in-commit`, the core's worst lateness then
/// about 2 ms, which sizes the hold's pad): the renderer's held output placed where the clock
/// puts it, the pad no part of it; the content keeps its place on the clock, told exactly after
/// the restart, told while stopped long by the pad at most. Before, the content moved later by
/// the pad, told so (the rig under load: 0.5 to 3.7 ms, "told 217.0: 89.9 frames of pad")
#[test]
fn a_restart_on_the_renderer_route_after_a_late_wake_keeps_the_content_on_the_clock() {
    let tag = "vs_late_wake";
    let Some(mut rig) = Rig::new(tag, &fakes(), CORE).rt() else { return };
    rig.reap_core();
    rig.start_core_env(&[("YSE_CORE_FAULT", "stall-in-commit:400:2")]);
    let page = rig.page.display().to_string();
    let start = rig.start_file().display().to_string();
    let mut stub = rig.stub_spawn("r", &["--lead-ms", "10", "--declared-ms", "20"]);
    wait_for(&rig, "core.log", "renderer attached", 5);
    let mut args: Vec<&str> = PCM.to_vec();
    args.extend_from_slice(&["--seconds", "3", "--page", &page, "--settle-after", "0.3", "--script", "1.5:stop:600", "--start-file", &start, "--late-ms", "140"]);
    let (out, log) = rig.client("c", &args);
    let text = rig.read("c.client");
    let _ = stub.kill();
    let _ = stub.wait();
    rig.stop();
    assert!(out.status.success(), "{tag}");
    let holder = rig.read("holder.log");
    let pad = hold_pad(&holder);
    let played = Played::new(&rig.output());
    assert_eq!(content_holes(&played), (0, 0), "{tag}: every frame once, in order");
    let clock = Clock::from_log(&text);
    let (_, t_restart) = clock.stops[0];
    let (heard, told) = pcm_heard(&played, &log, 0);
    let h = assess(&heard, &clock, &told, 48000.0);
    let (n, p99, worst) = time_errors(&played, &log, |t| t as f64 > t_restart + 50e6);
    eprintln!("{tag}: the pad {pad:.1} frames; {h:?}; after the restart {n} samples p99 {p99:.2} max {worst:.2} frames");
    assert!(pad > 48.0, "{tag}: the late wake did not grow the pad ({pad:.1} frames)\n{holder}");
    assert!(h.moved_ms.abs() < 0.5, "{tag}: the content moved {:.3} ms on the clock", h.moved_ms);
    assert!(h.told_while_stopped_ok(pad, 2.0), "{tag}: told while stopped off by {:.1} to {:.1} frames (the pad {pad:.1})", h.held_told_lo, h.held_told_hi);
    assert!(n > 20 && worst < RENDER_EXACT_FRAMES, "{tag}: told after the restart: {n} samples, worst {worst:.2} frames");
}

/// Kodi's display reset (an HDR mode switch) on the renderer route, the box 12-10 (soak11
/// 08:48:58): the player's clock stops, its sink is closed and opened again while the player
/// stands, and the sink writes on with the clock stopped (2.6 s, past the plugin's stall bound),
/// then the clock restarts. The new stream never played: the ring releases nothing of it until
/// the clock runs (a release under a stopped clock plays content the clock has not reached).
/// That is a hold, said as one, and the player's frames are taken at the real-time pace
/// meanwhile, as in the pause hold; before, the core took nothing and said nothing, the
/// plugin's bound fired ("the engine took nothing from this stream for 2.2 s"), an xrun.
/// Every frame written after the reopen is heard once, in order, after the restart
#[test]
fn a_stream_opened_while_the_clock_stands_is_held_until_it_runs() {
    let Some((rig, log, text)) = run_vs("vs_open_stopped", "5", "1.5:stopreopen:2600", &[], &[]) else { return };
    let core = rig.read("core.log");
    let err = rig.read("c.stderr");
    eprintln!("open stopped: {}", core.lines().filter(|l| l.contains("clock")).collect::<Vec<_>>().join("\n"));
    assert!(text.contains("reopened seg 1"), "{text}");
    assert!(!err.contains("DEFECT") && !text.contains("DEFECT"), "the bound fired: {err}");
    assert!(log.xruns.is_empty(), "{:?}", log.xruns);
    assert!(!core.contains("DEFECT"), "{core}");
    assert!(core.contains("held until the player's clock runs"), "{core}");
    assert!(core.contains("the player's clock runs: released"), "{core}");
    let played = Played::new(&rig.output());
    assert_eq!(content_holes(&played), (0, 0), "every frame once, in order");
    // the reopened stream's content heard, and none of it before the restart
    let clock = Clock::from_log(&text);
    let (_, t_restart) = *clock.stops.last().unwrap();
    let first = played.global_of(1, 0).and_then(|g| played.time_of(g)).expect("the reopened stream's first frame never played");
    eprintln!("open stopped: its first frame heard {:.2} ms after the restart", (first - t_restart) / 1e6);
    assert!(first > t_restart, "heard {:.2} ms before the clock ran", (t_restart - first) / 1e6);
}

/// The renderer is told the player's clock stands on a ring the player opens while it does
/// (`yse_render.stood`): from that ring's first read until the clock runs, then not. A ring
/// opened paused has nothing written at first, as a sink Kodi keeps open after a stop does,
/// and binaurald took the two alike, handing the output to the TV's input inside Kodi's pauses
/// (the box 12-10, soak14: 13 times); only the engine knows which it is. And the ring before,
/// playing, says the clock runs
#[test]
fn a_ring_opened_while_the_clock_stands_says_so_until_it_runs() {
    let Some((rig, _log, text)) = run_vs("vs_open_stopped_said", "5", "1.5:stopreopen:1000", &[], &[]) else { return };
    let stub = rig.read("r.stub");
    let clock = Clock::from_log(&text);
    let (t_stop, t_restart) = *clock.stops.last().unwrap();
    // each ring's changes in order: (ring, stood, at)
    let said: Vec<(u32, u32, f64)> = stub
        .lines()
        .filter_map(|l| {
            let w: Vec<&str> = l.split_whitespace().collect();
            let i = w.iter().position(|x| *x == "stood")?;
            Some((w[i - 1].trim_end_matches(':').parse().ok()?, w[i + 1].parse().ok()?, w[i + 3].parse().ok()?))
        })
        .collect();
    eprintln!("stood: {said:?}; the clock stopped {t_stop:.0}, ran again {t_restart:.0}");
    let rings: Vec<u32> = said.iter().fold(Vec::new(), |mut v, &(r, _, _)| {
        if !v.contains(&r) {
            v.push(r);
        }
        v
    });
    assert!(rings.len() >= 2, "a ring before the reopen and one after: {said:?}");
    let first = rings[rings.len() - 2];
    let reopened = *rings.last().unwrap();
    // the ring that played says the clock runs, up to the stop
    assert!(said.iter().any(|&(r, v, t)| r == first && v == 0 && t < t_stop), "{said:?}");
    // the reopened one: standing from its first read, running once the clock does, and not
    // before (a core tick and a stand-in's pass after the restart at most)
    let mine: Vec<(u32, f64)> = said.iter().filter(|s| s.0 == reopened).map(|s| (s.1, s.2)).collect();
    assert_eq!(mine.first().map(|m| m.0), Some(1), "the reopened ring's first word: {mine:?}");
    assert!(mine[0].1 < t_restart, "{mine:?}");
    let ran = mine.iter().find(|m| m.0 == 0).unwrap_or_else(|| panic!("never said the clock runs: {mine:?}"));
    assert!(ran.1 >= t_restart && ran.1 - t_restart < 20e6, "said the clock runs {:.2} ms from its restart", (ran.1 - t_restart) / 1e6);
    assert_eq!(mine.iter().filter(|m| m.0 == 1).count(), 1, "said standing again: {mine:?}");
}

/// The renderer is told the player's session (`yse_render.session`): said open from the ring's
/// first words while the session is, said none once the player ends it (Kodi's OnStop) with its
/// sink kept open, within a tick. Content on a ring with no session is the player's own sounds
/// (a menu's click), which binaurald took as Kodi's stream and closed the TV's input for: about
/// 60 cuts a minute in the TV's programme while the menus were used (the box 12-11); only the
/// engine reads the player's page
#[test]
fn a_ring_says_the_players_session_and_its_end_with_the_sink_kept_open() {
    let Some((rig, _log, text)) = run_vs("vs_session_said", "1.5", "", &["--end-session-idle", "--close-after-ms", "500"], &[]) else { return };
    let stub = rig.read("r.stub");
    let ended: f64 = text.lines().find_map(|l| l.strip_prefix("# session ended at ")).and_then(|t| t.trim().parse().ok()).unwrap_or_else(|| panic!("the session never ended: {text}"));
    // each change in order: (ring, said, open, at)
    let said: Vec<(u32, bool, bool, f64)> = stub
        .lines()
        .filter_map(|l| {
            let w: Vec<&str> = l.split_whitespace().collect();
            let i = w.iter().position(|x| *x == "session")?;
            Some((w[i - 1].trim_end_matches(':').parse().ok()?, w[i + 1] == "said", w[i + 2] == "open", w[i + 4].parse().ok()?))
        })
        .collect();
    eprintln!("session: {said:?}; ended {ended:.0}");
    let ring = said.first().map(|s| s.0).expect("the session never said");
    let mine: Vec<_> = said.iter().filter(|s| s.0 == ring).collect();
    // said from the ring's first word on: written before the renderer has the ring, never 0 until
    // the core's next tick (read as an older core's)
    let from = mine.iter().position(|s| s.1).unwrap_or_else(|| panic!("never said: {mine:?}"));
    assert_eq!(from, 0, "the ring's first word unsaid: {mine:?}");
    assert!(mine[from..].iter().all(|s| s.1), "unsaid once said: {mine:?}");
    assert!(mine[from].2 && mine[from].3 < ended, "open while the session is: {mine:?}");
    let end = mine[from..].iter().find(|s| !s.2).unwrap_or_else(|| panic!("never said the session ended: {mine:?}"));
    assert!(end.3 >= ended && end.3 - ended < 20e6, "said ended {:.2} ms from its end", (end.3 - ended) / 1e6);
    assert_eq!(mine[from..].iter().filter(|s| s.2).count(), 1, "said open again: {mine:?}");
}

/// The same with the sink writing content for 4 s with the clock stopped, longer than the ring
/// holds (3 s): the wait overflows, said loudly, and it is released from the hold point, nothing
/// dropped. The fill it ended at is kept, as the pause hold's overflow keeps it: the player's
/// pointer goes on at the real-time pace, its writes never wait, no stall bound, no xrun
#[test]
fn a_stream_opened_while_the_clock_stands_overflowing_with_content_drops_nothing() {
    let Some((rig, log, text)) = run_vs("vs_open_stopped_over", "7", "1.0:stopreopen:4000", &[], &[]) else { return };
    let core = rig.read("core.log");
    let err = rig.read("c.stderr");
    let played = Played::new(&rig.output());
    let mut worst = 0u64;
    for w in log.samples.windows(2) {
        worst = worst.max(w[1].t1.saturating_sub(w[0].t2));
    }
    eprintln!(
        "open stopped, overflow: holes {:?}; longest wait between two delays {:.1} ms; xruns {:?}",
        content_holes(&played),
        worst as f64 / 1e6,
        log.xruns
    );
    assert!(text.contains("reopened seg 1"), "{text}");
    assert!(core.contains("HELD UNTIL THE CLOCK RUNS, OVERFLOW"), "{core}");
    assert!(core.contains("its content past the ring: released"), "{core}");
    assert!(!err.contains("DEFECT") && !text.contains("DEFECT") && !core.contains("DEFECT"), "{err}");
    assert!(log.xruns.is_empty(), "{:?}", log.xruns);
    assert_eq!(content_holes(&played), (0, 0), "nothing dropped");
    assert!(worst < 200_000_000, "the player's writes waited {:.1} ms", worst as f64 / 1e6);
}
