// SPDX-License-Identifier: GPL-2.0-or-later
//! The timed start of a stream (yse_shm.h: start_kind SPOT): a film's start, a
//! seek or a saved spot. Kodi asks with its clock stopped and nothing of the new
//! generation written; the engine answers the instant the clock is to read its
//! start value (at_ns), and the stream's first frame plays there (plus the
//! request's offset), the carrier ahead of it: the player fills nothing and the
//! first sample's error is nothing. Every delay told from the request on is when
//! that frame is heard.
mod common;
use common::hold::*;
use common::*;
use std::time::{Duration, Instant};
use yse_core::iec;

fn fakes() -> Vec<Fake> {
    vec![Fake { name: "yfake_a", ppm: 30.0, fifo: 32 }, Fake { name: "yfake_b", ppm: -20.0, fifo: 16 }]
}
const CORE: &[&str] = &["--pcm", "hdmi=yfake_a", "--pcm", "surround71=yfake_b", "--fifo-frames", "hdmi=32", "--fifo-frames", "surround71=16"];
const PCM: &[&str] = &["--device", "yse", "--mode", "pcm"];

/// the core's or the holder's log says `what` within `secs`
fn wait_for(rig: &Rig, file: &str, what: &str, secs: u64) {
    let t0 = Instant::now();
    while !rig.read(file).contains(what) {
        assert!(t0.elapsed() < Duration::from_secs(secs), "no '{what}' in {file}:\n{}", rig.read(file));
        std::thread::sleep(Duration::from_millis(10));
    }
}


/// the client's timed start of a stream: (seq, at_ns, offset ns)
fn spot_log(text: &str) -> Option<(u32, f64, f64)> {
    text.lines().find_map(|l| {
        let w: Vec<&str> = l.split_whitespace().collect();
        (w.get(1) == Some(&"spotstart") && w.get(2) == Some(&"seq")).then(|| (w[3].parse().unwrap(), w[5].parse().unwrap(), w[7].parse().unwrap()))
    })
}

/// when the segment's first frame was heard
fn first_heard(played: &Played, seg: u32) -> Option<f64> {
    let r = played.runs.iter().find(|r| r.0 == seg && r.1 == 0)?;
    played.time_of(r.2)
}

struct Seen {
    at: f64,
    offset: f64,
    first: f64,
    lost: u64,
    twice: u64,
    told_n: usize,
    told_worst: f64,
    err: String,
}

fn check(tag: &str, rig: &Rig, log: &ClientLog, text: &str, err: String, seg: u32) -> Seen {
    let (_, at, offset) = spot_log(text).unwrap_or_else(|| panic!("{tag}: no answer to the timed start: {text}\n{}", rig.read("core.log")));
    let played = Played::new(&rig.output());
    let first = first_heard(&played, seg).unwrap_or_else(|| panic!("{tag}: segment {seg} never heard"));
    let (lost, twice) = content_holes(&played);
    // every delay told from the answer on against when its frame was heard
    let answered: f64 = text.lines().find_map(|l| l.split_whitespace().skip_while(|w| *w != "answered").nth(1)?.parse().ok()).unwrap();
    let (told_n, _, told_worst) = time_errors(&played, log, |t| t as f64 > answered);
    Seen { at, offset, first, lost, twice, told_n, told_worst, err }
}

fn run(tag: &str, args: &[&str], script: &str, extra: &[&str]) -> Option<(Rig, ClientLog, String, String)> {
    let mut rig = Rig::new(tag, &fakes(), CORE).rt()?;
    let page = rig.page.display().to_string();
    let start = rig.start_file().display().to_string();
    let mut a: Vec<&str> = args.to_vec();
    a.extend_from_slice(&["--seconds", "3", "--page", &page, "--settle-after", "0.3", "--script", script, "--start-file", &start]);
    a.extend_from_slice(extra);
    // (verbose: the plugin says where each timed start's first frame went)
    let (out, log) = rig.client_env("c", &a, &[("YSE_PLUGIN_VERBOSE", "1")]);
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    let text = rig.read("c.client");
    rig.stop();
    assert!(out.status.success(), "{tag}: {err}");
    Some((rig, log, text, err))
}

/// PCM on a backend: a seek under the timed start. The first frame of the new
/// content is heard at at_ns (within a frame and the fake's pointer), nothing
/// lost or played twice, every delay told exact, the plugin's line says where
#[test]
fn a_timed_start_plays_the_first_frame_at_the_instant_answered() {
    for (tag, kodi, script) in [("spot_pcm", "5", "1.0:spot:300"), ("spot_pcm_slow_kodi", "30", "1.0:spot:300"), ("spot_pcm_late_prepare", "5", "1.0:spotx:300")] {
        let Some((rig, log, text, err)) = run(tag, PCM, script, &["--spot-kodi-ms", kodi]) else { return };
        let s = check(tag, &rig, &log, &text, err, 1);
        let core = rig.read("core.log");
        let off = (s.first - (s.at + s.offset)) / 1e6;
        eprintln!("{tag}: first frame {off:+.3} ms from at_ns; lost {}, twice {}; told {} samples worst {:.2} frames", s.lost, s.twice, s.told_n, s.told_worst);
        assert!(core.contains("timed start 1: a start"), "{tag}: {core}");
        assert!(s.err.contains("yse: timed start 1: the first frame"), "{tag}: {}", s.err);
        assert!(!s.err.contains("DEFECT"), "{tag}: {}", s.err);
        assert!(off.abs() < 0.5, "{tag}: the first frame {off:+.3} ms from the instant answered");
        assert_eq!((s.lost, s.twice), (0, 0), "{tag}");
        assert!(s.told_n > 20 && s.told_worst < 3.0, "{tag}: told {} samples, worst {:.2} frames", s.told_n, s.told_worst);
    }
}

/// A first frame after the clock's start (the request's offset: the film's
/// sound starting after its picture): at at_ns plus the offset
#[test]
fn a_timed_start_with_an_offset_plays_the_first_frame_that_much_later() {
    let tag = "spot_pcm_offset";
    let Some((rig, log, text, err)) = run(tag, PCM, "1.0:spot:300", &["--spot-offset-ms", "120"]) else { return };
    let s = check(tag, &rig, &log, &text, err, 1);
    let off = (s.first - (s.at + s.offset)) / 1e6;
    eprintln!("{tag}: offset {:.1} ms; first frame {off:+.3} ms from at_ns + offset", s.offset / 1e6);
    assert_eq!(s.offset, 120e6, "{tag}");
    assert!(off.abs() < 0.5, "{tag}: the first frame {off:+.3} ms from where it was answered");
    assert_eq!((s.lost, s.twice), (0, 0), "{tag}");
}

/// The answer on the display's grid (a 41.708 ms refresh given from the
/// request's instant): at_ns a whole number of refreshes after it
#[test]
fn a_timed_start_lands_on_the_display_grid() {
    let tag = "spot_pcm_grid";
    let Some((_rig, _log, text, _err)) = run(tag, PCM, "1.0:spot:300", &["--refresh-ms", "41.708", "--start-grid", "1"]) else { return };
    let asked: f64 = text.lines().find_map(|l| l.split_whitespace().skip_while(|w| *w != "asked").nth(1)?.parse().ok()).unwrap();
    let (_, at, _) = spot_log(&text).unwrap();
    let p = 41.708e6;
    let r = (at - asked) % p;
    let off = r.min(p - r) / 1e6;
    eprintln!("{tag}: at_ns {:.3} ms after the request: {:.3} refreshes", (at - asked) / 1e6, (at - asked) / p);
    assert!(off < 0.01, "{tag}: at_ns {off:.3} ms off the grid");
}

/// every data burst heard: (its start, its sequence), and the bursts with a bad CRC
fn bursts(rig: &Rig, fb: usize, rep: u64) -> (Vec<(f64, u32)>, u64) {
    let mut v = Vec::new();
    let mut bad = 0;
    for i in &rig.output() {
        let d = i.data();
        let st = iec::check_structure(&d, fb, rep);
        let b = check_bursts(&d, fb, &st);
        bad += b.bad_crc;
        for ((off, _), seq) in st.data.iter().zip(b.seqs.iter()) {
            v.push((i.time_of(*off), *seq));
        }
    }
    v.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
    (v, bad)
}

/// Bitstreams on the HDMI backend: the first data burst of the new content at
/// at_ns (to a pause burst's repetition), every burst whole and in order
#[test]
fn a_timed_start_on_a_bitstream_plays_its_first_burst_at_the_instant_answered() {
    for (mode, fb, rep) in [("eac3", 4usize, 4u64), ("mat", 16, 4)] {
        let tag = format!("spot_{mode}");
        let Some((rig, _log, text, err)) = run(&tag, &["--device", "yse_hdmi", "--mode", mode], "1.0:spot:300", &[]) else { return };
        let (_, at, _) = spot_log(&text).unwrap_or_else(|| panic!("{tag}: no answer: {text}"));
        let answered: f64 = text.lines().find_map(|l| l.split_whitespace().skip_while(|w| *w != "answered").nth(1)?.parse().ok()).unwrap();
        assert!(err.contains("yse: timed start 1: the first frame") && !err.contains("DEFECT"), "{tag}: {err}");
        let (b, bad) = bursts(&rig, fb, rep);
        let after: Vec<&(f64, u32)> = b.iter().filter(|x| x.0 > answered).collect();
        let first = after.first().unwrap_or_else(|| panic!("{tag}: no burst after the answer"));
        let off = (first.0 - at) / 1e6;
        let jumps = after.windows(2).filter(|w| w[1].1 != w[0].1 + 1).count();
        eprintln!("{tag}: first burst after the answer (seq {}) {off:+.3} ms from at_ns; bad {bad}, jumps after {jumps}", first.1);
        assert_eq!(bad, 0, "{tag}");
        assert_eq!(jumps, 0, "{tag}: the new content in order");
        // a pause burst's repetition at 192 kHz is 21 us; the fake's pointer a frame
        assert!(off.abs() < 0.5, "{tag}: the first burst {off:+.3} ms from the instant answered");
    }
}

/// The player's first write later than the engine's margin for it (80 ms, the
/// margin 40): the first frame cannot be at the instant; it plays as late as it
/// came, said as a DEFECT by the plugin, and the delay told is where it plays
#[test]
fn a_first_write_past_the_margin_is_said_and_told_as_it_plays() {
    let tag = "spot_pcm_late_kodi";
    let Some((rig, log, text, err)) = run(tag, PCM, "1.0:spot:300", &["--spot-kodi-ms", "80"]) else { return };
    let s = check(tag, &rig, &log, &text, err, 1);
    let off = (s.first - s.at) / 1e6;
    eprintln!("{tag}: first frame {off:+.3} ms from at_ns; told {} samples worst {:.2} frames", s.told_n, s.told_worst);
    assert!(s.err.contains("DEFECT: timed start 1: the first frame came"), "{tag}: {}", s.err);
    assert!(off > 0.0, "{tag}");
    assert_eq!((s.lost, s.twice), (0, 0), "{tag}");
    assert!(s.told_worst < 3.0, "{tag}: told worst {:.2} frames", s.told_worst);
}

/// On the renderer route (a stand-in renderer, 20 ms declared, 10 ms lead): the core cuts the
/// stream at the request, the renderer starts over, and the engine answers once its latency is
/// measured again; the player's own cut at its first write then cuts nothing more. The first
/// frame is heard at the instant answered, nothing told for a gap is dropped, every delay told
/// from the answer on is when it is heard. (Before: the player's cut came with the first write,
/// after the answer, and 670 frames told for the gap were dropped here, 190 to 290 ms at the
/// box's seeks)
#[test]
fn a_timed_start_on_the_renderer_route_plays_the_first_frame_at_the_instant_answered() {
    for (tag, kodi, script) in [("spot_vs", "5", "1.0:spot:300"), ("spot_vs_slow_kodi", "30", "1.0:spot:300"), ("spot_vs_late_prepare", "5", "1.0:spotx:300")] {
        let Some(mut rig) = Rig::new(tag, &fakes(), CORE).rt() else { return };
        let page = rig.page.display().to_string();
        let start = rig.start_file().display().to_string();
        let mut stub = rig.stub_spawn("r", &["--lead-ms", "10", "--declared-ms", "20"]);
        wait_for(&rig, "core.log", "renderer attached", 5);
        let args = ["--device", "yse", "--mode", "pcm", "--format", "s32", "--channels", "2", "--rate", "48000", "--seconds", "3", "--page", &page, "--settle-after", "0.3", "--script", script, "--start-file", &start, "--spot-kodi-ms", kodi];
        let (out, log) = rig.client("c", &args);
        let err = String::from_utf8_lossy(&out.stderr).to_string();
        let text = rig.read("c.client");
        let _ = stub.kill();
        rig.stop();
        assert!(out.status.success(), "{tag}: {err}");
        let s = check(tag, &rig, &log, &text, err, 1);
        let core = rig.read("core.log");
        let off = (s.first - (s.at + s.offset)) / 1e6;
        // how long the answer took (the request to the answer, the player's clock stopped)
        let asked: f64 = text.lines().find_map(|l| l.split_whitespace().skip_while(|w| *w != "asked").nth(1)?.parse().ok()).unwrap();
        let answered: f64 = text.lines().find_map(|l| l.split_whitespace().skip_while(|w| *w != "answered").nth(1)?.parse().ok()).unwrap();
        eprintln!("{tag}: first frame {off:+.3} ms from at_ns; lost {}, twice {}; told {} samples worst {:.2} frames; answered {:.1} ms after the request", s.lost, s.twice, s.told_n, s.told_worst, (answered - asked) / 1e6);
        assert!(core.contains("timed start 1: a start"), "{tag}: {core}");
        assert!(!s.err.contains("DEFECT") && !core.contains("DEFECT"), "{tag}: {}\n{core}", s.err);
        assert!(off.abs() < 0.5, "{tag}: the first frame {off:+.3} ms from the instant answered\n{core}");
        assert!(!core.contains("told for the gap dropped"), "{tag}: {core}");
        assert!(core.contains("answered once the renderer's latency is measured again"), "{tag}: {core}");
        assert_eq!((s.lost, s.twice), (0, 0), "{tag}");
        assert!(s.told_n > 20 && s.told_worst < 3.0, "{tag}: told {} samples, worst {:.2} frames", s.told_n, s.told_worst);
    }
}

/// The renderer route with a renderer that keeps its latency across a cut (`--keeps`, its HELLO's
/// YSE_RFLAG_KEEPS; binaurald's, Olivier 2026-12-07): the core's cut at the request moves the
/// release on by what it skips and its fit by as much, nothing measured again, and the start is
/// answered at once (a tick or two: the cut's latch in the hold), not once the renderer's latency
/// is measured again (22 to 24 ms here before). The first frame is heard at the instant answered
/// to a frame, nothing told for the gap is dropped, every delay told from the answer on is when it
/// is heard.
#[test]
fn a_timed_start_on_a_renderer_keeping_its_latency_is_answered_at_once() {
    for (tag, kodi, script) in [("spot_keeps", "5", "1.0:spot:300"), ("spot_keeps_slow_kodi", "30", "1.0:spot:300"), ("spot_keeps_late_prepare", "5", "1.0:spotx:300")] {
        let Some(mut rig) = Rig::new(tag, &fakes(), CORE).rt() else { return };
        let page = rig.page.display().to_string();
        let start = rig.start_file().display().to_string();
        let mut stub = rig.stub_spawn("r", &["--lead-ms", "10", "--declared-ms", "20", "--keeps", "1"]);
        wait_for(&rig, "core.log", "renderer attached", 5);
        let args = ["--device", "yse", "--mode", "pcm", "--format", "s32", "--channels", "2", "--rate", "48000", "--seconds", "3", "--page", &page, "--settle-after", "0.3", "--script", script, "--start-file", &start, "--spot-kodi-ms", kodi];
        let (out, log) = rig.client("c", &args);
        let err = String::from_utf8_lossy(&out.stderr).to_string();
        let text = rig.read("c.client");
        let _ = stub.kill();
        rig.stop();
        assert!(out.status.success(), "{tag}: {err}");
        let s = check(tag, &rig, &log, &text, err, 1);
        let core = rig.read("core.log");
        let off = (s.first - (s.at + s.offset)) / 1e6;
        let asked: f64 = text.lines().find_map(|l| l.split_whitespace().skip_while(|w| *w != "asked").nth(1)?.parse().ok()).unwrap();
        let answered: f64 = text.lines().find_map(|l| l.split_whitespace().skip_while(|w| *w != "answered").nth(1)?.parse().ok()).unwrap();
        let took = (answered - asked) / 1e6;
        // the landing: frames told for the gap dropped (above 0) or silence first (below)
        let landed: Option<i64> = core.lines().find(|l| l.contains("on the renderer, its latency measured: content from client frame")).and_then(|l| {
            let w: Vec<&str> = l.split_whitespace().collect();
            let i = w.iter().position(|x| *x == "frames")?;
            let n: i64 = w[i - 1].parse().ok()?;
            Some(if l.contains("told for the gap dropped") { n } else { -n })
        });
        eprintln!("{tag}: answered {took:.2} ms after the request; first frame {off:+.4} ms from at_ns; landed {landed:?}; lost {}, twice {}; told {} samples worst {:.2} frames", s.lost, s.twice, s.told_n, s.told_worst);
        assert!(core.contains("kept by the renderer"), "{tag}: {core}");
        assert!(!core.contains("answered once the renderer's latency is measured again") || !core.contains("timed start 1: a start on the renderer route"), "{tag}: {core}");
        assert!(!s.err.contains("DEFECT") && !core.contains("DEFECT"), "{tag}: {}\n{core}", s.err);
        assert!(took < 3.0, "{tag}: answered {took:.2} ms after the request");
        assert!(off.abs() < 0.02, "{tag}: the first frame {off:+.4} ms from the instant answered\n{core}");
        assert!(landed.is_some_and(|n| n <= 0), "{tag}: frames told for the gap dropped: {landed:?}\n{core}");
        assert_eq!((s.lost, s.twice), (0, 0), "{tag}");
        assert!(s.told_n > 20 && s.told_worst < 3.0, "{tag}: told {} samples, worst {:.2} frames", s.told_n, s.told_worst);
    }
}

/// A seek right after a timed start's answer, before its first frame (Kodi's seek again, the
/// box's soak14 12-10: 2 ms after), then another timed start: the seek's latch ends the first
/// start's hold, and the seek's own hold takes its place in the same tick, the renderer fed
/// silence at the release clock while Kodi caches. So the second start's cut is kept too and
/// answered at once. Before, the seek had no hold (the old one still there when the seek's was
/// made, dropped only the tick after): the release ran on over the empty ring, the renderer read
/// all of it, the release clock stopped as for a stream run dry, and the second start's cut found
/// no clock to keep: the renderer started over, the answer waited for its latency measured again
#[test]
fn a_seek_before_a_timed_starts_first_frame_keeps_the_renderers_latency_for_the_next() {
    let tag = "spot_keeps_seek_in_hold";
    let Some(mut rig) = Rig::new(tag, &fakes(), CORE).rt() else { return };
    let page = rig.page.display().to_string();
    let start = rig.start_file().display().to_string();
    let mut stub = rig.stub_spawn("r", &["--lead-ms", "10", "--declared-ms", "20", "--keeps", "1"]);
    wait_for(&rig, "core.log", "renderer attached", 5);
    // the second start's event at the same instant of the stream: it comes before the first's
    // first frame is written (Kodi's 5 ms after its answer)
    let args = ["--device", "yse", "--mode", "pcm", "--format", "s32", "--channels", "2", "--rate", "48000", "--seconds", "3", "--page", &page, "--settle-after", "0.3", "--script", "1.0:spot:300,1.0:spot:300", "--start-file", &start, "--spot-kodi-ms", "5"];
    let (out, _log) = rig.client("c", &args);
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    let text = rig.read("c.client");
    let _ = stub.kill();
    rig.stop();
    assert!(out.status.success(), "{tag}: {err}");
    let core = rig.read("core.log");
    eprintln!("{}", core.lines().filter(|l| l.contains("timed start") || l.contains("held") || l.contains("kept by") || l.contains("latch while") || l.contains("on the renderer,") || l.contains("released")).collect::<Vec<_>>().join("\n"));
    let cuts: Vec<&str> = core.lines().filter(|l| l.contains("the timed start's cut at client frame")).collect();
    assert_eq!(cuts.len(), 2, "{tag}: two timed starts: {cuts:#?}");
    assert!(core.contains("a latch while the renderer's latency was measured: no landing"), "{tag}: the seek did not come in the first start's hold\n{core}");
    assert!(cuts.iter().all(|l| l.contains("the renderer keeps its latency")), "{tag}: {cuts:#?}");
    assert!(!core.contains("answered once the renderer's latency is measured again"), "{tag}: {core}");
    assert!(!err.contains("DEFECT") && !core.contains("DEFECT"), "{tag}: {err}\n{core}");
    // both answered at once
    let took: Vec<f64> = text
        .lines()
        .filter(|l| l.starts_with("# spotstart seq"))
        .filter_map(|l| {
            let num = |k: &str| l.split_whitespace().skip_while(|w| *w != k).nth(1)?.parse::<f64>().ok();
            Some((num("answered")? - num("asked")?) / 1e6)
        })
        .collect();
    assert!(took.len() == 2 && took.iter().all(|&t| t < 3.0), "{tag}: answered after {took:?} ms");
}

/// Bitstreams on the renderer route with a renderer keeping its latency across a cut (E-AC-3 and
/// MAT, the renderer decoding both: --codecs 0x1bc): the timed start answered at once (two core
/// ticks, as for PCM), the new content's first burst out of the renderer at the instant answered
/// (to a pause burst's repetition and the fake's pointer), every burst whole and in order.
#[test]
fn a_timed_start_of_a_bitstream_on_a_renderer_keeping_its_latency_is_answered_at_once() {
    for (mode, fb, rep) in [("eac3", 4usize, 4u64), ("mat", 16, 4)] {
        let tag = format!("spot_keeps_{mode}");
        let Some(mut rig) = Rig::new(&tag, &fakes(), CORE).rt() else { return };
        let page = rig.page.display().to_string();
        let start = rig.start_file().display().to_string();
        let mut stub = rig.stub_spawn("r", &["--lead-ms", "10", "--declared-ms", "20", "--codecs", "0x1bc", "--keeps", "1"]);
        wait_for(&rig, "core.log", "renderer attached", 5);
        let args = ["--device", "yse_hdmi", "--mode", mode, "--seconds", "3", "--page", &page, "--settle-after", "0.3", "--script", "1.0:spot:300", "--start-file", &start];
        let (out, _log) = rig.client("c", &args);
        let err = String::from_utf8_lossy(&out.stderr).to_string();
        let text = rig.read("c.client");
        let _ = stub.kill();
        rig.stop();
        assert!(out.status.success(), "{tag}: {err}");
        let core = rig.read("core.log");
        let (_, at, _) = spot_log(&text).unwrap_or_else(|| panic!("{tag}: no answer: {text}\n{core}"));
        let asked: f64 = text.lines().find_map(|l| l.split_whitespace().skip_while(|w| *w != "asked").nth(1)?.parse().ok()).unwrap();
        let answered: f64 = text.lines().find_map(|l| l.split_whitespace().skip_while(|w| *w != "answered").nth(1)?.parse().ok()).unwrap();
        let took = (answered - asked) / 1e6;
        let (b, _) = bursts(&rig, fb, rep);
        // bad bursts after the answer: the stand-in renderer's output plays on what it held of
        // before the cut (a burst it had read part of, then its silence: not a renderer's, which
        // decodes), the new content's are all after the answer
        let bad = bad_bursts_after(&rig, fb, rep, answered);
        let after: Vec<&(f64, u32)> = b.iter().filter(|x| x.0 > answered).collect();
        let first = after.first().unwrap_or_else(|| panic!("{tag}: no burst after the answer"));
        let off = (first.0 - at) / 1e6;
        let jumps = after.windows(2).filter(|w| w[1].1 != w[0].1 + 1).count();
        eprintln!("{tag}: answered {took:.2} ms after the request; the first burst after it (seq {}) {off:+.3} ms from at_ns; bad after it {bad}, jumps after {jumps}", first.1);
        assert!(core.contains("kept by the renderer"), "{tag}: {core}");
        assert!(!err.contains("DEFECT") && !core.contains("DEFECT"), "{tag}: {err}\n{core}");
        assert!(took < 3.0, "{tag}: answered {took:.2} ms after the request");
        assert_eq!(bad, 0, "{tag}");
        assert_eq!(jumps, 0, "{tag}: the new content in order");
        assert!(off.abs() < 0.5, "{tag}: the first burst {off:+.3} ms from the instant answered");
    }
}

/// Bursts after `from` (raw ns) whose payload's CRC is wrong
fn bad_bursts_after(rig: &Rig, fb: usize, rep: u64, from: f64) -> usize {
    let mut bad = 0;
    for i in &rig.output() {
        let d = i.data();
        let st = iec::check_structure(&d, fb, rep);
        for (off, h) in &st.data {
            let a = *off as usize * fb + 8;
            let len = h.payload_bytes();
            if a + len > d.len() || i.time_of(*off) <= from {
                continue;
            }
            let p = &d[a..a + len];
            if len < 8 || crc32(&p[..len - 4]) != u32::from_le_bytes([p[len - 4], p[len - 3], p[len - 2], p[len - 1]]) {
                bad += 1;
            }
        }
    }
    bad
}

/// A hold for the renderer's latency never holds the player on a measurement that does not
/// come: the frames it is told played are taken at that pace (`service_render`). On the box
/// (12-09) Kodi's write waited 22 to 113 s in such holds, the plugin's stall bound off for the
/// core's wait on purpose, every Kodi action swallowed meanwhile, the last time until Kodi
/// crashed; with the hold's bounds, still as long as the bound (6 s: soak15 12-11, Kodi's
/// AddPackets and flushes timing out). Each case is a bitstream at Virtual Sound On mid-stream
/// (no make before break: held on the renderer from the On) or a timed start:
/// - `hold_map_stops`: the renderer publishes 4 samples and then none (`--maps`;
///   the box: 3 to 5 samples, binaurald's told latency running away after a kept cut). Ended
///   2 s after the last sample (`HOLD_MAP_GAP_NS`), a DEFECT, the content goes on.
/// - `hold_map_never`: no mapping at all (`--map-after-ms` past the run). Ended at 6 s
///   (`HOLD_FIRST_MAP_NS`, past the box's longest first mapping, 4.87 s).
/// - `hold_cut_late`: a timed start whose cut the renderer takes 1 s late (`--cut-late-ms`; the
///   box 01:07, 2 s): the timed start goes unanswered at 461 ms, the player starting as it
///   would; the hold made at the cut then is no timed start's and lands once measured. Before,
///   it waited for an answer given up already: held 22 s with its latency measured.
///
/// The player's writes never wait as long as Kodi's deadline on its sink (this accepted the
/// bound and a period, 6.3 s, before), no write fails, the plugin never calls the stream
/// stalled
#[test]
fn a_hold_whose_renderer_never_says_when_it_plays_never_holds_the_player() {
    for (tag, stubx, script, said) in [
        ("hold_map_stops", vec!["--maps", "4"], "", "its mapping stopped"),
        ("hold_map_never", vec!["--map-after-ms", "60000"], "", "no mapping from the renderer in"),
        ("hold_cut_late", vec!["--cut-late-ms", "1000:1000"], "3.0:spotx:300", ""),
    ] {
        let Some(mut rig) = Rig::new(tag, &fakes(), CORE).rt() else { return };
        let page = rig.page.display().to_string();
        let start = rig.start_file().display().to_string();
        // the client's E-AC-3 writes: one burst, four blocks of 1536
        const CHUNK: u64 = 6144;
        let mut sa = vec!["--lead-ms", "10", "--declared-ms", "20", "--codecs", "0x1bc"];
        sa.extend(stubx.iter().copied());
        let mut args = vec!["--device", "yse_hdmi", "--mode", "eac3", "--seconds", "9", "--page", &page, "--settle-after", "0.3", "--start-file", &start];
        if !script.is_empty() {
            args.extend(["--script", script]);
        }
        let mut stub = rig.stub_spawn_gated("r", &sa);
        let mut c = rig.client_spawn("c", &args);
        std::thread::sleep(Duration::from_millis(1500));
        rig.go("r");
        let ok = c.wait().unwrap().success();
        let _ = stub.kill();
        let err = rig.read("c.stderr");
        let log = rig.client_log("c");
        rig.stop();
        let core = rig.read("core.log");
        // the longest the player waited in a write, against its own cadence and a period
        let waits = write_waits(&log);
        let gap = waits.iter().copied().fold(0.0, f64::max);
        // and at Virtual Sound On, the old backend's play-out once: the frames it still plays
        // are told played at its pace before the hold's ("to the renderer (backend 0 plays out")
        let play_out: f64 = core.lines().find_map(|l| l.split("plays out ").nth(1)?.split(" ms").next()?.parse().ok()).unwrap_or(0.0);
        let bound = write_wait_bound_ms(&log, CHUNK) + play_out;
        eprintln!(
            "{tag}: the longest wait between the player's writes {gap:.1} ms (bound {bound:.1} ms); write errors {}, xruns {:?}; {}",
            log.write_errors,
            log.xruns,
            core.lines().filter(|l| l.contains("DEFECT") || l.contains("its latency measured")).collect::<Vec<_>>().join(" | ")
        );
        assert!(ok, "{tag}: {err}");
        if said.is_empty() {
            assert!(core.contains("DEFECT timed start") && core.contains("its latency measured"), "{tag}: {core}");
            assert!(!core.contains("the content goes on unmeasured"), "{tag}: {core}");
        } else {
            assert!(core.contains(&format!("the content goes on unmeasured ({said}")), "{tag}: {core}");
        }
        assert!(!err.contains("took nothing from this stream"), "{tag}: {err}");
        assert_eq!((log.write_errors, log.xruns.len()), (0, 0), "{tag}: {err}");
        assert!(gap < bound, "{tag}: the player waited {gap:.1} ms for a write, past {bound:.1} ms");
    }
}

/// A renderer whose reads stopped while its mapping runs on, the same frame told heard later by
/// the time since (`--stale-map-ms`; the box 12-09: binaurald after a kept cut, its told latency
/// running 1 s a second). Those are no samples of when it plays: a timed start a second into it
/// is answered where a frame written now plays, at once on the kept fit, not by the time the
/// mapping ran on. Before, the fit restarted on them: timed start 853 on the box was answered
/// 5328 ms ahead after a 4.9 s paused seek, and Kodi corrected 2.8 s
#[test]
fn a_renderer_mapping_the_same_frame_later_and_later_is_no_measurement() {
    let tag = "spot_stale_map";
    let Some(mut rig) = Rig::new(tag, &fakes(), CORE).rt() else { return };
    let page = rig.page.display().to_string();
    let start = rig.start_file().display().to_string();
    let mut stub = rig.stub_spawn("r", &["--lead-ms", "10", "--declared-ms", "20", "--keeps", "1", "--stale-map-ms", "1500"]);
    wait_for(&rig, "core.log", "renderer attached", 5);
    let args = [PCM, &["--seconds", "4", "--page", &page, "--settle-after", "0.3", "--script", "2.6:spot:300", "--start-file", &start]].concat();
    let (out, _log) = rig.client("c", &args);
    let _ = stub.kill();
    rig.stop();
    let core = rig.read("core.log");
    let ahead: Option<f64> = core.lines().find_map(|l| l.split("the clock's start in ").nth(1)?.split(" ms").next()?.parse().ok());
    eprintln!("{tag}: answered {ahead:?} ms ahead; {}", core.lines().filter(|l| l.contains("reads stopped") || l.contains("timed start") || l.contains("DEFECT")).collect::<Vec<_>>().join(" | "));
    assert!(out.status.success());
    assert!(core.contains("its reads stopped, no sample of when it plays"), "{core}");
    let ahead = ahead.unwrap_or_else(|| panic!("{tag}: no answer: {core}"));
    // the player's first write 40 ms out, a tick, the renderer's lead and declared latency
    assert!(ahead < 150.0, "{tag}: answered {ahead:.1} ms ahead");
}

/// The plugin's word on a timed start's first frame is the frame's own: the instant answered
/// against where a frame written now plays, both at the one instant the told delay is for and
/// unrounded. Read a little later, or each rounded, a first frame on the instant to a fraction
/// of a frame was said 1 frame (0.02 ms) too late, a DEFECT, 1 run in about 23 under a full
/// suite's load, the frame measured on time. Here every instant the plugin reads comes 200 us
/// before it goes on (test/late_shim.c `YSE_LATE_PLUGIN_CLOCK_US`), as a player preempted right
/// after it read the told delay: no DEFECT, the first frame on the instant answered (two reads,
/// the told delay's and the placement's: "the first frame came 0.19 ms too late" every run)
#[test]
fn a_timed_start_preempted_while_placed_is_said_as_it_plays() {
    let tag = "spot_preempt";
    let Some(mut rig) = Rig::new(tag, &fakes(), CORE).rt() else { return };
    let page = rig.page.display().to_string();
    let start = rig.start_file().display().to_string();
    let mut stub = rig.stub_spawn("r", &["--lead-ms", "10", "--declared-ms", "20", "--keeps", "1"]);
    wait_for(&rig, "core.log", "renderer attached", 5);
    let args = ["--device", "yse", "--mode", "pcm", "--format", "s32", "--channels", "2", "--rate", "48000", "--seconds", "3", "--page", &page, "--settle-after", "0.3", "--script", "1.0:spot:300", "--start-file", &start, "--spot-kodi-ms", "5"];
    let shim = build_dir().join("late_shim.so").display().to_string();
    let (out, log) = rig.client_env("c", &args, &[("LD_PRELOAD", shim.as_str()), ("YSE_LATE_PLUGIN_CLOCK_US", "200"), ("YSE_PLUGIN_VERBOSE", "1")]);
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    let text = rig.read("c.client");
    let _ = stub.kill();
    rig.stop();
    assert!(out.status.success(), "{tag}: {err}");
    let s = check(tag, &rig, &log, &text, err, 1);
    let off = (s.first - (s.at + s.offset)) / 1e6;
    eprintln!("{tag}: first frame {off:+.4} ms from at_ns; lost {}, twice {}; {}", s.lost, s.twice, s.err.lines().filter(|l| l.contains("timed start")).collect::<Vec<_>>().join(" | "));
    assert!(!s.err.contains("DEFECT"), "{tag}: {}", s.err);
    assert!(s.err.contains("timed start 1: the first frame"), "{tag}: {}", s.err);
    assert!(off.abs() < 0.02, "{tag}: the first frame {off:+.4} ms from the instant answered");
    assert_eq!((s.lost, s.twice), (0, 0), "{tag}");
}

/// A renderer keeping its latency whose latency moves at a timed start's kept cut, after which
/// its mapping stops (`--kept-cut-remap`; the box, soak15 12-11: binaurald's told latency 161.0
/// -> 162.7 ms after the cut, 2 samples, then none): the fit starts over on one sample, the
/// timed start goes unanswered, and the player goes on 40 ms later as Kodi does: writing
/// (`spot_unanswered`), with a prepare first (`spot_unanswered_gen`, Kodi's resume), or with
/// another timed start (`spot_unanswered_seek`). Before, the latch's hold, kept on the settled
/// pair while the fit restarted, waited 6 s for 16 samples that never came, nothing taken from
/// the player, Kodi's write waiting the whole time (77 such holds in soak15, every AddPackets
/// timeout and failed flush inside one). Asserted:
/// - the player's longest wait in a write (two writes with no event of its own between them)
///   within what the hold's mechanics allow (`write_wait_bound_ms`; Kodi's own deadlines, a flush
///   given up after 2 s and AddPackets after its delay and 2 s, far past it);
/// - with no new cut the renderer starts over at (resume, gen), no hold waiting for its first
///   mapping ("no mapping from the renderer in"): its mapping stopped, counted from its last
///   sample. The second timed start's cut finds the renderer's release run out and starts it
///   over (`seek`): a renderer starting over is waited for up to its first mapping's bound
///   (HOLD_FIRST_MAP_NS), the player's frames taken meanwhile as they are told played
#[test]
fn a_timed_start_unanswered_on_a_kept_cut_never_holds_the_player() {
    for (tag, script) in [("spot_unanswered", "2.0:spot:40"), ("spot_unanswered_gen", "2.0:spot:40,2.0:gen"), ("spot_unanswered_seek", "2.0:spot:40,2.0:spot:40")] {
        let Some(mut rig) = Rig::new(tag, &fakes(), CORE).rt() else { return };
        let page = rig.page.display().to_string();
        let start = rig.start_file().display().to_string();
        // its latency 2 ms later at the first kept cut 1.2 s in (the timed start's: the player
        // writes 2 s of content first), then no mapping
        // the client's PCM writes: a period
        const CHUNK: u64 = 2400;
        let mut stub = rig.stub_spawn("r", &["--lead-ms", "10", "--declared-ms", "20", "--keeps", "1", "--kept-cut-remap", "1200:2"]);
        wait_for(&rig, "core.log", "renderer attached", 5);
        let args = [PCM, &["--format", "s32", "--channels", "2", "--rate", "48000", "--seconds", "5", "--page", &page, "--settle-after", "0.3", "--script", script, "--start-file", &start, "--spot-kodi-ms", "40"]].concat();
        let (out, log) = rig.client("c", &args);
        let err = String::from_utf8_lossy(&out.stderr).to_string();
        let _ = stub.kill();
        rig.stop();
        let core = rig.read("core.log");
        let stub_log = rig.read("r.stub");
        // the longest the player waited in a write, against its own cadence and a period
        let waits = write_waits(&log);
        let gap = waits.iter().copied().fold(0.0, f64::max);
        let bound = write_wait_bound_ms(&log, CHUNK);
        eprintln!(
            "{tag}: the longest wait in a write {gap:.1} ms (bound {bound:.1} ms); write errors {}, xruns {}; {}",
            log.write_errors,
            log.xruns.len(),
            core.lines().filter(|l| l.contains("DEFECT") || l.contains("on the renderer,") || l.contains("latch while") || l.contains("no kept hold") || l.contains("timed start")).collect::<Vec<_>>().join("\n  ")
        );
        assert!(out.status.success(), "{tag}: {err}");
        assert!(stub_log.contains("remapped"), "{tag}: the stand-in's latency never moved: {stub_log}");
        assert!(core.contains("DEFECT timed start 1: the renderer's latency not measured again"), "{tag}: the timed start was answered\n{core}");
        assert!(gap < bound, "{tag}: the player waited {gap:.1} ms in a write, past {bound:.1} ms\n{core}");
        if !tag.ends_with("_seek") {
            assert!(!core.contains("no mapping from the renderer in"), "{tag}: {core}");
        }
        assert!(!err.contains("took nothing from this stream"), "{tag}: {err}");
    }
}

/// The first content run of segment `seg` heard: (its first frame's index in the segment, when)
fn first_run(played: &Played, seg: u32) -> Option<(u32, f64)> {
    let r = played.runs.iter().filter(|r| r.0 == seg).min_by_key(|r| r.2)?;
    Some((r.1, played.time_of(r.2)?))
}

/// A timed start on a renderer keeping its latency whose first write comes well after the
/// instant answered (the player's path 200 ms, the answer ~58 ms out): the hold takes the
/// frames told played at that pace once the player runs, and the landing the rest. Together
/// they drop what the landing alone would: the first frame heard is the one the told line says
/// for its instant, to two frames (the stand-in's output pointer and the rounding of each)
#[test]
fn a_late_first_write_on_a_renderer_keeping_its_latency_is_heard_where_told() {
    let tag = "spot_keeps_late_kodi";
    let Some(mut rig) = Rig::new(tag, &fakes(), CORE).rt() else { return };
    let page = rig.page.display().to_string();
    let start = rig.start_file().display().to_string();
    let mut stub = rig.stub_spawn("r", &["--lead-ms", "10", "--declared-ms", "20", "--keeps", "1"]);
    wait_for(&rig, "core.log", "renderer attached", 5);
    let args = [PCM, &["--format", "s32", "--channels", "2", "--rate", "48000", "--seconds", "3", "--page", &page, "--settle-after", "0.3", "--script", "1.0:spot:300", "--start-file", &start, "--spot-kodi-ms", "200"]].concat();
    let (out, _log) = rig.client("c", &args);
    let text = rig.read("c.client");
    let _ = stub.kill();
    rig.stop();
    assert!(out.status.success());
    let core = rig.read("core.log");
    let (_, at, offset) = spot_log(&text).unwrap_or_else(|| panic!("{tag}: no answer\n{core}"));
    let played = Played::new(&rig.output());
    let (idx, t) = first_run(&played, 1).unwrap_or_else(|| panic!("{tag}: segment 1 never heard\n{core}"));
    let told = (t - (at + offset)) * 48000.0 / 1e9;
    eprintln!(
        "{tag}: the first frame heard {idx} at {:+.3} ms from the instant answered: the told line says frame {told:.1}; {}",
        (t - (at + offset)) / 1e6,
        core.lines().filter(|l| l.contains("timed start") || l.contains("on the renderer,") || l.contains("later on the hold")).collect::<Vec<_>>().join(" | ")
    );
    assert!(core.contains("on the renderer, a timed start: the renderer keeps its latency"), "{tag}: {core}");
    assert!((idx as f64 - told).abs() <= 2.0, "{tag}: the first frame heard {idx}, the told line's {told:.1}\n{core}");
}

/// The instant on a line of the client's log starting with `head` ("# clockstop 123")
fn client_mark(text: &str, head: &str) -> Option<u64> {
    text.lines().find_map(|l| l.strip_prefix(head)?.split_whitespace().next()?.parse().ok())
}

/// What was heard of an E-AC-3 stream: each burst the client wrote carries its seq, one every
/// 6144 frames (four blocks of 1536) from the client's first frame. (seq, when), in time order
fn heard_bursts(rig: &Rig) -> Vec<(u32, f64)> {
    let mut heard: Vec<(u32, f64)> = Vec::new();
    for i in rig.output() {
        let d = i.data();
        let st = iec::check_structure(&d, i.fb, 4);
        let b = check_bursts(&d, i.fb, &st);
        let ok: Vec<u64> = st.data.iter().map(|x| x.0).collect();
        for (q, off) in b.seqs.iter().zip(ok) {
            heard.push((*q, i.time_of(off)));
        }
    }
    heard.sort_by(|x, y| x.1.partial_cmp(&y.1).unwrap());
    heard
}

/// A pause in a hold for the renderer's latency (review F4): Virtual Sound On under a bitstream,
/// the renderer 3 s from its first read to saying when it plays, and the player's clock stopped
/// and its sink paused for 1 s inside that (no pause hold is taken while a latency hold holds
/// the ring). A device's output stands while its player is paused: the frames told played
/// across the pause (the written frames less the told delay, from the player's last look before
/// it paused to its first after it resumed) are those of the time it ran, the paused span not
/// among them, and the first burst heard after the resume is the frame at the pause, where the
/// told line says for its instant. Before, the told line ran on through the pause: 1 s more told played, taken at that
/// pace and dropped at the resume. (The sink pauses at the clock's stop, `--late-ms 0`: Kodi's
/// own pause comes later, and the page's new generation at the stop, a LAND the paced drops
/// reach first, ends the hold before it, the release then standing for the clock)
#[test]
fn a_pause_in_a_hold_for_the_renderers_latency_is_told_as_a_pause() {
    let tag = "hold_pause";
    let Some(mut rig) = Rig::new(tag, &fakes(), CORE).rt() else { return };
    let page = rig.page.display().to_string();
    let mut stub = rig.stub_spawn_gated("r", &["--lead-ms", "10", "--declared-ms", "20", "--codecs", "0x1bc", "--map-after-ms", "3000"]);
    let mut c = rig.client_spawn("c", &["--device", "yse_hdmi", "--mode", "eac3", "--seconds", "8", "--page", &page, "--settle-after", "0.3", "--script", "2.6:stop:1000", "--late-ms", "0"]);
    std::thread::sleep(Duration::from_millis(1500));
    rig.go("r");
    let ok = c.wait().unwrap().success();
    let _ = stub.kill();
    let log = rig.client_log("c");
    let text = rig.read("c.client");
    rig.stop();
    let core = rig.read("core.log");
    assert!(ok, "{tag}: {}", rig.read("c.stderr"));
    let (stop, start) = (client_mark(&text, "# held at ").expect("a pause"), client_mark(&text, "# resumed at ").expect("a resume"));
    let rate = log.opens[0].0 as f64;
    let before = log.samples.iter().rfind(|s| s.t2 < stop).expect("a look before the stop");
    let after = log.samples.iter().find(|s| s.t1 > start).expect("a look after the restart");
    let told = |s: &DelaySample| s.written as f64 - s.delay as f64;
    let ran = ((after.t2 - before.t2) - (start - stop)) as f64 * rate / 1e9;
    let heard = heard_bursts(&rig);
    let first = heard.iter().find(|h| h.1 > start as f64).copied();
    let (q, t) = first.unwrap_or_else(|| panic!("{tag}: nothing heard after the resume\n{core}"));
    // the frame at the pause: the client's write position at its clock's stop (the page's new
    // generation there, a LAND)
    let paused_at = log.events.iter().find(|e| e.0 == "stop").expect("the pause").3;
    // the told line at that instant: the player's last look before it, then the time since
    let s = log.samples.iter().rfind(|s| (s.t2 as f64) < t).expect("a look before it");
    let line = told(s) + (t - s.t2 as f64) * rate / 1e9;
    eprintln!("{tag}: {} bursts heard; the first after the resume {q} (frame {}), the frame at the pause {paused_at}, the told line's {line:.0} for its instant", heard.len(), q as u64 * 6144);
    let moved = told(after) - told(before);
    eprintln!(
        "{tag}: told played across the pause {:.1} ms, the player ran {:.1} ms of it (paused {:.1} ms); {}",
        moved / rate * 1e3,
        ran / rate * 1e3,
        (start - stop) as f64 / 1e6,
        core.lines().filter(|l| l.contains("the player paused") || l.contains("the player resumed") || l.contains("its latency measured") || l.contains("DEFECT")).collect::<Vec<_>>().join(" | ")
    );
    assert!(core.contains("the told line stands"), "{tag}: the pause was not in the hold\n{core}");
    assert!(!core.contains("DEFECT"), "{tag}: {core}");
    // the first heard after the resume is the frame at the pause, where the told line says (to
    // the burst it lands in: a bitstream lands on a burst)
    assert_eq!(q as u64 * 6144, paused_at, "{tag}: the first burst heard after the resume");
    assert!((q as f64 * 6144.0 - line).abs() <= 6144.0, "{tag}: the first burst heard after the resume is frame {}, the told line's {line:.0}", q as u64 * 6144);
    // a tick's publish and the player's look each, at the told pace
    assert!((moved - ran).abs() < 0.004 * rate, "{tag}: told played {:.1} ms across the pause, the player ran {:.1} ms", moved / rate * 1e3, ran / rate * 1e3);
}

/// A LAND in a hold for the renderer's latency (review F6): Virtual Sound On under a bitstream,
/// the renderer 3 s from its first read to saying when it plays, and the page's generation
/// moved (Kodi's new stream timing, a LAND at the write position) inside that, once the hold's
/// paced drops began. The LAND ends the hold (on as after a seek) and the hold made in its
/// place lands once the renderer says when it plays. The first burst heard after the LAND is
/// the one the told line says for its instant (the player's last look before it: written less
/// the told delay, then the time since at the rate): the frames the paced drops took and those
/// the landing dropped together the told line's, none counted twice
#[test]
fn a_land_in_a_hold_for_the_renderers_latency_is_heard_on_the_told_line() {
    let tag = "hold_land";
    let Some(mut rig) = Rig::new(tag, &fakes(), CORE).rt() else { return };
    let page = rig.page.display().to_string();
    let mut stub = rig.stub_spawn_gated("r", &["--lead-ms", "10", "--declared-ms", "20", "--codecs", "0x1bc", "--map-after-ms", "3000"]);
    let mut c = rig.client_spawn("c", &["--device", "yse_hdmi", "--mode", "eac3", "--seconds", "8", "--page", &page, "--settle-after", "0.3", "--script", "2.6:gen"]);
    std::thread::sleep(Duration::from_millis(1500));
    rig.go("r");
    let ok = c.wait().unwrap().success();
    let _ = stub.kill();
    let log = rig.client_log("c");
    rig.stop();
    let core = rig.read("core.log");
    assert!(ok, "{tag}: {}", rig.read("c.stderr"));
    let at = log.events.iter().find(|e| e.0 == "gen").expect("the LAND").2 as f64;
    let rate = log.opens[0].0 as f64;
    let heard = heard_bursts(&rig);
    let (q, t) = heard.iter().find(|h| h.1 > at).copied().unwrap_or_else(|| panic!("{tag}: nothing heard after the LAND\n{core}"));
    let s = log.samples.iter().rfind(|s| (s.t2 as f64) < t).expect("a look before it");
    let line = s.written as f64 - s.delay as f64 + (t - s.t2 as f64) * rate / 1e9;
    eprintln!(
        "{tag}: the first burst heard after the LAND {q} (frame {}), the told line's frame {line:.0} for its instant; {}",
        q as u64 * 6144,
        core.lines().filter(|l| l.contains("latch while") || l.contains("its latency measured") || l.contains("DEFECT")).collect::<Vec<_>>().join(" | ")
    );
    assert!(core.contains("a latch while the renderer's latency was measured"), "{tag}: the LAND was not in the hold\n{core}");
    assert!(!core.contains("DEFECT"), "{tag}: {core}");
    assert!((q as f64 * 6144.0 - line).abs() <= 6144.0, "{tag}: the first burst heard after the LAND is frame {}, the told line's {line:.0}", q as u64 * 6144);
}
