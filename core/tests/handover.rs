// SPDX-License-Identifier: GPL-2.0-or-later
//! The hand-over between the renderer route (Virtual Sound) and the direct one, with a renderer
//! that ends as the box's does: after its BYE it writes nothing more and its output stays open
//! and running a while (its fade heard, its player torn down before its PCM closes: the
//! stand-in's --linger-ms). On the box (12-01) every Off and every restart of the renderer played
//! 43 to 53 DEFECTs of 64 frames under that output, 57 to 71 ms of the hardware's silence fill,
//! with the player idle as well as playing.
//!
//! Each case counts, from the holder's log and from what the fakes played:
//! - DEFECT lines (the engine's dry runs, or any other);
//! - the hardware's silence fill heard inside a stream (`inner_underrun`), and in the switch's
//!   window whatever the stream;
//! - frames heard that are not the player's content (pads, or the renderer's silence) between
//!   the Off and the stream's end, where the content is direct;
//! - the content's holes: an Off in the renderer's own format leaves none (make before break),
//!   one in another format one gap (heard on the box 12-01: a fade-out, a short gap, then full level).
mod common;
use common::*;
use std::time::{Duration, Instant};

fn fakes() -> Vec<Fake> {
    vec![Fake { name: "yfake_a", ppm: 30.0, fifo: 32 }, Fake { name: "yfake_b", ppm: -20.0, fifo: 16 }]
}
const CORE: &[&str] = &["--pcm", "hdmi=yfake_a", "--pcm", "surround71=yfake_b", "--fifo-frames", "hdmi=32", "--fifo-frames", "surround71=16"];
const PCM: &[&str] = &["--device", "yse", "--mode", "pcm", "--format", "s32", "--channels", "2", "--rate", "48000"];
const PCM6: &[&str] = &["--device", "yse", "--mode", "pcm", "--format", "s32", "--channels", "6", "--rate", "48000"];
/// the renderer's time from its last frame heard to its PCM's close, as the box showed it (the
/// longest burst, 53 x 64 frames at 48 kHz: 70.7 ms) and more
const LINGER: &str = "80";
/// paced by its output as on the box: a block when its delay is down to 384 frames, the
/// block's rest after what was released written as its engine renders it (an idle player's
/// renderer keeps its output fed)
const PACED: &[&str] = &["--paced", "384", "--block", "512"];

fn wait_for(rig: &Rig, file: &str, what: &str, n: usize, secs: u64) {
    let t0 = Instant::now();
    while rig.read(file).matches(what).count() < n {
        assert!(t0.elapsed() < Duration::from_secs(secs), "no {n} x {what:?} in {file}:\n{}", rig.read(file));
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// an instant a stand-in stamped in its log ("bye at <raw ns>")
fn stub_at(rig: &Rig, tag: &str, what: &str) -> u64 {
    let log = rig.read(&format!("{tag}.stub"));
    log.lines().find_map(|l| l.strip_prefix(what).and_then(|v| v.trim().parse().ok())).unwrap_or_else(|| panic!("no '{what}' in {tag}.stub: {log}"))
}

fn defects(holder: &str, core: &str) -> Vec<String> {
    holder.lines().chain(core.lines()).filter(|l| l.contains("DEFECT")).map(String::from).collect()
}

/// the hardware's silence fill heard in [from, to) (raw ns), every instance
fn fill_heard(inst: &[Instance], from: u64, to: u64) -> u64 {
    inst.iter()
        .filter(|i| i.t_start != 0)
        .flat_map(|i| i.under.iter().map(move |&(s, l)| (0..l).filter(|k| (from as f64..to as f64).contains(&i.time_of(s + k))).count() as u64))
        .sum()
}

/// frames heard in [from, to) that are not the player's content
fn not_content_heard(p: &Played, from: u64, to: u64) -> u64 {
    p.pad_runs.iter().map(|&(g, n)| (g..g + n).filter(|&k| p.time_of(k).is_some_and(|t| t >= from as f64 && t < to as f64)).count() as u64).sum()
}

/// (seg, first missing index, frames) of each hole in the content, and when it was heard
fn holes(p: &Played) -> Vec<(u64, f64)> {
    let mut v = Vec::new();
    for w in p.runs.windows(2) {
        let (a, b) = (w[0], w[1]);
        if a.0 == b.0 && b.1 as u64 > a.1 as u64 + a.3 {
            v.push((b.1 as u64 - (a.1 as u64 + a.3), p.time_of(b.2).unwrap_or(0.0)));
        }
    }
    v
}

/// content frames heard twice (an index again at or before the last one of its segment)
fn played_twice(p: &Played) -> u64 {
    p.runs.windows(2).filter(|w| w[0].0 == w[1].0 && (w[1].1 as u64) < w[0].1 as u64 + w[0].3).map(|w| w[0].1 as u64 + w[0].3 - w[1].1 as u64).sum()
}

/// the last content frame heard (raw ns)
fn last_content(p: &Played) -> u64 {
    p.runs.last().and_then(|r| p.time_of(r.2 + r.3 - 1)).unwrap_or(0.0) as u64
}

/// On and Off mid-film, the stream in the renderer's own format, both make before break: On,
/// the player plays direct until the renderer's output carries the content, then the splice
/// (engine/mbb.rs); Off, the renderer's output is let go at the BYE and the content goes on
/// direct in the same DMA
#[test]
fn virtual_sound_on_and_off_in_the_renderers_format_hand_over_with_nothing_dry() {
    off_playing("ho_off_same", PCM, PACED, true);
}

/// On and Off mid-film under a 6-channel PCM stream (a 5.1 film: the engine
/// device gets the stream's own layout while the renderer renders, the renderer's output is 2
/// channels): both are format changes. On: the direct backend plays out what it holds and the
/// renderer's output opens its own (the gap). Off: the renderer's output plays out whole (its
/// fade) and its backend closes, the fresh one opens (the gap). Then full level, nothing dry
#[test]
fn virtual_sound_on_and_off_under_a_6_channel_stream_are_one_gap_each_with_nothing_dry() {
    // (unpaced: the stand-in's blocks are its input's channels, not its output's)
    off_playing("ho_off_other", PCM6, &["--out-channels", "2"], false);
}

fn off_playing(tag: &str, client: &[&str], out: &[&str], same: bool) {
    let Some(mut rig) = Rig::new(tag, &fakes(), CORE).rt() else { return };
    let mut stub = rig.stub_spawn_gated("r", &[&["--lead-ms", "10", "--declared-ms", "20", "--bye-after-ms", "2500", "--linger-ms", LINGER], out].concat());
    let mut c = rig.client_spawn("c", &[client, &["--seconds", "6"]].concat());
    std::thread::sleep(Duration::from_millis(1500));
    let t_on = yse_core::shm::now_raw_ns();
    rig.go("r");
    wait_for(&rig, "core.log", "to the renderer", 1, 5);
    wait_for(&rig, "core.log", "from the renderer", 1, 10);
    let _ = stub.wait();
    assert!(c.wait().unwrap().success(), "{}", rig.read("c.stderr"));
    let (holder, core) = (rig.read("holder.log"), rig.read("core.log"));
    let bye = stub_at(&rig, "r", "bye at");
    rig.stop();
    let inst = rig.output();
    let played = Played::new(&inst);
    let end = last_content(&played);
    let d = defects(&holder, &core);
    let hs = holes(&played);
    let off_holes: Vec<_> = hs.iter().filter(|h| h.1 >= bye as f64).collect();
    let fill = fill_heard(&inst, bye, end);
    let pads = not_content_heard(&played, bye, end);
    eprintln!("{tag}: DEFECTs {}; after the BYE: silence fill heard {fill}, frames not the content {pads}, holes {off_holes:?}; inside the stream {} fill; all holes {hs:?}", d.len(), played.inner_underrun);
    eprintln!("{tag}: core: {:#?}", core.lines().filter(|l| l.contains("lets go") || l.contains("from the renderer") || l.contains("to backend")).collect::<Vec<_>>());
    // the On: one gap (the landing, the renderer's latency measured; another format: the
    // direct backend's play-out and the renderer's output opened), nothing dry
    let on_holes: Vec<_> = hs.iter().filter(|h| h.1 >= t_on as f64 && h.1 < bye as f64).collect();
    let on_fill = fill_heard(&inst, t_on, bye);
    let on_pads = not_content_heard(&played, t_on, bye);
    eprintln!("{tag}: On: holes {on_holes:?}, silence fill heard {on_fill}, frames not the content {on_pads}");
    eprintln!("{tag}: core at the On: {:#?}", core.lines().filter(|l| l.contains("make before break") || l.contains("spliced") || l.contains("measured") || l.contains("to the renderer")).collect::<Vec<_>>());
    if same {
        // make before break (engine/mbb.rs): the player plays direct until the renderer's
        // output carries it, then the splice: no gap, no pad, no content step
        assert!(on_holes.is_empty(), "{tag}: the On left a hole: {on_holes:?}");
        assert_eq!(on_pads, 0, "{tag}: frames not the content heard at the On");
        assert_eq!(on_fill, 0, "{tag}: the DMA ran dry at the On");
        assert_eq!(played_twice(&played), 0, "{tag}: content heard twice");
    } else {
        assert!(on_holes.len() == 1, "{tag}: the On is one gap: {on_holes:?}");
    }
    assert!(d.is_empty(), "{tag}: {d:#?}");
    assert_eq!(played.inner_underrun, 0, "{tag}: the DMA ran dry inside the stream");
    if same {
        assert_eq!(fill, 0, "{tag}: the DMA ran dry after the BYE");
        // make before break: no gap, no pad, the content on from the frame after the renderer's last
        assert!(off_holes.is_empty(), "{tag}: the Off left a hole: {off_holes:?}");
        assert_eq!(pads, 0, "{tag}: frames not the content heard after the Off");
    } else {
        // another format: one gap, the renderer's output played out whole before it
        assert!(off_holes.len() <= 1, "{tag}: {off_holes:?}");
    }
}

/// Virtual Sound On and Off five times, the player's sink open and writing nothing (Kodi idle)
#[test]
fn idle_virtual_sound_on_and_off_with_a_lingering_renderer_is_never_dry() {
    let Some(mut rig) = Rig::new("ho_idle", &fakes(), CORE).rt() else { return };
    let mut c = rig.client_spawn("c", &[PCM, &["--seconds", "1.5", "--script", "0.5:starve:9000"]].concat());
    std::thread::sleep(Duration::from_millis(1000));
    for k in 1..=5 {
        let mut stub = rig.stub_spawn(&format!("r{k}"), &[&["--lead-ms", "10", "--declared-ms", "20", "--bye-after-ms", "700", "--linger-ms", LINGER], PACED].concat());
        wait_for(&rig, "core.log", "to the renderer", k, 5);
        wait_for(&rig, "core.log", "from the renderer", k, 5);
        let _ = stub.wait();
        std::thread::sleep(Duration::from_millis(300));
    }
    assert!(c.wait().unwrap().success());
    let (core, holder) = (rig.read("core.log"), rig.read("holder.log"));
    rig.stop();
    let d = defects(&holder, &core);
    eprintln!("idle On/Off x5: DEFECTs {}; {:#?}", d.len(), core.lines().filter(|l| l.contains("lets go")).collect::<Vec<_>>());
    assert!(d.is_empty(), "{d:#?}");
}

/// The renderer restarted (an update, its service restarted): it
/// says BYE, lingers, closes; a new one says HELLO 300 ms later. While playing, the content goes
/// on direct between the two with nothing dry; idle, nothing dry either
#[test]
fn a_renderer_restart_playing_and_idle_is_never_dry() {
    for (tag, script) in [("ho_restart_play", None), ("ho_restart_idle", Some("0.5:starve:9000"))] {
        let Some(mut rig) = Rig::new(tag, &fakes(), CORE).rt() else { return };
        let mut r1 = rig.stub_spawn_gated("r1", &[&["--lead-ms", "10", "--declared-ms", "20", "--bye-after-ms", "2000", "--linger-ms", LINGER], PACED].concat());
        let mut r2 = rig.stub_spawn_gated("r2", &[&["--lead-ms", "10", "--declared-ms", "20", "--bye-after-ms", "1500", "--linger-ms", LINGER], PACED].concat());
        let mut args: Vec<&str> = [PCM, &["--seconds", "7"]].concat();
        if let Some(s) = script {
            args = [PCM, &["--seconds", "1.5", "--script", s]].concat();
        }
        let mut c = rig.client_spawn("c", &args);
        std::thread::sleep(Duration::from_millis(1000));
        rig.go("r1");
        wait_for(&rig, "core.log", "from the renderer", 1, 8);
        let _ = r1.wait();
        std::thread::sleep(Duration::from_millis(300));
        rig.go("r2");
        wait_for(&rig, "core.log", "to the renderer", 2, 8);
        let _ = r2.wait();
        let _ = c.wait();
        let (holder, core) = (rig.read("holder.log"), rig.read("core.log"));
        let bye = stub_at(&rig, "r1", "bye at");
        let back = stub_at(&rig, "r2", "attached at");
        rig.stop();
        let inst = rig.output();
        let played = Played::new(&inst);
        let d = defects(&holder, &core);
        let fill = fill_heard(&inst, bye, back);
        let pads = not_content_heard(&played, bye, back);
        eprintln!("{tag}: DEFECTs {}; between the BYE and the new HELLO: silence fill {fill}, not the content {pads}; holes {:?}", d.len(), holes(&played));
        assert!(d.is_empty(), "{tag}: {d:#?}");
        if script.is_none() {
            assert_eq!(fill, 0, "{tag}: the DMA ran dry while the renderer restarted");
            assert_eq!(pads, 0, "{tag}: frames not the content heard while the renderer restarted");
        }
    }
}

/// The renderer killed (no BYE, no linger: its process gone) while playing, a new one 500 ms
/// later. The engine sees it lost and the stream goes direct at once, the dead output's backend
/// taken over where its last frame ends; the new renderer takes the stream again make before
/// break. Never silence while the content can play, nothing dry, nothing twice
#[test]
fn a_renderer_killed_while_playing_sends_the_stream_direct_until_one_is_back() {
    let Some(mut rig) = Rig::new("ho_kill", &fakes(), CORE).rt() else { return };
    let mut r1 = rig.stub_spawn_gated("r1", &[&["--lead-ms", "10", "--declared-ms", "20", "--die-after-ms", "2000"], PACED].concat());
    let mut r2 = rig.stub_spawn_gated("r2", &[&["--lead-ms", "10", "--declared-ms", "20", "--bye-after-ms", "1500", "--linger-ms", LINGER], PACED].concat());
    let mut c = rig.client_spawn("c", &[PCM, &["--seconds", "7"]].concat());
    std::thread::sleep(Duration::from_millis(1000));
    rig.go("r1");
    wait_for(&rig, "core.log", "renderer lost", 1, 8);
    let _ = r1.wait();
    std::thread::sleep(Duration::from_millis(500));
    rig.go("r2");
    let _ = r2.wait();
    assert!(c.wait().unwrap().success(), "{}", rig.read("c.stderr"));
    let (holder, core) = (rig.read("holder.log"), rig.read("core.log"));
    let died = stub_at(&rig, "r1", "dies at");
    rig.stop();
    let inst = rig.output();
    let played = Played::new(&inst);
    let end = last_content(&played);
    let d = defects(&holder, &core);
    let fill = fill_heard(&inst, died, end);
    let pads = not_content_heard(&played, died, end);
    let hs: Vec<_> = holes(&played).into_iter().filter(|h| h.1 >= died as f64).collect();
    let twice = played_twice(&played);
    eprintln!("ho_kill: DEFECTs {}; after the death: fill {fill}, not the content {pads}, holes {hs:?}, twice {twice}", d.len());
    eprintln!("ho_kill: core: {:#?}", core.lines().filter(|l| l.contains("renderer") && (l.contains("lost") || l.contains("back") || l.contains("from the renderer") || l.contains("spliced"))).collect::<Vec<_>>());
    assert!(d.is_empty(), "{d:#?}");
    assert_eq!(fill, 0, "the DMA ran dry after the renderer died");
    assert_eq!(pads, 0, "silence heard while the content could play");
    // nothing skipped where it went direct nor where it went back (the On's splice)
    assert!(hs.is_empty(), "{hs:?}");
    assert_eq!(twice, 0);
}

/// Exploration (soak 12-10): Virtual Sound On under a bitstream (no make before break: the
/// direct backend plays out), then Off; does the stream leave the renderer route?
#[test]
#[ignore]
fn explore_off_after_an_on_that_played_out() {
    for (script, bye) in [("", "800"), ("", "2500"), ("2.2:spot:200", "1500"), ("2.2:spot:200", "2500"), ("2.2:stopt:300", "1200"), ("2.2:stopt:300", "2500")] {
        let tag = format!("explore_po_{}_{bye}", script.replace([':', '.'], "_"));
        let Some(mut rig) = Rig::new(&tag, &fakes(), CORE).rt() else { return };
        let page = rig.page.display().to_string();
        let start = rig.start_file().display().to_string();
        let mut stub = rig.stub_spawn_gated("r", &["--lead-ms", "40", "--declared-ms", "60", "--codecs", "0x1bc", "--keeps", "1", "--out", "yfake_b", "--paced", "384", "--paced-floor", "1", "--block", "512", "--bye-after-ms", bye]);
        let mut args = vec!["--device", "yse_hdmi", "--mode", "eac3", "--seconds", "6", "--page", &page, "--start-file", &start];
        if !script.is_empty() {
            args.extend_from_slice(&["--script", script]);
        }
        let mut c = rig.client_spawn("c", &args);
        std::thread::sleep(Duration::from_millis(1500));
        rig.go("r");
        let _ = stub.wait();
        let _ = c.wait();
        let core = rig.read("core.log");
        rig.stop();
        let det = core.find("renderer detached");
        let moved = det.is_some_and(|d| core[d..].contains("from the renderer"));
        let on: Vec<&str> = core.lines().filter(|l| l.contains("stream 0: to the renderer")).collect();
        let stuck: Vec<&str> = core.lines().filter(|l| l.contains("Off not followed")).collect();
        eprintln!("RESULT {tag}: on {on:?} detached {} moved {moved} stuck {stuck:?}", det.is_some());
    }
}

/// Exploration (soak 12-10): On under a bitstream (the direct backend plays out), the player
/// reopens (its caps changed) at once, then Off
#[test]
#[ignore]
fn explore_off_after_an_on_and_a_reopen() {
    for (gap, mode2, bye) in [(0u64, "eac3", "1500"), (0, "eac3", "3000"), (0, "pcm", "1500"), (50, "eac3", "1500"), (200, "eac3", "2500"), (0, "eac3", "800")] {
        let tag = format!("explore_ro_{gap}_{mode2}_{bye}");
        let Some(mut rig) = Rig::new(&tag, &fakes(), CORE).rt() else { return };
        let page = rig.page.display().to_string();
        let start = rig.start_file().display().to_string();
        let mut stub = rig.stub_spawn_gated("r", &["--lead-ms", "40", "--declared-ms", "60", "--codecs", "0x1bc", "--keeps", "1", "--out", "yfake_b", "--paced", "384", "--paced-floor", "1", "--block", "512", "--bye-after-ms", bye]);
        let mut c = rig.client_spawn("c", &["--device", "yse_hdmi", "--mode", "eac3", "--seconds", "2.2", "--page", &page, "--start-file", &start]);
        std::thread::sleep(Duration::from_millis(1500));
        rig.go("r");
        let _ = c.wait();
        std::thread::sleep(Duration::from_millis(gap));
        let args2: Vec<&str> = if mode2 == "pcm" {
            [PCM, &["--seconds", "5", "--page", &page, "--start-file", &start]].concat()
        } else {
            vec!["--device", "yse_hdmi", "--mode", "eac3", "--seconds", "5", "--page", &page, "--start-file", &start]
        };
        let mut c2 = rig.client_spawn("c2", &args2);
        let _ = stub.wait();
        let _ = c2.wait();
        let core = rig.read("core.log");
        rig.stop();
        let det = core.find("renderer detached");
        let moved = det.is_some_and(|d| core[d..].contains("from the renderer"));
        let stuck: Vec<&str> = core.lines().filter(|l| l.contains("Off not followed")).collect();
        eprintln!("RESULT {tag}: detached {} moved {moved} stuck {stuck:?}", det.is_some());
        if !moved {
            eprintln!("CORE {tag}:\n{core}");
        }
    }
}

/// Virtual Sound On while the player is paused on a backend: no make before break (the
/// backend's soft hold holds the stream), so the stream goes to the renderer and its backend
/// is write-closed while the holder still holds it at the clock's stop: it never plays out,
/// it stays open, held, carrying no stream. Then Off: the stream goes to a backend at once
/// (that held backend taken over), never left on the renderer route with no renderer. On the
/// box (soaks 12-10) the HDMI copy's let-go wait (engine/beside.rs `beside_blocks`) took that
/// held backend for one its copy had let go, with no copy ever made: "Virtual Sound Off not
/// followed ... its HDMI copy still lets go of the PCM", nothing read, the player's EPIPE
/// every 2.25 s until the next seek
#[test]
fn virtual_sound_on_while_paused_then_off_goes_direct_at_once() {
    for (tag, bye) in [("ho_on_paused_off", "1500"), ("ho_on_paused_off_late", "3000")] {
        let Some(mut rig) = Rig::new(tag, &fakes(), CORE).rt() else { return };
        let page = rig.page.display().to_string();
        let start = rig.start_file().display().to_string();
        let mut stub = rig.stub_spawn_gated("r", &["--lead-ms", "40", "--declared-ms", "60", "--keeps", "1", "--out", "yfake_b", "--paced", "384", "--paced-floor", "1", "--block", "512", "--bye-after-ms", bye]);
        let mut c = rig.client_spawn("c", &[PCM, &["--seconds", "6", "--page", &page, "--start-file", &start, "--script", "1.0:stop:1500"]].concat());
        // On in the pause (the player paused 1.0 s to 2.5 s after its start)
        std::thread::sleep(Duration::from_millis(1700));
        rig.go("r");
        let _ = stub.wait();
        assert!(c.wait().unwrap().success(), "{tag}: {}", rig.read("c.stderr"));
        let core = rig.read("core.log");
        let err = rig.read("c.stderr");
        let text = rig.read("c.client");
        rig.stop();
        assert!(text.contains("write_errors 0"), "{tag}: the player's writes failed: {err}");
        let on = core.find("stream 0: to the renderer").unwrap_or_else(|| panic!("{tag}: no On: {core}"));
        assert!(!core[on..].starts_with("stream 0: to the renderer, make before break"), "{tag}: the On made before break, not the case: {core}");
        let det = core.find("renderer detached").unwrap_or_else(|| panic!("{tag}: no Off: {core}"));
        let moved = core[det..].find("from the renderer");
        assert!(moved.is_some(), "{tag}: the stream stayed on the renderer route after the Off: {core}");
        assert!(!core.contains("Off not followed"), "{tag}: {core}");
        assert!(!err.contains("engine took nothing"), "{tag}: the player stalled: {err}");
    }
}
