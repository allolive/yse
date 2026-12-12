// SPDX-License-Identifier: GPL-2.0-or-later
//! HDMI alongside Virtual Sound (engine/beside.rs) against what the fakes played. The stand-in
//! renderer plays through a PCM of its own (`yfake_c`: an analog, S/PDIF or USB output, not the
//! engine's), the engine's HDMI is `yfake_a`. Each output is checked on its own against the
//! player's told delay: the renderer's frames are heard where its timeline says (its Virtual
//! Sound offset in it), the HDMI's where the told delay says with no offset, as with Virtual
//! Sound off. Both fakes run on one clock (30 ppm off the player's: no clock trim on the rig,
//! and the HDMI's drift is the trim's on the box), so what is measured is the placement.
mod common;
use common::hold::{time_error_mean, time_error_series, time_errors, time_errors_h};
use common::*;
use std::time::{Duration, Instant};

fn fakes() -> Vec<Fake> {
    vec![Fake { name: "yfake_a", ppm: 30.0, fifo: 32 }, Fake { name: "yfake_b", ppm: 30.0, fifo: 16 }, Fake { name: "yfake_c", ppm: 30.0, fifo: 0 }]
}
const CORE: &[&str] = &["--pcm", "hdmi=yfake_a", "--pcm", "surround71=yfake_b", "--fifo-frames", "hdmi=32", "--fifo-frames", "surround71=16"];
/// (`--ramp`: the HDMI copy follows the told timeline by its speed and the stand-in renderer
/// resamples by the rate asked, as a renderer does: frames read between two are read as places,
/// `common::places`)
const PCM: &[&str] = &["--device", "yse", "--mode", "pcm", "--format", "s32", "--channels", "2", "--rate", "48000", "--ramp"];
/// what a told delay on the renderer route is exact to (render.rs RENDER_EXACT_FRAMES), and the
/// HDMI's placement to the nearest frame (half a frame more)
const RENDER_EXACT_FRAMES: f64 = 1.5;
const HDMI_EXACT_FRAMES: f64 = RENDER_EXACT_FRAMES + 0.5;

fn wait_for(rig: &Rig, file: &str, what: &str, n: usize, secs: u64) {
    let t0 = Instant::now();
    while rig.read(file).matches(what).count() < n {
        assert!(t0.elapsed() < Duration::from_secs(secs), "no '{what}' in {file}:\n{}", rig.read(file));
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn renderer_codecs(rig: &Rig) -> u32 {
    let b = std::fs::read(&rig.renderer_file).unwrap();
    u32::from_le_bytes([b[12], b[13], b[14], b[15]])
}

fn played_on(inst: &[Instance], fake: &str) -> Vec<Instance> {
    inst.iter().filter(|i| i.fake == fake).map(|i| Instance { fake: i.fake.clone(), inst: i.inst, rate: i.rate, ch: i.ch, fb: i.fb, ppm: i.ppm, fifo: i.fifo, t_open: i.t_open, t_start: i.t_start, frames: i.frames, underrun: i.underrun, under: i.under.clone(), pauses: i.pauses.clone(), path: i.path.clone() }).collect()
}

/// (lost, played twice) content frames, and the holes (index, frames), of the player's segment
/// (the longest run of places'): a faded frame's two scaled samples read as a tag now and then,
/// with another segment (the content's tags are sample values). Judged on the places read
/// (`Played::place_runs`, as `Played::run_steps`): the HDMI copy's speed reads between frames,
/// each frame's place moving by one to the speed's most, and the sinc's frames across the
/// ramp's wrap (`--ramp`, every `RAMP_PERIOD`) read as no place but were read. Judged on the
/// content frames nearest the places (`Played::runs`), a copy walking a whole frame to stay
/// nearest its instant (`resample` module doc) lost or played twice the frame where the
/// nearest stepped, and one read well between its frames lost 98 frames (the sinc's taps and
/// two) at every wrap
fn holes(p: &Played) -> (u64, u64, Vec<(u32, u64)>) {
    let zeros = |a: u64, b: u64| p.zero_runs.iter().map(|&(s, l)| (s + l).min(b).saturating_sub(s.max(a))).sum::<u64>();
    let (mut lost, mut dup, mut at) = (0u64, 0u64, Vec::new());
    let seg = p.place_runs.iter().max_by_key(|r| r.4 - r.3).map_or(0, |r| r.0);
    let runs: Vec<_> = p.place_runs.iter().copied().filter(|r| r.0 == seg && r.4 > r.3).collect();
    for w in runs.windows(2) {
        let (a, b) = (w[0], w[1]);
        let read = (b.3 - a.4 - zeros(a.4 + 1, b.3)) as f64;
        let off = (b.1 - a.2) - read;
        if off.abs() <= read * yse_core::resample::MOST + RAMP_READ_OFF {
            continue;
        }
        // (a part of a frame left out or read again counts as one)
        let n = off.abs().ceil() as u64;
        if off > 0.0 {
            lost += n;
            at.push(((a.2 + 1.0).round() as u32, n));
        } else {
            dup += n;
        }
    }
    (lost, dup, at)
}

/// Host stalls that reached the HDMI copy: silence to the bit inside the stream (content read
/// before and after it, `Played::zero_runs`) where the run's own events make none (`quiet`: a
/// seek's or a pause's silence, by the instant it was heard). Each: when it was heard (ns,
/// CLOCK_MONOTONIC_RAW) and its frames. A core tick later than the lead leaves the holder padding
/// the DMA (the box's host can stall it too): the copy goes on off its instant by the pads
fn stalls(p: &Played, quiet: impl Fn(u64) -> bool) -> Vec<(u64, u64)> {
    let (Some(first), Some(last)) = (p.pos.first().map(|x| x.0), p.pos.last().map(|x| x.0)) else { return Vec::new() };
    p.zero_runs
        .iter()
        .filter(|&&(g, n)| g > first && g + n <= last)
        .filter_map(|&(g, n)| p.time_of(g).map(|t| (t as u64, n)))
        .filter(|&(t, _)| !quiet(t))
        .collect()
}

/// The HDMI copy over a run that a host stall reached at `at` (heard then; `ahead`: the most the
/// player's told delay is, so the samples it reaches start that much before it): what Olivier
/// set for it (2026-12-10: off by up to some 10 ms for up to 30 s is fine, as long as it gets back
/// to exact fast and stays there). Before it, each sample `keep` takes on its instant. From it,
/// its content played on, nothing left out or played twice (`Played::content_steps`, but where
/// `quiet`: a seek's own jump), and back on its instant: from the sample after the last one off
/// it to the end, the time that took reported and under 30 s, on average centred on it there.
/// A run that ends less than the 30 s after the stall, the copy not back yet, can only show it on
/// its way: each half second after its worst no further off than the one before (to the reads'
/// spread, `RENDER_EXACT_FRAMES`), the last nearer than the worst. The sinc reads the copy
/// between its frames from the stall on: the client's ramp (`--ramp`) says where. Returns
/// (samples before, worst before)
fn stall_contract(hdmi: &Played, log: &ClientLog, at: u64, ahead: u64, keep: impl Fn(u64) -> bool + Copy, quiet: impl Fn(u64) -> bool, what: &str) -> (usize, f64) {
    const ALLOWED_S: f64 = 30.0;
    let reach = at.saturating_sub(ahead);
    let (bn, _, bmax) = time_errors(hdmi, log, |t| keep(t) && t < reach);
    assert!(bmax < HDMI_EXACT_FRAMES, "{what}: off its instant before the stall: {bmax:.2} frames");
    let g_at = hdmi.zero_runs.iter().find(|z| hdmi.time_of(z.0).is_some_and(|t| t as u64 == at)).map_or(0, |z| z.0);
    let steps: Vec<(u64, f64)> = hdmi.content_steps(g_at, u64::MAX).into_iter().filter(|&(g, _)| hdmi.time_of(g).is_none_or(|t| !quiet(t as u64))).collect();
    assert!(steps.is_empty(), "{what}: the content stepped after the stall (global frame, frames more than read): {steps:?}");
    let after = time_error_series(hdmi, log, |t| keep(t) && t >= reach);
    let end = log.samples.last().map_or(0, |s| s.t1);
    let left = (end as f64 - at as f64) / 1e9;
    let into = (at as f64 - log.samples[0].t1 as f64) / 1e9;
    let (t_peak, peak) = after.iter().fold((0u64, 0.0f64), |m, &(t, e)| if e.abs() > m.1.abs() { (t, e) } else { m });
    // back: from the first sample after which none is off again (the last of the step is walked
    // out inside the reads' own spread: the first sample inside the bound is not yet back)
    let back_at = after.iter().rposition(|&(_, e)| e.abs() >= HDMI_EXACT_FRAMES).map_or(0, |k| k + 1);
    let tail: Vec<f64> = after[back_at.min(after.len())..].iter().map(|&(_, e)| e).collect();
    if tail.len() >= 20 {
        let back = after[back_at].0;
        let took = back.saturating_sub(reach) as f64 / 1e9;
        let stayed = (end - back) as f64 / 1e9;
        let mean = tail.iter().sum::<f64>() / tail.len() as f64;
        eprintln!("{what}: a stall reached the HDMI copy {into:.2} s into the run: {peak:+.2} frames off at worst, back on its instant {took:.2} s after it reached the samples ({ALLOWED_S} s allowed), on it the last {stayed:.2} s ({} samples, {mean:+.2} frames on average); before it {bn} samples, worst {bmax:.2}", tail.len());
        assert!(took < ALLOWED_S, "{what}: back on its instant only {took:.2} s after the stall");
        assert!(mean.abs() < HDMI_EXACT_FRAMES - RENDER_EXACT_FRAMES, "{what}: on its instant {mean:+.2} frames off on average after the stall");
    } else {
        assert!(left < ALLOWED_S, "{what}: not back on its instant {left:.2} s after the stall ({peak:+.2} frames off at worst): {after:?}");
        let halves: Vec<f64> = after
            .iter()
            .filter(|x| x.0 >= t_peak)
            .fold(Vec::<(u64, f64, usize)>::new(), |mut v, &(t, e)| {
                match v.last_mut() {
                    Some(w) if t < w.0 + 500_000_000 => (w.1, w.2) = (w.1 + e.abs(), w.2 + 1),
                    _ => v.push((t, e.abs(), 1)),
                }
                v
            })
            .into_iter()
            .map(|w| w.1 / w.2 as f64)
            .collect();
        eprintln!("{what}: a stall reached the HDMI copy {into:.2} s into the run, {left:.2} s before its end ({ALLOWED_S} s allowed): {peak:+.2} frames off at worst, each half second from there {halves:.2?}; before it {bn} samples, worst {bmax:.2}");
        assert!(halves.windows(2).all(|w| w[1] <= w[0] + RENDER_EXACT_FRAMES), "{what}: further off again on its way back: {halves:.2?}");
        assert!(halves.last().is_some_and(|&l| l < peak.abs()), "{what}: no nearer its instant by the end: {halves:.2?}");
    }
    (bn, bmax)
}

/// the raw instant the stub stamped `what` at in its log
fn stub_at(rig: &Rig, tag: &str, what: &str, n: usize) -> u64 {
    let log = std::fs::read_to_string(rig.writer_file(&format!("{tag}.stub"))).unwrap_or_default();
    log.lines().filter_map(|l| l.find(what).map(|k| &l[k + what.len()..])).nth(n).and_then(|v| v.split_whitespace().next()?.parse().ok()).unwrap_or_else(|| panic!("no '{what}' #{n} in the stub's log:\n{log}"))
}

/// Silent (the default): the HDMI is left alone. Nothing is opened or written on it, never a
/// mute; the renderer plays the stream on its own output, and the player is told the
/// renderer's codecs as before
#[test]
fn silent_leaves_the_hdmi_untouched() {
    let Some(mut rig) = Rig::new("beside_silent", &fakes(), CORE).rt() else { return };
    let mut stub = rig.stub_spawn("r", &["--out", "yfake_c", "--lead-ms", "10", "--declared-ms", "20", "--codecs", "0x1bc"]);
    wait_for(&rig, "core.log", "renderer attached", 1, 5);
    assert_eq!(renderer_codecs(&rig), 0x1bc, "Silent: the player is told what the renderer decodes");
    let (out, log) = rig.client("c", &[PCM, &["--seconds", "3"]].concat());
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let _ = stub.kill();
    let _ = stub.wait();
    let core = rig.read("core.log");
    rig.stop();
    let inst = rig.output();
    let hdmi = played_on(&inst, "yfake_a");
    let vs = Played::new(&played_on(&inst, "yfake_c"));
    eprintln!("silent: HDMI instances {}, renderer's output content runs {}", hdmi.len(), vs.runs.len());
    assert!(!core.contains("HDMI alongside"), "{core}");
    assert!(hdmi.is_empty(), "Silent opened the HDMI: {} instances", hdmi.len());
    let (lost, dup, _) = holes(&vs);
    assert_eq!((lost, dup), (0, 0));
    let t0 = log.samples.first().map_or(0, |s| s.t1);
    let (n, p99, max) = time_errors(&vs, &log, |t| t > t0 + 30_000_000);
    eprintln!("silent: the renderer's output {n} samples, |error| p99 {p99:.2} max {max:.2} frames");
    assert!(n >= 40 && max < RENDER_EXACT_FRAMES, "{n} {max}");
}

/// Enabled, from the start: both outputs play the stream, each on its own instant. The
/// renderer's carries its Virtual Sound offset (5 ms earlier), the HDMI none: it is heard when
/// the told delay says, as with Virtual Sound off. The player is told no codec (it sends what
/// its own settings say), and is offered the card's capabilities
#[test]
fn enabled_plays_the_hdmi_on_its_own_instant_beside_the_renderer() {
    let Some(mut rig) = Rig::new("beside_enabled", &fakes(), CORE).rt() else { return };
    let mut stub = rig.stub_spawn("r", &["--out", "yfake_c", "--lead-ms", "10", "--declared-ms", "20", "--codecs", "0x1bc", "--offset-ms", "5", "--beside"]);
    wait_for(&rig, "core.log", "renderer attached", 1, 5);
    assert_eq!(renderer_codecs(&rig), 0, "Enabled: the player is told no codec (its passthrough settings rule)");
    let (out, log) = rig.client("c", &[PCM, &["--seconds", "4"]].concat());
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let _ = stub.kill();
    let _ = stub.wait();
    let core = rig.read("core.log");
    rig.stop();
    eprintln!("{}", core.lines().filter(|l| l.contains("HDMI") || l.contains("advertis")).collect::<Vec<_>>().join("\n"));
    assert!(core.contains("HDMI alongside placed"), "{core}");
    assert!(core.contains("(the card's, in the renderer's order: HDMI plays alongside Virtual Sound)"), "{core}");
    let inst = rig.output();
    let hdmi = Played::new(&played_on(&inst, "yfake_a"));
    let vs = Played::new(&played_on(&inst, "yfake_c"));
    let t0 = log.samples.first().map_or(0, |s| s.t1);
    let after = |t: u64| t > t0 + 100_000_000;
    // the HDMI: the told delay, no offset
    let (hn, hp99, hmax) = time_errors(&hdmi, &log, after);
    // the renderer's output: 5 ms (240 frames) sooner than told
    let (vn, vp99, vmax) = time_errors_h(&vs, &log, after, |_| -240.0);
    let (vn0, _, v0max) = time_errors(&vs, &log, after);
    let (hl, hd, hat) = holes(&hdmi);
    let (vl, vd, _) = holes(&vs);
    eprintln!(
        "enabled: HDMI {hn} samples |error| p99 {hp99:.2} max {hmax:.2} frames, content lost {hl} {hat:?}, twice {hd}; renderer {vn} samples p99 {vp99:.2} max {vmax:.2} against its offset ({vn0} samples max {v0max:.2} against none); lost {vl}, twice {vd}"
    );
    assert!(hn >= 60, "{hn}");
    assert!(hmax < HDMI_EXACT_FRAMES, "the HDMI off its instant: {hmax} frames");
    assert!(vn >= 60 && vmax < RENDER_EXACT_FRAMES, "the renderer off its instant: {vmax} frames");
    assert!(v0max > 200.0, "the renderer carries its offset: {v0max}");
    assert_eq!((hl, hd, vl, vd), (0, 0, 0, 0), "{hat:?}");
}

/// Silent to Enabled and back mid-stream. The renderer's output plays on untouched (nothing
/// lost, nothing twice, on its instant throughout); the HDMI joins faded in on its instant and
/// leaves faded out, its backend closed after it: nothing written to it before the join or after
/// the leave
#[test]
fn silent_to_enabled_and_back_mid_stream() {
    let Some(mut rig) = Rig::new("beside_switch", &fakes(), CORE).rt() else { return };
    let mut stub = rig.stub_spawn("r", &["--out", "yfake_c", "--lead-ms", "10", "--declared-ms", "20", "--codecs", "0x1bc", "--beside-at-ms", "1500,3500"]);
    wait_for(&rig, "core.log", "renderer attached", 1, 5);
    let (out, log) = rig.client("c", &[PCM, &["--seconds", "5"]].concat());
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let _ = stub.kill();
    let _ = stub.wait();
    let on_at = stub_at(&rig, "r", "beside 1 at", 0);
    let off_at = stub_at(&rig, "r", "beside 0 at", 0);
    let core = rig.read("core.log");
    rig.stop();
    eprintln!("{}", core.lines().filter(|l| l.contains("HDMI")).collect::<Vec<_>>().join("\n"));
    assert!(core.contains("HDMI alongside placed") && core.contains("HDMI alongside let go of backend"), "{core}");
    let inst = rig.output();
    let hdmi_inst = played_on(&inst, "yfake_a");
    assert_eq!(hdmi_inst.len(), 1, "one HDMI instance, from the join to the leave");
    let opened = hdmi_inst[0].t_open;
    assert!(opened > on_at, "the HDMI opened before the Enabled ({opened} <= {on_at})");
    let hdmi = Played::new(&hdmi_inst);
    let vs = Played::new(&played_on(&inst, "yfake_c"));
    // the renderer: untouched by either switch
    let (vl, vd, vat) = holes(&vs);
    let t0 = log.samples.first().map_or(0, |s| s.t1);
    let (vn, _, vmax) = time_errors(&vs, &log, |t| t > t0 + 30_000_000);
    // the HDMI: on its instant from its fade-in on, until its fade-out
    let (hn, hp99, hmax) = time_errors(&hdmi, &log, |t| t > on_at + 200_000_000 && t + 200_000_000 < off_at);
    let (hl, hd, hat) = holes(&hdmi);
    // the join's fade-in: the HDMI's first frames with sound rise (faded frames are not tagged)
    let d = hdmi_inst[0].data();
    let fb = hdmi_inst[0].fb;
    let level = |k: usize| i32::from_le_bytes([d[k * fb], d[k * fb + 1], d[k * fb + 2], d[k * fb + 3]]).unsigned_abs() as f64;
    let first = (0..d.len() / fb).find(|&k| level(k) != 0.0).unwrap();
    // the first frame of the content at full level: a tag followed by the next one (a faded
    // frame's scaled samples read as a tag now and then, never two in sequence)
    let tag = |k: usize| content(&d[k * fb..(k + 1) * fb]);
    let tagged = (first..d.len() / fb - 1).find(|&k| tag(k).zip(tag(k + 1)).is_some_and(|(a, b)| a.0 == b.0 && a.1 + 1 == b.1)).unwrap();
    // the content's tags are 2^31 and up: its first faded frame far under full, its last near it
    eprintln!(
        "switch: renderer {vn} samples max {vmax:.2} frames, lost {vl} {vat:?}, twice {vd}; HDMI {hn} samples p99 {hp99:.2} max {hmax:.2}, lost {hl} {hat:?}, twice {hd}; fade-in over {} frames, its first at {:.3} of full",
        tagged - first,
        level(first) / 2f64.powi(31)
    );
    assert_eq!((vl, vd), (0, 0), "the renderer's output was touched by a switch: {vat:?}");
    assert!(vmax < RENDER_EXACT_FRAMES, "{vmax}");
    assert!(hn >= 20 && hmax < HDMI_EXACT_FRAMES, "the HDMI off its instant: {hn} samples, {hmax} frames");
    assert_eq!((hl, hd), (0, 0), "{hat:?}");
    assert!((470..=482).contains(&(tagged - first)), "a 10 ms fade-in: {} frames", tagged - first);
    assert!(level(first) < 0.01 * 2f64.powi(31), "{}", level(first));
}

/// Against the picture: the player's page says its picture is 25 ms behind its clock (δ). A
/// first stream learns it, the next lands with it (as tests/delta_render.rs). The HDMI is
/// heard 25 ms after the told instant, as a backend lands it with Virtual Sound off; the
/// renderer's output 25 ms less its 5 ms offset. Each output on the picture by its own delay
#[test]
fn with_a_picture_delta_each_output_lands_its_own() {
    let file = std::env::temp_dir().join(format!("yse-delta-prev-beside-{}", std::process::id()));
    let _ = std::fs::remove_file(&file);
    let f = file.display().to_string();
    let core: Vec<&str> = [CORE, &["--delta-file", &f]].concat();
    let Some(mut rig) = Rig::new("beside_delta", &fakes(), &core).rt() else { return };
    let page = rig.page.display().to_string();
    let mut stub = rig.stub_spawn("r", &["--out", "yfake_c", "--lead-ms", "10", "--declared-ms", "20", "--codecs", "0x1bc", "--offset-ms", "5", "--beside"]);
    wait_for(&rig, "core.log", "renderer attached", 1, 5);
    let play = |tag: &str, secs: &str, seg: &str| {
        let a = [PCM, &["--seconds", secs, "--page", &page, "--delta-ms", "25", "--settle-after", "0.3", "--seg", seg]].concat();
        let (out, log) = rig.client(tag, &a);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        log
    };
    let _ = play("a", "3.0", "0");
    let log = play("b", "3.0", "1");
    let _ = stub.kill();
    let _ = stub.wait();
    let text = rig.read("core.log");
    rig.stop();
    let _ = std::fs::remove_file(&file);
    let inst = rig.output();
    let hdmi = Played::new(&played_on(&inst, "yfake_a"));
    let vs = Played::new(&played_on(&inst, "yfake_c"));
    let t0 = log.samples.first().map_or(0, |s| s.t1);
    let after = |t: u64| t > t0 + 100_000_000;
    let delta = 25e-3 * 48000.0;
    let (hn, _, hmax) = time_errors_h(&hdmi, &log, after, |_| delta);
    let (vn, _, vmax) = time_errors_h(&vs, &log, after, |_| delta - 240.0);
    let (hn0, _, h0max) = time_errors(&hdmi, &log, after);
    // landed with it: its first half second already heard at told + δ, as played (not the
    // core's once-a-second stats line, whose first may already say "settled at delta": the
    // second stream landed with δ and its line said settled, 1 run in the suite 12-11)
    let (ln, _, lmax) = time_errors_h(&hdmi, &log, |t| after(t) && t < t0 + 600_000_000, |_| delta);
    eprintln!("delta: its first half second {ln} samples, max {lmax:.2} frames off told + δ");
    assert!(ln >= 5 && lmax < HDMI_EXACT_FRAMES, "the second stream did not land with the learned δ: {ln} samples, {lmax:.2} frames off told + δ; {text}");
    eprintln!("delta: HDMI {hn} samples, max {hmax:.2} frames off told + δ ({hn0} samples max {h0max:.2} off told); renderer {vn} samples max {vmax:.2} off told + δ - offset");
    assert!(hn >= 40 && hmax < HDMI_EXACT_FRAMES, "the HDMI off told + δ: {hn} {hmax}");
    assert!(vn >= 40 && vmax < RENDER_EXACT_FRAMES, "the renderer off told + δ - offset: {vn} {vmax}");
    assert!(h0max > delta - 2.0, "the HDMI carries δ: {h0max}");
}

/// One seek (the player's flush) and one pause with the clock stopped (Kodi's pause: the
/// renderer route's pause hold) while the HDMI plays alongside: the HDMI's tail is cut at the
/// flush and it lands again on the new content's instant; at the pause it stops, and at the
/// restart it goes on from its first frame not played, on its instant. Nothing plays twice on
/// either output
#[test]
fn a_seek_and_a_pause_keep_the_hdmi_on_its_instant() {
    seek_and_pause("beside_seek_pause", &[], None);
}

/// The same with the renderer going on 6 ms after the instant the release asked (not scheduled
/// then, as a loaded box's renderer): it says so before it goes on (proto 6,
/// `yse_render.resumed_ns`), the told delay steps by it and the step is owed back at 500 ppm,
/// and the HDMI copy, placed before that from the timeline before the step, is placed again on
/// it before its first frame plays
#[test]
fn a_renderer_resuming_late_keeps_the_hdmi_on_its_instant() {
    seek_and_pause("beside_resume_late", &["--resume-late-ms", "6"], Some(true));
}

/// The same with the stand-in going on before the instant the release asked (6 ms before it,
/// a fault; binaurald never goes on early, it waits on its output's clock for the instant). The
/// RESUME comes after that, so it goes on as it reads it: about at its own instant, either side
/// of it, since the core sees the clock's stop and its restart each at a tick after it (the
/// stand-in's instant is the restart plus how long after the stop it paused; the release went
/// 1.0 ms after its instant and the stand-in on +0.007 ms, 1 run of 20). It says so, the told
/// delay steps by it at once, owed back as far as it was late, nothing owed when early, and the
/// HDMI copy is placed again at most once on it, not cut and placed over and over. The told delay walked the step over the fit's window when nothing
/// said it: the copy, on its instant, read up to 22 frames off the walking told delay, then
/// its speed followed the walk and its resampled frames were no longer the player's (read
/// thousands of frames off, and "twice"), 6 runs of 7 failing
#[test]
fn a_renderer_resuming_early_keeps_the_hdmi_on_its_instant() {
    seek_and_pause("beside_resume_early", &["--resume-late-ms", "-6"], Some(false));
}

/// A placement whose tick outlasts the holder's next tick between its read of the DMA and its
/// commit (YSE_CORE_FAULT=beside-slow-place): the holder pads once more before it sees the
/// placement, and the first frame still goes where the core placed it (yse_shm.h place_at), so
/// the copy is on its instant from the join, after the seek and after the pause, and is never
/// placed again. Placed as "after what is written", each such placement moved by a holder tick
/// of pads, the next tick placed it again and moved again: the copy never played (the rig's
/// late resume 12-10, its core ticks run late by a phase that kept it so for seconds)
#[test]
fn a_placement_outlasting_the_holders_tick_keeps_the_hdmi_on_its_instant() {
    seek_and_pause_env("beside_slow_place", &[], None, &[("YSE_CORE_FAULT", "beside-slow-place")]);
}

/// A placement committed two holder ticks before the frames after it (YSE_CORE_FAULT=
/// beside-place-gap): the holder applies it with the core ring empty behind it. Its pads go up
/// to the DMA frame it names and no further until its first frame is in: the first frame where
/// the core placed it, the copy on its instant from the join, after the seek and after the
/// pause. Padded as a carrier up to its start fill there, the first frame went after those
/// pads, every frame after it as late (the rig: 431 frames, the copy 9 ms off after the start's
/// re-placement and some frames off still after the seek, 3 runs in some 60)
#[test]
fn a_placement_committed_before_its_frames_keeps_the_hdmi_on_its_instant() {
    seek_and_pause_env("beside_place_gap", &[], None, &[("YSE_CORE_FAULT", "beside-place-gap")]);
}

/// A placement's frames committed a holder tick's at a time, three holder ticks asleep after
/// the first (YSE_CORE_FAULT=beside-chunk-gap): the holder finds the DMA holding the first
/// tick's frames, short of its start fill, and the core ring empty. Nothing is padded while the
/// DMA holds frames past its next wake: the frames after go on from the first, the copy on its
/// instant from the join, after the seek and after the pause. Padded as a carrier up to its
/// start fill there, the frames after the pads went that much later than placed (the rig: 169
/// to 322 frames after a re-placement, placed again for it, and again, 2 runs in 5)
#[test]
fn a_placement_whose_frames_come_a_tick_at_a_time_keeps_the_hdmi_on_its_instant() {
    seek_and_pause_env("beside_chunk_gap", &[], None, &[("YSE_CORE_FAULT", "beside-chunk-gap")]);
}

/// A step of the copy's instant when its first frame after the resume is within a holder tick
/// past the nearest a placement's cut can reach (YSE_CORE_FAULT=beside-late-replace: placed
/// again there, on its own instant, the frames after its first tick of them four holder ticks
/// late, a tick as late as the lead allows): its frames could not follow it before the DMA ran
/// under the holder's low water, so it is not placed again; the step goes to the copy's speed
/// and the first frame plays where it was placed. Placed again that near, the holder padded
/// behind its first frames and the copy went 250 to 300 frames late (the rig; 2.6 ms in 1 run
/// in 20 of a_placement_committed_before_its_frames_keeps_the_hdmi_on_its_instant)
#[test]
fn a_step_too_near_the_first_frame_for_its_frames_to_follow_keeps_the_hdmi_on_its_instant() {
    seek_and_pause_env("beside_late_replace", &[], None, &[("YSE_CORE_FAULT", "beside-late-replace")]);
}

/// A core tick held 15 ms (test/late_shim.c, once, 1 s after the seek), longer than the
/// stand-in's 10 ms lead: the holder pads the HDMI copy's DMA and the copy comes back off its
/// instant by the stall less the lead. It is not placed again for that (a cut and a new
/// placement would be a second gap); its speed takes it back, at most 0.2 %
/// (`resample::MOST`): about the step over 0.2 %, well under the 30 s allowed, and from there
/// it stays on its instant to the end. The step went into the speed's drift estimate as some
/// 190 ppm the clock never had: the copy ran 15 frames past its instant and was 11 off still
/// at the end of the run. The copy read between its frames (the sinc) from the stall on: the
/// client's ramp (`--ramp`) says where each frame played was read
#[test]
fn a_stall_longer_than_the_lead_after_a_seek_is_caught_up_by_the_copys_speed() {
    stall_caught_up("beside_stall_catch_up", None);
}

/// The same stall, the tick that grows the lead for it sleeping six holder ticks after it
/// grew, before the copy's frames are written (YSE_CORE_FAULT=relead-slow: a tick whose work
/// outlasts the holder's next tick, as on a loaded host). The lead grown is no silence in the
/// copy: the pads are the stall's alone (the sleep counted in it), the copy's frames are what
/// raises its DMA to the new lead. The holder padded the copy up to the new lead before its
/// frames came: 6 ms of silence more than the stall's, the copy as far further off its instant
/// (without the fault every run on an idle rig, 22 in 22: two pad runs, 5 ms and 6 ms, the
/// first tick's chunk of the copy between them; under load one run of 12 ms for a 5 ms stall,
/// the holder's tick before the first chunk)
#[test]
fn a_lead_grown_by_a_stall_pads_the_copy_no_further() {
    stall_caught_up("beside_stall_relead", Some("relead-slow"));
}

/// A core tick held 15 ms after a seek (`a_stall_longer_than_the_lead_after_a_seek_is_caught_up_by_the_copys_speed`), the core
/// started with YSE_CORE_FAULT=`fault`. 20 s of the player: the fault's 6 ms sleep makes the
/// copy's step 12 ms, some 8 s to walk out at the speed's most, and the run goes on 5 s past it
fn stall_caught_up(name: &str, fault: Option<&str>) {
    let Some(mut rig) = Rig::new(name, &fakes(), CORE).rt() else { return };
    let shim = build_dir().join("late_shim.so").display().to_string();
    let at_file = rig.run.join("late_tick_at");
    let at_path = at_file.display().to_string();
    rig.reap_core();
    let mut env = vec![("LD_PRELOAD", shim.as_str()), ("YSE_LATE_TICK_US", "15000"), ("YSE_LATE_TICK_AT_FILE", at_path.as_str())];
    if let Some(f) = fault {
        env.push(("YSE_CORE_FAULT", f));
    }
    rig.start_core_env(&env);
    let page = rig.page.display().to_string();
    let mut stub = rig.stub_spawn("r", &["--out", "yfake_c", "--lead-ms", "10", "--declared-ms", "20", "--codecs", "0x1bc", "--beside"]);
    wait_for(&rig, "core.log", "renderer attached", 1, 5);
    // the stall's instant: 1 s after the seek, the copy placed again after it and on its instant
    // by then; written once the seek is seen in the player's log (an instant set from the
    // client's spawn moved with its start: under load, rtkit's grant late, the stall came so
    // soon after the seek that no sample was on its instant before it)
    let watch = {
        let (c_log, at_file) = (rig.writer_file("c.client"), at_file.clone());
        std::thread::spawn(move || {
            let t0 = Instant::now();
            while t0.elapsed() < Duration::from_secs(20) {
                let text = std::fs::read_to_string(&c_log).unwrap_or_default();
                if let Some(at) = text.lines().find_map(|l| l.strip_prefix("# event flush ")?.split(" at ").nth(1)?.split_whitespace().next()?.parse::<u64>().ok()) {
                    std::fs::write(&at_file, format!("{}\n", at + 1_000_000_000)).unwrap();
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        })
    };
    let (out, log) = rig.client("c", &[PCM, &["--seconds", "20", "--page", &page, "--script", "1.5:flush"]].concat());
    watch.join().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let _ = stub.kill();
    let _ = stub.wait();
    let core = rig.read("core.log");
    rig.stop();
    eprintln!("{}", core.lines().filter(|l| l.contains("HDMI") || l.contains("late_shim") || l.contains("fault:")).collect::<Vec<_>>().join("\n"));
    let stall_line = core.lines().find(|l| l.contains("late_shim: a core tick woke")).unwrap_or_else(|| panic!("no stall injected: {core}"));
    let num = |after: &str, before: &str| stall_line.split(after).nth(1).and_then(|r| r.split(before).next()).and_then(|v| v.trim().parse::<u64>().ok()).unwrap();
    let (stall, held_us) = (num("woke at ", " ns"), num("held ", " us"));
    let flush = log.events.iter().find(|e| e.0 == "flush").map(|e| e.2).unwrap_or_else(|| panic!("no flush event: {:?}", log.events));
    let end = log.samples.last().map(|s| s.t1).unwrap();
    // the stall where it was meant: after the seek's placement, with most of the run after it
    assert!(stall > flush + 200_000_000 && stall + 8_000_000_000 < end, "the stall {} ms after the seek, {} ms before the end", (stall as i64 - flush as i64) / 1_000_000, (end as i64 - stall as i64) / 1_000_000);
    // longer than the lead, or this is not the case
    assert!(held_us > 10_000, "the tick held {held_us} us, not past the 10 ms lead");
    let inst = rig.output();
    let hdmi = Played::new(&played_on(&inst, "yfake_a"));
    let vs = Played::new(&played_on(&inst, "yfake_c"));
    // a sample tells the frame the player writes next, heard its told delay later: the stall
    // reaches the samples from its instant less that
    let rate = 48000.0;
    let ahead = log.samples.iter().map(|s| s.delay).max().unwrap_or(0) as f64 / rate * 1e9;
    let reach = stall - ahead as u64;
    // on its instant between the seek's placement and the stall
    let (bn, _, bmax) = time_errors(&hdmi, &log, |t| t > flush + 200_000_000 && t < reach);
    assert!(bn >= 5 && bmax < HDMI_EXACT_FRAMES, "before the stall: {bn} {bmax}: {:?}", time_error_series(&hdmi, &log, |t| t > flush + 200_000_000 && t < reach));
    // not placed again for the stall
    assert!(!core.contains("DEFECT"), "{core}");
    // (from the stall on: the copy's first placement may be placed again before its first
    // frame plays, the renderer's timing moving as its output settles, which is no stall's)
    let moved: Vec<&str> = core.lines().skip_while(|l| !l.contains("late_shim: a core tick woke")).filter(|l| l.contains("HDMI alongside: its instant moved ")).collect();
    assert!(moved.is_empty(), "placed again: {moved:#?}");
    let after = time_error_series(&hdmi, &log, |t| t >= reach);
    let (_, peak) = after.iter().fold((0u64, 0.0f64), |m, &(t, e)| if e.abs() > m.1.abs() { (t, e) } else { m });
    // displaced (the stall reached the HDMI), never by more than the stall itself: the core's
    // own measure of its latest tick (the shim's hold, and whatever the host added to it: a
    // tick measured 30.3 ms late for the shim's 15 ms, the suite 12-11)
    let late_ms = core.lines().filter_map(|l| l.split("core lateness: ").nth(1)?.split("worst ").nth(1)?.split(" ms").next()?.parse::<f64>().ok()).fold(0.0f64, f64::max);
    // (and the fault's sleep after it, `relead-slow`: the core as long without a write)
    let slept_ms = core.lines().find_map(|l| l.split("fault: the tick slept ").nth(1)?.split(" ms").next()?.parse::<f64>().ok()).unwrap_or(0.0);
    let held = (held_us as f64 / 1e3).max(late_ms) + slept_ms;
    assert!(peak.abs() >= HDMI_EXACT_FRAMES && peak.abs() <= held * rate / 1e3, "after the stall at most {peak:.1} frames off (the tick held {held_us} us, measured {late_ms:.3} ms late, {slept_ms:.3} ms slept)");
    // back on its instant: from the first sample after which none is off it again to the end
    // (the speed walks the last of the step out over TAU_S, so the edge of the bound is crossed
    // inside the reads' own spread: the first sample inside it is not yet "back")
    // the copy's content played on through the pads and the catch-up, read between its frames:
    // nothing left out, nothing played twice (the step is the pads, then the speed); the
    // renderer's output untouched
    let pads = stalls(&hdmi, |t| t < flush + 200_000_000);
    assert_eq!(pads.len(), 1, "the holder's pads in the copy: {pads:?}");
    // the stall's own: the copy's frames keep the DMA a lead past the holder's pad level (its
    // start fill), so it pads from a lead after the core's last write to the core's next, a
    // tick and the held tick's lateness after it (and the fault's sleep). Never more: a lead
    // the stall grew is the copy's frames to fill, not the holder's pads (the holder's tick, the
    // pad unit and the core's write inside its tick: within two holder ticks of it)
    let lead_ms = core.lines().find_map(|l| l.split("over the configured ").nth(1)?.split(')').next()?.parse::<f64>().ok()).unwrap();
    let tick_ms = 1.0;
    let due_ms = tick_ms + late_ms.max(held_us as f64 / 1e3) + slept_ms - lead_ms;
    let pad_ms = pads[0].1 as f64 / rate * 1e3;
    eprintln!("stall: {pad_ms:.3} ms of pads in the copy, the stall's own {due_ms:.3} ms (a tick, {late_ms:.3} ms late, {slept_ms:.3} ms slept, a lead of {lead_ms:.3} ms)");
    assert!(pad_ms <= due_ms + 2.0 * tick_ms, "{pad_ms:.3} ms of pads in the copy for a stall of {due_ms:.3} ms past the lead");
    let g_at = hdmi.zero_runs.iter().find(|z| hdmi.time_of(z.0).is_some_and(|t| t as u64 == pads[0].0)).unwrap().0;
    let steps = hdmi.content_steps(g_at, u64::MAX);
    let (_, vd, _) = holes(&vs);
    eprintln!("stall: {} frames of pads in the copy; the content read after them stepped {steps:?}", pads[0].1);
    assert!(steps.is_empty(), "the copy's content stepped after the stall: {steps:?}");
    assert_eq!(vd, 0, "the renderer's output played twice");
    let last_off = after.iter().rposition(|&(_, e)| e.abs() >= HDMI_EXACT_FRAMES).unwrap();
    let at_most = peak.abs() / rate / yse_core::resample::MOST;
    let Some(back) = after.get(last_off + 1).map(|&(t, _)| t) else {
        // the run ended before the copy could be back: the step walked out at the most speed
        // takes longer than the run had left after it (a host stall on top of the shim's: a
        // tick measured 29.6 ms late, 14.8 s to walk out, the run 8 s past it). Only on its way
        // then: each half second from its worst no further off than the one before (to the
        // reads' spread), the last nearer than the worst
        let left = (end - reach) as f64 / 1e9;
        assert!(left < at_most, "never back on its instant after {peak:.1} frames off, {left:.2} s left of the run for {at_most:.2} s at the most speed: {after:?}");
        let t_peak = after.iter().find(|x| x.1 == peak).map_or(0, |x| x.0);
        let halves: Vec<f64> = after
            .iter()
            .filter(|x| x.0 >= t_peak)
            .fold(Vec::<(u64, f64, usize)>::new(), |mut v, &(t, e)| {
                match v.last_mut() {
                    Some(w) if t < w.0 + 500_000_000 => (w.1, w.2) = (w.1 + e.abs(), w.2 + 1),
                    _ => v.push((t, e.abs(), 1)),
                }
                v
            })
            .into_iter()
            .map(|w| w.1 / w.2 as f64)
            .collect();
        eprintln!("stall: held {held_us} us (measured {late_ms:.3} ms late), the copy {peak:+.1} frames off at worst, the run ended {left:.2} s after it reached the samples (0.2 % all the way: {at_most:.2} s): each half second from its worst {halves:.1?}");
        assert!(halves.windows(2).all(|w| w[1] <= w[0] + RENDER_EXACT_FRAMES), "further off again on its way back: {halves:.1?}");
        assert!(halves.last().is_some_and(|&l| l < peak.abs()), "no nearer its instant by the end: {halves:.1?}");
        return;
    };
    let took = (back - reach) as f64 / 1e9;
    let stayed = (end - back) as f64 / 1e9;
    let tail: Vec<f64> = after[last_off + 1..].iter().map(|&(_, e)| e).collect();
    let mean = tail.iter().sum::<f64>() / tail.len() as f64;
    eprintln!("stall: held {held_us} us, the copy {peak:+.1} frames off at worst, back on its instant {took:.2} s after it reached the samples (0.2 % all the way: {at_most:.2} s; 30 s allowed), on it the last {stayed:.2} s, {mean:+.2} frames on average");
    assert!(took < 30.0, "back on its instant only {took:.2} s after the stall");
    // and it stays there to the end, a long stretch of the run, centred on it: nothing left
    // walking it back out (a drift learned from the step: past its instant and slowly back)
    assert!(stayed >= 5.0 && tail.len() >= 100, "on its instant only the last {stayed:.2} s ({} samples)", tail.len());
    assert!(mean.abs() < HDMI_EXACT_FRAMES - RENDER_EXACT_FRAMES, "on its instant {mean:+.2} frames off on average");
}

/// `late`: the stand-in goes on off the instant asked, late or early, and says it
fn seek_and_pause(name: &str, extra: &[&str], late: Option<bool>) {
    seek_and_pause_env(name, extra, late, &[]);
}

/// [`seek_and_pause`] with the core started with `env`
fn seek_and_pause_env(name: &str, extra: &[&str], late: Option<bool>, env: &[(&str, &str)]) {
    let Some(mut rig) = Rig::new(name, &fakes(), CORE).rt() else { return };
    if !env.is_empty() {
        rig.reap_core();
        rig.start_core_env(env);
    }
    let page = rig.page.display().to_string();
    let mut stub = rig.stub_spawn("r", &[&["--out", "yfake_c", "--lead-ms", "10", "--declared-ms", "20", "--codecs", "0x1bc", "--beside"], extra].concat());
    wait_for(&rig, "core.log", "renderer attached", 1, 5);
    // (the ramp: a host stall's catch-up, read between frames, is still read where it played)
    let (out, log) = rig.client("c", &[PCM, &["--seconds", "12", "--page", &page, "--script", "1.5:flush,3.5:stop:500"]].concat());
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let _ = stub.kill();
    let _ = stub.wait();
    let core = rig.read("core.log");
    let stubl = rig.read("r.stub");
    rig.stop();
    eprintln!("{}", core.lines().filter(|l| l.contains("HDMI")).collect::<Vec<_>>().join("\n"));
    let inst = rig.output();
    let hdmi = Played::new(&played_on(&inst, "yfake_a"));
    let vs = Played::new(&played_on(&inst, "yfake_c"));
    let (_, hd, _) = holes(&hdmi);
    let (_, vd, _) = holes(&vs);
    let ev = |what: &str| log.events.iter().find(|e| e.0 == what).map(|e| e.2).unwrap_or_else(|| panic!("no {what} event: {:?}", log.events));
    let (flush, stop) = (ev("flush"), ev("stop"));
    // away from the two events (200 ms after each, the pause's 500 ms with it)
    let calm = |t: u64| t > log.samples[0].t1 + 100_000_000 && !(t + 300_000_000 > flush && t < flush + 200_000_000) && !(t + 300_000_000 > stop && t < stop + 700_000_000);
    let (hn, _, hmax) = time_errors(&hdmi, &log, calm);
    let (vn, _, vmax) = time_errors(&vs, &log, calm);
    let after_flush = |t: u64| t > flush + 200_000_000 && t + 300_000_000 < stop;
    let after_stop = |t: u64| t > stop + 700_000_000;
    let (fn_, _, fmax) = time_errors(&hdmi, &log, after_flush);
    let (sn, _, smax) = time_errors(&hdmi, &log, after_stop);
    eprintln!("seek+pause: HDMI {hn} samples max {hmax:.2} (after the seek {fn_} max {fmax:.2}, after the pause {sn} max {smax:.2}), twice {hd}; renderer {vn} samples max {vmax:.2}, twice {vd}");
    // a host stall longer than the lead (a core tick that late: the holder pads the copy's DMA);
    // the run's own silence (a seek's, a pause's) by the instant it is heard: written the told
    // delay before it (the delay the sample heard nearest to it told: none is written in a
    // pause, its resume heard between them) inside the seek's or the pause's window
    let ns = |s: &DelaySample| s.delay * 1_000_000_000 / 48_000;
    let quiet = |t: u64| log.samples.iter().min_by_key(|s| (s.t1 as i64 + ns(s) - t as i64).unsigned_abs()).is_some_and(|s| !calm((t as i64 - ns(s)) as u64));
    let stall = stalls(&hdmi, quiet).first().copied();
    let ahead = log.samples.iter().map(|s| s.delay).max().unwrap_or(0) as u64 * 1_000_000_000 / 48_000;
    assert!(core.contains("HDMI alongside placed"), "{core}");
    let said: Vec<&str> = core.lines().filter(|l| l.contains("from where the release asked, it says")).collect();
    match late {
        // one release, said once: what is late owed back
        Some(true) => assert!(said.len() == 1 && said[0].contains("owed back at 500 ppm"), "{said:?}"),
        // going on early, it goes on as it reads the RESUME, about at its instant: the core
        // takes the word the stand-in said, owing back what is late of it, nothing when early
        Some(false) => {
            let word = |text: &str, before: &str, after: &str| text.lines().find_map(|l| l.split(before).nth(1)?.split(after).next().map(str::to_string));
            let told = word(&stubl, "resume said ", " ms").unwrap_or_else(|| panic!("the stand-in said no resume: {stubl}"));
            assert!(said.len() == 1, "{said:?}");
            assert_eq!(word(said[0], "went on ", " ms").as_deref(), Some(told.as_str()), "{said:?}");
            // (to the nanosecond the stand-in measures: "+0.000" is late by under 500 ns)
            let late = told.starts_with('+');
            assert_eq!(said[0].contains("owed back at 500 ppm"), late, "{said:?}");
        }
        None => assert!(said.len() <= 1, "{said:?}"),
    }
    // a step of the timeline before the copy's first frame plays places it again once: the
    // placement is on the stepped timeline, so it does not step again. Each re-placement
    // ("its instant moved ... placed again") follows a placement of its own ("HDMI alongside
    // placed") and is followed by one; that one is never placed again: no chain of them
    assert!(!core.contains("DEFECT"), "{core}");
    // (the rig's own re-placement, beside-chunk-gap's, is no step of the timeline: none of a chain)
    let events: Vec<&str> = core.lines().filter(|l| l.contains("HDMI alongside placed: ") || l.contains("HDMI alongside: its instant moved ")).collect();
    let moved: Vec<&str> = events.iter().copied().filter(|l| l.contains("its instant moved ")).collect();
    for w in events.windows(3) {
        let step = |l: &str| l.contains("instant moved") && !l.contains("(the rig's fault: ");
        assert!(!(step(w[0]) && step(w[2])), "a re-placement placed again: {events:#?}");
    }
    eprintln!("re-placements: {moved:#?}");
    // and each for the one cause seen: the release placed where the renderer says it went on
    // (6 ms late; early as far as the stand-in can, `a_renderer_resuming_early_...`). c060bf0
    // saw the stream's start placed again once in 10 late runs (-0.989 ms at frame 486, cause
    // not logged then); it did not come back in 100 runs of the three cases with the cause
    // logged. Should it, this names its cause instead of passing it
    for m in &moved {
        let rig_own = env.iter().any(|e| e.0 == "YSE_CORE_FAULT") && m.contains("(the rig's fault: placed again on its instant)");
        assert!(rig_own || m.contains("(the renderer's timing moved: the release placed where the renderer says its output went on)"), "placed again for a cause not known: {m}");
    }
    assert_eq!((hd, vd), (0, 0), "content played twice");
    match stall {
        None => {
            assert!(fn_ >= 10 && fmax < HDMI_EXACT_FRAMES, "after the seek: {fn_} {fmax}");
            assert!(sn >= 10 && smax < HDMI_EXACT_FRAMES, "after the pause: {sn} {smax}");
        }
        Some((at, frames)) => {
            // only a core tick later than its lead less a tick (the frames it wrote a tick
            // before ran out under the DMA) leaves the holder padding: silence the copy was
            // given for anything else is the engine's own (two placements after each resume
            // each gave the copy a frame of silence, or left one out: 12-11)
            // (the lead the stall met: the one configured, before any growth. A tick that late
            // grows it (engine.rs relead), and the lead after it is no measure of the stall: an
            // 18 ms host stall, the holder 17.5 ms late with it, met the 10 ms lead and was read
            // against the 24 ms it grew to, the rig 12-11. And "lead " alone also read "the
            // lead left" of the renderer route's lines)
            let late_ms = core.lines().filter_map(|l| l.split("core lateness: ").nth(1)?.split("worst ").nth(1)?.split(" ms").next()?.parse::<f64>().ok()).fold(0.0f64, f64::max);
            let lead_ms = core.lines().find_map(|l| l.strip_prefix("core: lead ")?.split("over the configured ").nth(1)?.split(')').next()?.parse::<f64>().ok()).unwrap_or(f64::INFINITY);
            const CORE_TICK_MS: f64 = 1.0; // (the core's default tick, engine.rs)
            eprintln!("seek+pause: {frames} frames of the holder's pads in the HDMI copy; the core's latest tick {late_ms:.3} ms late, its lead {lead_ms:.3} ms");
            assert!(late_ms > lead_ms - CORE_TICK_MS, "{name}: {frames} frames of silence in the HDMI copy {:.3} s into the run with no tick later than the lead (the latest {late_ms:.3} ms, the lead {lead_ms:.3} ms)", (at as f64 - log.samples[0].t1 as f64) / 1e9);
            stall_contract(&hdmi, &log, at, ahead, calm, quiet, name);
        }
    }
    assert!(vn >= 40 && vmax < RENDER_EXACT_FRAMES, "{vn} {vmax}");
    // and none of it a bias but the card's own: the player counts the told delay at the nominal
    // rate, the renderer's fake card plays 30 ppm fast, so each sample is its delay times 30 ppm
    // long (0.32 frames at 220 ms). Beyond that the renderer route's told delay was 0.5 frames
    // late on average (the stand-in renderer's floored pointer taken for the start of its frame),
    // its worst sample past 1.5 frames in 3 runs of 12
    let vmean = time_error_mean(&vs, &log, calm);
    let told: Vec<f64> = log.samples.iter().filter(|s| calm(s.t1)).map(|s| s.delay as f64).collect();
    let card = told.iter().sum::<f64>() / told.len().max(1) as f64 * 30e-6;
    assert!((vmean - card).abs() < 0.2, "the renderer route's told delay biased by {vmean:.3} frames (the card's 30 ppm: {card:.3})");
}

/// a channel tag of the client's --chtags in channel `c`: the SND_CHMAP position it was written
/// for (its low byte is the channel it was written in, which a move to another channel keeps)
fn tag_pos(frame: &[u8], c: usize) -> Option<u32> {
    let v = u32::from_le_bytes([frame[c * 4], frame[c * 4 + 1], frame[c * 4 + 2], frame[c * 4 + 3]]);
    (v >> 24 == 0x7a).then_some((v >> 8) & 0xffff)
}

/// 7.1 PCM: the player writes it in the renderer's order (the card's 7.1 offered in it), the
/// renderer's output gets it so, and the HDMI gets every channel where the card's own map plays
/// it (the fake card's 7.1: FL FR FC LFE SL SR RL RR), its map set on the card's PCM for it
#[test]
fn the_hdmi_gets_each_channel_where_the_card_plays_it() {
    let Some(mut rig) = Rig::new("beside_chmap", &fakes(), CORE).rt() else { return };
    let mut stub = rig.stub_spawn("r", &["--out", "yfake_c", "--lead-ms", "10", "--declared-ms", "20", "--codecs", "0x1bc", "--beside"]);
    wait_for(&rig, "core.log", "renderer attached", 1, 5);
    let (out, _) = rig.client("c", &["--device", "yse", "--mode", "pcm", "--format", "s32", "--channels", "8", "--chtags", "--ramp", "--seconds", "2"]);
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(out.status.success(), "{err}");
    let _ = stub.kill();
    let _ = stub.wait();
    let core = rig.read("core.log");
    rig.stop();
    // multichannel PCM goes to the card's surround PCM (its HDMI too: Kodi's rule, route.rs)
    let meta = std::fs::read_to_string(rig.run.join("yfake_b.meta")).unwrap_or_default();
    eprintln!("{err}\n{}", core.lines().filter(|l| l.contains("HDMI") || l.contains("advertis")).collect::<Vec<_>>().join("\n"));
    // the renderer's 7.1: FL FR RL RR FC LFE SL SR
    assert!(err.contains("map set 3,4,5,6,7,8,9,10"), "{err}");
    assert!(core.contains("8 channels (the card's channel order)"), "{core}");
    assert!(meta.contains("chmap 1 channels 8"), "the card's map set on the HDMI: {meta}");
    let inst = rig.output();
    let positions = |fake: &str| {
        let i = played_on(&inst, fake);
        let d = i[0].data();
        let fb = i[0].fb;
        // (the join's and the leave's faded frames carry no whole tags: left out; and the
        // frames the HDMI copy's speed read between two (`--ramp`: their tag reads as no ramp's,
        // `content`), whose channel tags are no frame's: with the tag's complement on channel 1
        // a frame read between two read as the tag now and then, the complement being linear,
        // and its channel tags a position off, the copy walking a whole frame to stay nearest
        // its instant, `resample` module doc)
        (0..d.len() / fb).map(|k| &d[k * fb..(k + 1) * fb]).filter(|f| content(f).is_some()).map(|f| (2..8).map(|c| tag_pos(f, c)).collect::<Vec<_>>()).filter(|p| p.iter().all(Option::is_some)).collect::<Vec<_>>()
    };
    let hdmi = positions("yfake_b");
    let vs = positions("yfake_c");
    let want_hdmi: Vec<Option<u32>> = [7, 8, 9, 10, 5, 6].into_iter().map(Some).collect();
    let want_vs: Vec<Option<u32>> = [5, 6, 7, 8, 9, 10].into_iter().map(Some).collect();
    eprintln!("chmap: HDMI {} frames, first {:?}; renderer {} frames, first {:?}", hdmi.len(), hdmi.first(), vs.len(), vs.first());
    assert!(hdmi.len() > 48000 && hdmi.iter().all(|p| *p == want_hdmi), "the HDMI's channels: {:?}", hdmi.iter().find(|p| **p != want_hdmi));
    assert!(vs.len() > 48000 && vs.iter().all(|p| *p == want_vs), "the renderer's channels: {:?}", vs.iter().find(|p| **p != want_vs));
}

/// A bitstream the player passes through (its passthrough setting: AC-3 here) plays on the
/// HDMI as it does with Virtual Sound off: whole bursts, every one bit-exact and in order from
/// the join, pause bursts (never zeros) before the first, while the renderer takes it too
#[test]
fn a_passed_through_bitstream_plays_whole_on_the_hdmi() {
    let Some(mut rig) = Rig::new("beside_iec", &fakes(), CORE).rt() else { return };
    let mut stub = rig.stub_spawn("r", &["--out", "yfake_c", "--lead-ms", "10", "--declared-ms", "20", "--codecs", "0x1bc", "--beside"]);
    wait_for(&rig, "core.log", "renderer attached", 1, 5);
    let (out, _) = rig.client("c", &["--device", "yse_hdmi", "--mode", "ac3", "--seconds", "3"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let _ = stub.kill();
    let _ = stub.wait();
    let core = rig.read("core.log");
    rig.stop();
    eprintln!("{}", core.lines().filter(|l| l.contains("HDMI")).collect::<Vec<_>>().join("\n"));
    assert!(core.contains("HDMI alongside Virtual Sound: the bitstream on the card"), "{core}");
    assert!(core.contains("on the renderer route"), "{core}");
    let inst = rig.output();
    let h = played_on(&inst, "yfake_a");
    assert_eq!(h.len(), 1, "one HDMI instance");
    let data = h[0].data();
    // AC-3: 1536-frame bursts, Kodi's pause bursts 3 frames
    let s = yse_core::iec::check_structure(&data, h[0].fb, 3);
    let b = check_bursts(&data, h[0].fb, &s);
    let steps: Vec<i64> = b.seqs.windows(2).map(|w| w[1] as i64 - w[0] as i64).filter(|&d| d != 1).collect();
    eprintln!("iec: HDMI {} bursts ok, {} bad, seqs {:?}..{:?}, steps other than 1: {steps:?}, structure {:?}", b.ok, b.bad_crc, b.seqs.first(), b.seqs.last(), s);
    assert!(b.ok > 60, "{}", b.ok);
    assert_eq!(b.bad_crc, 0);
    assert!(steps.is_empty(), "a burst skipped or played twice after the join: {steps:?}");
    assert_eq!((s.overlaps, s.garbage_bytes), (0, 0), "{s:?}");
}

/// Virtual Sound Off (the renderer's BYE) while the HDMI plays alongside, the renderer 5 ms
/// early (its offset): the stream goes on the copy's backend, no close and no reopen, its next
/// frame right after the copy's last. One HDMI instance throughout, nothing lost or played twice
/// on it, no gap, and every frame where the told delay says, before the Off and after (the
/// offset never reaches the HDMI: the copy carried none, and the told delay is kept)
#[test]
fn virtual_sound_off_takes_the_hdmi_copy_over_with_no_gap_and_no_step() {
    off_takes_the_copy_over("beside_off", "5");
}

/// The same with the renderer 30 ms late (a negative offset): the HDMI copy plays each frame
/// before the renderer route's pump takes it, so at the Off the copy is ahead of the pump. The
/// frames between were heard on the HDMI already: the stream goes on from the copy's next
/// frame at once (the handover waited for the pump to come to the copy, which it never does
/// while the HDMI's delay exceeds the renderer's plus its offset: the stream stayed on the
/// renderer route for good)
#[test]
fn virtual_sound_off_with_the_renderer_late_takes_the_hdmi_copy_over_at_once() {
    off_takes_the_copy_over("beside_off_late", "-30");
}

fn off_takes_the_copy_over(name: &str, offset_ms: &str) {
    let Some(mut rig) = Rig::new(name, &fakes(), CORE).rt() else { return };
    let mut stub = rig.stub_spawn("r", &["--out", "yfake_c", "--lead-ms", "10", "--declared-ms", "20", "--codecs", "0x1bc", "--offset-ms", offset_ms, "--beside", "--bye-after-ms", "2000", "--from-ring"]);
    wait_for(&rig, "core.log", "renderer attached", 1, 5);
    let (out, log) = rig.client("c", &[PCM, &["--seconds", "4"]].concat());
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let _ = stub.wait();
    let core = rig.read("core.log");
    rig.stop();
    eprintln!("{}", core.lines().filter(|l| l.contains("HDMI") || l.contains("to backend") || l.contains("detached")).collect::<Vec<_>>().join("\n"));
    assert!(core.contains("its HDMI copy's backend and place taken over"), "{core}");
    let inst = rig.output();
    let hdmi_inst = played_on(&inst, "yfake_a");
    let hdmi = Played::new(&hdmi_inst);
    let (lost, dup, at) = holes(&hdmi);
    // the longest silence inside the content on the HDMI (silence to the bit between the first
    // and the last place read of the player's content, and a frame: the time between two
    // content frames heard in a row). Read between content runs (`Played::runs`), a copy read
    // between its frames by its speed across the ramp's wrap read as 98 frames of gap, which
    // were content heard (`holes`)
    let seg = hdmi.place_runs.iter().max_by_key(|r| r.4 - r.3).map_or(0, |r| r.0);
    let span = hdmi.place_runs.iter().filter(|r| r.0 == seg).fold((u64::MAX, 0u64), |m, r| (m.0.min(r.3), m.1.max(r.4)));
    let gap = hdmi
        .zero_runs
        .iter()
        .filter(|&&(g, n)| g > span.0 && g + n <= span.1)
        .filter_map(|&(g, n)| Some((hdmi.time_of(g + n)? - hdmi.time_of(g - 1)?) / 1e6).map(|t| (t, g, n)))
        .fold((0.0f64, 0u64, 0u64), |m, x| if x.0 > m.0 { x } else { m });
    eprintln!("off: the longest gap {:.3} ms, {} frames of silence from global frame {}", gap.0, gap.2, gap.1);
    let gap = gap.0;
    let t0 = log.samples.first().map_or(0, |s| s.t1);
    let (n, p99, max) = time_errors(&hdmi, &log, |t| t > t0 + 100_000_000);
    eprintln!("off: HDMI instances {}, {n} samples p99 {p99:.2} max {max:.2} frames off the told instant across the Off; lost {lost} {at:?}, twice {dup}, longest gap {gap:.3} ms, silence fill inside {}", hdmi_inst.len(), hdmi.inner_underrun);
    assert_eq!(hdmi_inst.len(), 1, "the HDMI was closed and opened again");
    assert_eq!((lost, dup), (0, 0), "{at:?}");
    assert!(gap < 0.03, "a gap in the HDMI's content: {gap} ms");
    assert_eq!(hdmi.inner_underrun, 0);
    assert!(n >= 60 && max < HDMI_EXACT_FRAMES, "the HDMI off its instant across the Off: {n} {max}");
}

/// No clock trim (--no-trim; the rig has none either) and the HDMI's clock 200 ppm off the
/// renderer's output's (its fake at 230 ppm, the renderer's at 30: the HDMI runs fast): the copy
/// is read slower to follow it, never a frame put in or left out by a placement. It reads frame
/// for frame, held to the nearest whole frame of its instant by whole frames walked at the
/// speed's limit, until those and what is left are the trim's deadband off, then follows the
/// clock, its drift learned. The sinc reads it between its frames from there: the client's ramp
/// (`--ramp`) says where each was read
#[test]
fn with_no_trim_the_copy_follows_a_drifting_clock_by_its_speed() {
    let fakes = vec![Fake { name: "yfake_a", ppm: 230.0, fifo: 32 }, Fake { name: "yfake_b", ppm: 30.0, fifo: 16 }, Fake { name: "yfake_c", ppm: 30.0, fifo: 0 }];
    let core: Vec<&str> = [CORE, &["--no-trim"]].concat();
    let Some(mut rig) = Rig::new("beside_drift", &fakes, &core).rt() else { return };
    let mut stub = rig.stub_spawn("r", &["--out", "yfake_c", "--lead-ms", "10", "--declared-ms", "20", "--codecs", "0x1bc", "--beside"]);
    wait_for(&rig, "core.log", "renderer attached", 1, 5);
    let (out, log) = rig.client("c", &[PCM, &["--seconds", "45"]].concat());
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let _ = stub.kill();
    let _ = stub.wait();
    let core_log = rig.read("core.log");
    rig.stop();
    eprintln!("{}", core_log.lines().filter(|l| l.contains("HDMI")).collect::<Vec<_>>().join("\n"));
    assert!(!core_log.contains("placed again") && !core_log.contains("placed on its instant"), "a placement mid-stream: {core_log}");
    assert_eq!(core_log.matches("HDMI alongside placed").count(), 1, "one placement, at the join");
    let inst = rig.output();
    let hdmi = Played::new(&played_on(&inst, "yfake_a"));
    let t0 = log.samples.first().map_or(0, |s| s.t1);
    let at = |from: u64, to: u64| time_errors(&hdmi, &log, move |t| t > t0 + from * 1_000_000_000 && t <= t0 + to * 1_000_000_000);
    let ms = |f: f64| f / 48.0;
    let mut by5 = Vec::new();
    // (from the first write past the prefill: before it the renderer route tells its declared latency)
    by5.push(time_errors(&hdmi, &log, |t| t > t0 + 100_000_000 && t <= t0 + 5_000_000_000).2);
    for k in 1..9 {
        by5.push(at(k * 5, k * 5 + 5).2);
    }
    let (n_late, p99_late, max_late) = at(35, 46);
    // the content read slower, between its frames: one frame of content a frame read, to the
    // speed, nothing left out or played twice
    let steps = hdmi.content_steps(0, u64::MAX);
    eprintln!(
        "drift: the worst off its instant each 5 s (ms): {:?}; from 35 s on {n_late} samples p99 {p99_late:.2} max {max_late:.2} frames; the content stepped {steps:?}",
        by5.iter().map(|f| (ms(*f) * 1000.0).round() / 1000.0).collect::<Vec<_>>()
    );
    assert!(n_late >= 80 && max_late < HDMI_EXACT_FRAMES + 0.5, "the copy off its instant once its drift is learned: {max_late}");
    assert!(steps.is_empty(), "the content stepped while read slower: {steps:?}");
}

/// Every burst start in what a fake played: (its frame in the instance, its seq). The client's
/// bursts carry their seq as the payload's first u32 (Pa Pb Pc Pd, then the payload); an
/// order-zero resampler's frame given twice or left out moves a burst by a frame or breaks one
/// (left out here)
fn burst_starts(data: &[u8], fb: usize) -> Vec<(u64, u32)> {
    let w = |at: usize| u16::from_le_bytes([data[at], data[at + 1]]);
    let mut v = Vec::new();
    let n = data.len() / fb;
    for k in 0..n.saturating_sub(3) {
        let at = k * fb;
        if w(at) == yse_core::iec::PA && w(at + 2) == yse_core::iec::PB && w(at + 4) & 0x1f == 1 {
            let seq = u32::from_le_bytes([data[at + 8], data[at + 9], data[at + 10], data[at + 11]]);
            v.push((k as u64, seq));
        }
    }
    v
}

/// The told delay against when the frame told was heard, on a fake that played the client's
/// AC-3 (1536 frames a burst): (sample instant, error in frames of 48 kHz: told less heard). The
/// told delay counts frames of the clock that tells it (`told_rate`, frames a second: the HDMI's
/// when it leads, 200 ppm off nominal), so it is read as time at that rate
fn iec_told_errors(inst: &Instance, log: &ClientLog, from: u64, told_rate: f64) -> Vec<(u64, f64)> {
    let starts = burst_starts(&inst.data(), inst.fb);
    let at: std::collections::HashMap<u32, u64> = starts.iter().map(|&(k, q)| (q, k)).collect();
    let mut v = Vec::new();
    for s in log.samples.iter().filter(|s| s.t1 > from && (s.t2 - s.t1) * 48 < 1_000_000) {
        let f = s.written & 0xff_ffff;
        let Some(&k) = at.get(&((f / 1536) as u32)) else { continue };
        let heard = inst.time_of(k + f % 1536);
        let mid = (s.t1 + s.t2) as f64 / 2.0;
        v.push((s.t1, (s.delay as f64 / told_rate - (heard - mid) / 1e9) * 48000.0));
    }
    v
}

/// AC-3 passed through on a clock no trim reaches, the HDMI's fake 200 ppm off the renderer's
/// (--no-trim; the rig has none either): the HDMI leads, as it does with Virtual Sound off on such
/// a box. Its bursts play whole and in order, placed once; the player is told from its clock (the
/// told delay tracks the HDMI, the picture following it, Kodi dropping or repeating video frames);
/// the renderer is asked to follow that clock (the stand-in plays the rate asked)
/// and is heard within the deadband of told plus its own delay (its offset 5 ms early). Nothing is
/// put in or left out of the HDMI
#[test]
fn with_no_trim_a_bitstream_leads_and_the_renderer_follows_it() {
    iec_leads("beside_drift_iec", false);
}

/// The same with the player's page (its picture's clock, as Kodi gives it): the renderer's rate
/// is still the HDMI's to ask. The rate law of the renderer route (engine/vs.rs) reads the
/// picture from the page and asked its own rate in the same tick, before the copy asked the
/// HDMI's (`hdmi_leads`): one owner of the ask per tick, the copy's while it leads
#[test]
fn with_no_trim_a_bitstream_leads_and_the_renderer_follows_it_with_a_page() {
    iec_leads("beside_drift_iec_page", true);
}

fn iec_leads(tag: &str, with_page: bool) {
    let fakes = vec![Fake { name: "yfake_a", ppm: 230.0, fifo: 32 }, Fake { name: "yfake_b", ppm: 30.0, fifo: 16 }, Fake { name: "yfake_c", ppm: 30.0, fifo: 0 }];
    let core: Vec<&str> = [CORE, &["--no-trim"]].concat();
    let Some(mut rig) = Rig::new(tag, &fakes, &core).rt() else { return };
    let mut stub = rig.stub_spawn("r", &["--out", "yfake_c", "--lead-ms", "10", "--declared-ms", "20", "--codecs", "0x1bc", "--offset-ms", "5", "--beside", "--trace-rate"]);
    wait_for(&rig, "core.log", "renderer attached", 1, 5);
    let page = rig.page.display().to_string();
    let mut args = vec!["--device", "yse_hdmi", "--mode", "ac3", "--seconds", "30"];
    if with_page {
        args.extend(["--page", page.as_str()]);
    }
    let (out, log) = rig.client("c", &args);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let _ = stub.kill();
    let _ = stub.wait();
    let core_log = rig.read("core.log");
    let asks: Vec<(u64, f64)> = rig.read("r.stub").lines().filter_map(|l| {
        let mut w = l.strip_prefix("rate ask ")?.split(" at ");
        let ppb: f64 = w.next()?.parse().ok()?;
        Some((w.next()?.trim().parse().ok()?, ppb / 1e3))
    }).collect();
    rig.stop();
    let ppm: Vec<String> = asks.iter().map(|a| format!("{:.1}", a.1)).collect();
    eprintln!("{tag}: {} rates asked taken by the renderer (ppm): {}", asks.len(), ppm.join(" "));
    // one owner of the ask: the copy's follower, whose ask moves on (at most 22 ppm from one
    // taken to the next in 295, the run with no page). A second asker shows as a jump away and
    // back: the route's law asked -100 ppm between the copy's +205 (a dozen in 30 s, with the page)
    let jumps: Vec<(u64, f64, f64)> = asks.windows(2).filter(|w| (w[1].1 - w[0].1).abs() > 50.0).map(|w| (w[1].0, w[0].1, w[1].1)).collect();
    assert!(asks.len() > 100 && jumps.is_empty(), "{tag}: the renderer's ask from two owners: {} jumps (instant, from, to ppm) {jumps:?}", jumps.len());
    eprintln!("{}", core_log.lines().filter(|l| l.contains("HDMI")).collect::<Vec<_>>().join("\n"));
    assert_eq!(core_log.matches("HDMI alongside placed").count(), 1, "one placement, at the join: {core_log}");
    assert!(core_log.contains("the player told from the HDMI's clock"), "{core_log}");
    let inst = rig.output();
    let h = played_on(&inst, "yfake_a");
    assert_eq!(h.len(), 1);
    let data = h[0].data();
    let st = yse_core::iec::check_structure(&data, h[0].fb, 3);
    let b = check_bursts(&data, h[0].fb, &st);
    let steps: Vec<i64> = b.seqs.windows(2).map(|w| w[1] as i64 - w[0] as i64).filter(|&d| d != 1).collect();
    // the told delay against the HDMI, and against the renderer's output less its 5 ms (240 frames)
    let t0 = log.samples.first().map_or(0, |s| s.t1);
    let joined = t0 + 300_000_000;
    let rate_h = h[0].real_rate();
    let hd = iec_told_errors(&h[0], &log, joined, rate_h);
    let vs_inst = played_on(&inst, "yfake_c");
    let vs: Vec<(u64, f64)> = vs_inst.iter().flat_map(|i| iec_told_errors(i, &log, joined, rate_h)).map(|(t, e)| (t, e - 240.0)).collect();
    let worst = |v: &[(u64, f64)], from: u64| v.iter().filter(|x| x.0 > from).map(|x| x.1.abs()).fold(0.0f64, f64::max);
    let by5 = |v: &[(u64, f64)]| (0..6).map(|k| v.iter().filter(|x| x.0 > t0 + k * 5_000_000_000 && x.0 <= t0 + (k + 1) * 5_000_000_000).map(|x| x.1.abs()).fold(0.0f64, f64::max)).map(|f| (f / 48.0 * 1000.0).round() / 1000.0).collect::<Vec<_>>();
    eprintln!(
        "iec lead: HDMI {} bursts ok, {} bad, steps {steps:?}; told against the HDMI: {} samples, worst {:.2} frames, per 5 s (ms) {:?}; against the renderer's output less its offset: {} samples, worst {:.2} frames, per 5 s (ms) {:?}",
        b.ok, b.bad_crc, hd.len(), worst(&hd, 0), by5(&hd), vs.len(), worst(&vs, 0), by5(&vs)
    );
    assert!(b.ok > 900 && b.bad_crc == 0 && steps.is_empty(), "the HDMI's bursts: {steps:?}");
    assert_eq!((st.overlaps, st.garbage_bytes), (0, 0));
    assert!(hd.len() > 400 && worst(&hd, 0) < HDMI_EXACT_FRAMES, "the told delay off the HDMI: {}", worst(&hd, 0));
    let deadband = yse_core::trim::DEADBAND_S * 48000.0;
    assert!(vs.len() > 400 && worst(&vs, 0) < deadband + RENDER_EXACT_FRAMES, "the renderer off told + its delay: {} frames", worst(&vs, 0));
}

/// Off with HDMI alongside around a pause: the move to the HDMI waits for nothing that cannot
/// come (the copy's let-go backend is never held: the copy posts no hold), and an On in a pause
/// leaves no backend held at the clock's stop, so the copy opens the HDMI. (go_ms: when the
/// renderer comes after the player's start; script: the player's pause; bye: its Off after it
/// came.) Each case: the stream goes to a backend at the Off, the player's writes never fail,
/// no "Off not followed"
#[test]
fn off_with_hdmi_alongside_never_waits_for_a_held_backend() {
    for (tag, go_ms, script, bye) in [
        // On in a pause (taken once the clock runs again), Off after the resume
        ("beside_on_paused_off", 1700u64, "1.0:stop:1500", "1500"),
        // the renderer there first (go_ms 0), the copy on the HDMI from the start; a pause
        // holds it; Off in the pause, then the resume
        ("beside_off_in_pause", 0, "3.0:stop:1500", "3200"),
        // the same, Off after the resume
        ("beside_off_after_pause", 0, "3.0:stop:800", "4200"),
    ] {
        let Some(mut rig) = Rig::new(tag, &fakes(), CORE).rt() else { return };
        let page = rig.page.display().to_string();
        let start = rig.start_file().display().to_string();
        let mut stub = rig.stub_spawn_gated("r", &["--out", "yfake_c", "--lead-ms", "10", "--declared-ms", "20", "--codecs", "0x1bc", "--offset-ms", "5", "--beside", "--bye-after-ms", bye]);
        if go_ms == 0 {
            rig.go("r");
            wait_for(&rig, "core.log", "renderer attached", 1, 5);
        }
        let mut c = rig.client_spawn("c", &[PCM, &["--seconds", "6", "--page", &page, "--start-file", &start, "--script", script]].concat());
        if go_ms > 0 {
            std::thread::sleep(Duration::from_millis(go_ms));
            rig.go("r");
        }
        let _ = stub.wait();
        let ok = c.wait().unwrap().success();
        let core = rig.read("core.log");
        let err = rig.read("c.stderr");
        let text = rig.read("c.client");
        rig.stop();
        eprintln!("{tag}: {}", core.lines().filter(|l| l.contains("HDMI") || l.contains("to backend") || l.contains("to the renderer") || l.contains("detached") || l.contains("Off not followed") || l.contains("let go")).collect::<Vec<_>>().join("\n"));
        assert!(ok, "{tag}: {err}");
        assert!(core.contains("plays alongside"), "{tag}: HDMI alongside: {core}");
        let det = core.find("renderer detached").unwrap_or_else(|| panic!("{tag}: no Off: {core}"));
        // the moment asked for: the copy on the HDMI before the Off, its backend open (an On in
        // the pause waits for the clock to run: no backend left held at its stop, whose PCM the
        // copy could never open)
        assert!(core[..det].contains("HDMI alongside Virtual Sound: PCM on the card"), "{tag}: no copy before the Off: {core}");
        assert!(core[..det].contains("HDMI alongside placed"), "{tag}: the copy never played before the Off: {core}");
        assert!(core[det..].contains("from the renderer"), "{tag}: the stream stayed on the renderer route after the Off: {core}");
        assert!(!core.contains("Off not followed"), "{tag}: {core}");
        assert!(text.contains("write_errors 0") && !err.contains("engine took nothing"), "{tag}: the player's writes failed: {err}");
    }
}

/// Two streams, a film and GUI sounds (each a stream of its own): the film's HDMI copy lets go
/// of its backend at an Off in a pause, and a GUI sound is given that backend while it plays
/// out (2 s: past the second an Off may wait), short ones after it. The film waits for the
/// backend its own copy let go only while it is its copy's: once given to the sound it is that
/// stream's (`set_stream_slot` clears the let-go), and the film waits for the PCM as for any
/// other stream on it. Kept, the let-go outlived its backend's next owner and the film's Off
/// was said held by "its HDMI copy still lets go of the PCM" while the sound played. The film
/// goes to a backend after the Off, every write of either player taken.
///
/// The sound plays on the renderer when the Off comes (the renderer's BYE given once the rig
/// saw the film held in its pause and the sound on the renderer route): it leaves the renderer
/// with the film, and the backend the copy let go is the one it is given whichever of the two
/// streams the core moves first (before the let-go the copy still carries that PCM, and the
/// sound waits for it). A sound started from the let-go has the backend's play-out to come in
/// (its lead and the fade, some 16 ms), less than a player takes to open; one that came after it
/// opened a backend of its own, and the moment asked for was not tested
#[test]
fn a_backend_its_copy_let_go_given_to_a_gui_sound_holds_the_film_no_more() {
    let tag = "beside_gui_sounds";
    let Some(mut rig) = Rig::new(tag, &fakes(), CORE).rt() else { return };
    let page = rig.page.display().to_string();
    let start = rig.start_file().display().to_string();
    let bye = rig.start_file().with_file_name("r.bye");
    let _ = std::fs::remove_file(&bye);
    let bye_s = bye.display().to_string();
    let mut stub = rig.stub_spawn_gated("r", &["--out", "yfake_c", "--lead-ms", "10", "--declared-ms", "20", "--codecs", "0x1bc", "--offset-ms", "5", "--beside", "--bye-file", &bye_s]);
    rig.go("r");
    wait_for(&rig, "core.log", "renderer attached", 1, 5);
    let mut film = rig.client_spawn("c", &[PCM, &["--seconds", "6", "--seg", "1", "--page", &page, "--start-file", &start, "--script", "3.0:stop:1500"]].concat());
    // the film held in its pause, its copy on the HDMI; the long sound on the renderer route
    wait_for(&rig, "c.client", "# held at", 1, 10);
    let mut long = rig.client_spawn("g0", &[PCM, &["--seconds", "2", "--seg", "2"]].concat());
    wait_for(&rig, "core.log", "stream 1: on the renderer", 1, 5);
    std::fs::write(&bye, b"").unwrap();
    // short sounds after it, one after another, 150 ms apart
    wait_for(&rig, "core.log", "HDMI alongside let go of backend", 1, 5);
    let mut sounds = Vec::new();
    for k in 1..12u32 {
        let (out, _) = rig.client(&format!("g{k}"), &[PCM, &["--seconds", "0.05", "--seg", &(k + 2).to_string()]].concat());
        sounds.push(out);
        std::thread::sleep(Duration::from_millis(150));
    }
    let long_ok = long.wait().unwrap().success();
    let _ = stub.wait();
    let ok = film.wait().unwrap().success();
    let core = rig.read("core.log");
    let err = rig.read("c.stderr");
    let text = rig.read("c.client");
    rig.stop();
    eprintln!("{tag}: {}", core.lines().filter(|l| l.contains("HDMI") || l.contains("backend") || l.contains("to the renderer") || l.contains("detached") || l.contains("Off not followed") || l.contains("let go")).collect::<Vec<_>>().join("\n"));
    assert!(ok, "{tag}: {err}");
    assert!(long_ok, "{tag}: the long GUI sound: {}", rig.read("g0.stderr"));
    for (k, out) in sounds.iter().enumerate() {
        assert!(out.status.success(), "{tag}: GUI sound {}: {}", k + 1, String::from_utf8_lossy(&out.stderr));
    }
    // what the HDMI played: the copy (the film's segment, 1), the long sound (2); runs of more
    // than a frame (a faded frame's two scaled samples read as a tag now and then: `holes`)
    let hdmi = played_on(&rig.output(), "yfake_a");
    let all = Played::new(&hdmi);
    let runs = |p: &Played, seg: u32| p.runs.iter().copied().filter(|r| r.0 == seg && r.3 > 1).collect::<Vec<_>>();
    let span = |r: (u32, u32, u64, u64)| (all.time_of(r.2).unwrap(), all.time_of(r.2 + r.3 - 1).unwrap());
    let sound: Vec<_> = runs(&all, 2).into_iter().map(span).collect();
    let film_runs: Vec<_> = runs(&all, 1).into_iter().map(span).collect();
    let (Some(s0), Some(s1)) = (sound.first().map(|s| s.0), sound.last().map(|s| s.1)) else { panic!("{tag}: the long sound never played on the HDMI: {:?}", all.runs) };
    // the sound given the backend the copy let go: it plays in the PCM the copy played in, on
    // from it (no close and open between them)
    let given = hdmi.iter().any(|i| {
        let p = Played::new(std::slice::from_ref(i));
        let (film, sound) = (runs(&p, 1), runs(&p, 2));
        sound.first().is_some_and(|s| film.iter().any(|f| f.2 < s.2))
    });
    let segs = |i: &Instance| {
        let p = Played::new(std::slice::from_ref(i));
        p.runs.iter().filter(|r| r.3 > 1).map(|r| (r.0, r.3)).collect::<Vec<_>>()
    };
    assert!(given, "{tag}: the long sound was not given the backend the film's copy let go (each PCM open's (segment, frames)): {:?}", hdmi.iter().map(segs).collect::<Vec<_>>());
    // the film not on the HDMI while the sound holds it (no backend of its own reopened on that
    // PCM), and on it after
    assert!(!film_runs.iter().any(|f| f.1 >= s0 && f.0 <= s1), "{tag}: the film played on the HDMI while the sound held it");
    assert!(film_runs.iter().any(|f| f.0 > s1), "{tag}: the film never went to a backend after the Off");
    assert!(!core.contains("its HDMI copy still lets go of the PCM"), "{tag}: the let-go outlived the backend's next owner: {core}");
    // (the only wait: the PCM the sound plays on, one stream on it at a time)
    assert!(core.lines().filter(|l| l.contains("Off not followed")).all(|l| l.contains("its PCM carries another stream")), "{tag}: {core}");
    assert!(text.contains("write_errors 0") && !err.contains("engine took nothing"), "{tag}: the film's writes failed: {err}");
}
