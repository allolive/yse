// SPDX-License-Identifier: GPL-2.0-or-later
//! The live re-land (proto 5, engine/reland.rs) against what the fake backends played: a
//! SET that moves the Virtual Sound offset mid-stream moves the content by exactly the H it
//! changes, at the frame the ring's record marks, and the delay the player is told never
//! moves; the next seek lands the new H once.
//!
//! The stand-in renderer plays the ring at the rate asked, read between its frames as a
//! renderer resamples: the player's ramp (`--ramp`) says where each frame played was read. The
//! fade before the cut scales the 10 ms of content before it: those frames are heard, their
//! ramp not readable, so they read as a hole of the fade's length (480 frames at 48 kHz) in
//! the content's places.
mod common;
use common::*;

fn fakes() -> Vec<Fake> {
    vec![Fake { name: "yfake_a", ppm: 30.0, fifo: 32 }, Fake { name: "yfake_b", ppm: -20.0, fifo: 16 }]
}
const CORE: &[&str] = &["--pcm", "hdmi=yfake_a", "--pcm", "surround71=yfake_b", "--fifo-frames", "hdmi=32", "--fifo-frames", "surround71=16"];
const PCM: &[&str] = &["--device", "yse", "--mode", "pcm", "--format", "s32", "--channels", "2", "--rate", "48000", "--ramp"];
/// render.rs: what a told delay on the renderer route is exact to, in frames
const RENDER_EXACT_FRAMES: f64 = 1.5;
/// the fade before a cut at 48 kHz (engine/reland.rs FADE_NS)
const FADE: u64 = 480;

fn wait_for(rig: &Rig, file: &str, what: &str, secs: u64) {
    let t0 = std::time::Instant::now();
    while !rig.read(file).contains(what) {
        assert!(t0.elapsed() < std::time::Duration::from_secs(secs), "no '{what}' in {file}:\n{}", rig.read(file));
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Where each content index of a segment played, against its index: g(idx) - idx (a global
/// frame and its fraction: [`Played::global_of_content`]), which moves by no more than the
/// renderer's rate (`resample::MOST` at its most) while nothing is inserted or dropped; read at
/// indices of the stream every `step`. (index, g - idx) at each index read
fn offsets(p: &Played, seg: u32, from: u32, to: u32, step: u32) -> Vec<(u32, f64)> {
    (from..to).step_by(step as usize).filter_map(|i| p.global_of_content(seg, i).map(|g| (i, g - i as f64))).collect()
}

/// The content's shift between index `before` and `after` (frames of time less the indices
/// skipped), and every other index's offset on from the one before it, to the rate: one cut,
/// nowhere else. (Read at the last index read up to `before` and the first from `after`: the
/// frame read across the cut's edge, part silence, names no place, and the offset moves by the
/// rate alone over the step between)
fn the_cut(p: &Played, seg: u32, before: u32, after: u32) -> f64 {
    const STEP: u32 = 48;
    let most = STEP as f64 * yse_core::resample::MOST + 2.0 * RAMP_READ_OFF;
    let lo = offsets(p, seg, 9600, before + 1, STEP);
    let hi = offsets(p, seg, after, after + 2 * 48000, STEP);
    assert!(lo.len() > 500 && hi.len() > 500, "{} {}", lo.len(), hi.len());
    let gb = lo.last().filter(|o| before - o.0 <= STEP).expect("the frame before the fade played").1;
    let ga = hi.first().filter(|o| o.0 - after <= STEP).expect("the first frame after the cut played").1;
    let steps = |v: &[(u32, f64)]| v.windows(2).filter(|w| (w[1].1 - w[0].1).abs() > (w[1].0 - w[0].0) as f64 / STEP as f64 * most).map(|w| (w[1].0, w[1].1 - w[0].1)).collect::<Vec<_>>();
    let (bad_lo, bad_hi) = (steps(&lo), steps(&hi));
    assert!(bad_lo.is_empty() && bad_hi.is_empty(), "another step: before {bad_lo:?} after {bad_hi:?}");
    ga - gb
}

/// When the content from index `first` on was first heard: the first index read from it (the
/// frame read across the cut's edge names no place)
fn heard_from(p: &Played, seg: u32, first: u32) -> f64 {
    (first..first + 48).find_map(|i| p.time_of_content(seg, i, f64::MIN)).expect("the first frame after the cut played")
}

/// Each sample's told delay against when its frame was heard, H being `h_after` for a frame
/// heard from `t_cut` on and 0 before (frames): (samples before, worst before, samples after,
/// worst after)
fn errors_across(p: &Played, log: &ClientLog, seg: u32, t_cut: f64, h_before: f64, h_after: f64, keep: impl Fn(u64) -> bool) -> (usize, f64, usize, f64) {
    let (mut nb, mut wb, mut na, mut wa) = (0, 0.0f64, 0, 0.0f64);
    for s in log.samples.iter().filter(|s| s.seg == seg && keep(s.t1)) {
        let Some(t) = p.time_of_content(seg, (s.written & 0xff_ffff) as u32, s.t1 as f64) else { continue };
        if (s.t2 - s.t1) as f64 * 48000.0 / 1e9 > 1.0 {
            continue;
        }
        let mid = (s.t1 as f64 + s.t2 as f64) / 2.0;
        let raw = s.delay as f64 - (t - mid) * 48000.0 / 1e9;
        if t < t_cut {
            nb += 1;
            wb = wb.max((raw + h_before).abs());
        } else {
            na += 1;
            wa = wa.max((raw + h_after).abs());
        }
    }
    (nb, wb, na, wa)
}

/// The told delay's steps: u = t * rate + delay - written is constant while the told delay
/// follows the stream (each frame told for t + delay), whatever plays; a told delay that
/// jumped by dH steps u by dH. The largest step between two samples (frames) after `from`
fn told_steps(log: &ClientLog, seg: u32, from: u64, upto: u64) -> f64 {
    let u: Vec<f64> = log
        .samples
        .iter()
        .filter(|s| s.seg == seg && s.t1 > from && s.t1 < upto && (s.t2 - s.t1) as f64 * 48000.0 / 1e9 <= 1.0)
        .map(|s| (s.t1 as f64 + s.t2 as f64) / 2.0 * 48000.0 / 1e9 + s.delay as f64 - (s.written & 0xff_ffff) as f64)
        .collect();
    u.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0, f64::max)
}

/// the raw instant the stub stamped a line starting `what` at (its "... at <ns>")
fn stub_line(rig: &Rig, what: &str) -> Option<(String, u64)> {
    rig.read("r.stub").lines().find(|l| l.starts_with(what)).map(|l| (l.to_string(), l.rsplit(' ').next().unwrap().parse().unwrap()))
}

struct Run {
    core: String,
    stub: String,
    played: Played,
    log: ClientLog,
    t_set: u64,
}

/// a 6 s stream on the renderer route, the offset moved from 0 to `to_ms` 2 s after the ring came
fn run(name: &str, to_ms: &str, client: &[&str]) -> Option<Run> {
    let mut rig = Rig::new(name, &fakes(), CORE).rt()?;
    let after = format!("2000:{to_ms}");
    let mut stub = rig.stub_spawn("r", &["--lead-ms", "10", "--declared-ms", "20", "--offset-ms", "0", "--offset-after-ms", &after]);
    wait_for(&rig, "core.log", "renderer attached", 5);
    let (out, log) = rig.client("c", &[PCM, &["--seconds", "6"], client].concat());
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let _ = stub.kill();
    let _ = stub.wait();
    let core = rig.read("core.log");
    let stub_log = rig.read("r.stub");
    let t_set = stub_line(&rig, "offset").map(|l| l.1).unwrap_or_else(|| panic!("no SET in the stub's log: {stub_log}"));
    rig.stop();
    let played = Played::new(&rig.output());
    Some(Run { core, stub: stub_log, played, log, t_set })
}

/// the re-land's record as the stand-in read it: (mark, count, offset ns) and the content
/// indices it found at the frame before the fade and at the first frame after the cut
fn record(stub: &str) -> ((u64, i64, i64), (u32, u32)) {
    let l = stub.lines().find(|l| l.starts_with("reland ") && l.contains(" kind 1 ")).unwrap_or_else(|| panic!("no live record: {stub}"));
    let w: Vec<&str> = l.split_whitespace().collect();
    let at = |k: &str| w[w.iter().position(|x| *x == k).unwrap() + 1];
    let rec = (at("mark").parse().unwrap(), at("count").parse().unwrap(), at("vs").parse().unwrap());
    let t = stub.lines().find(|l| l.starts_with("reland tags")).unwrap_or_else(|| panic!("no tags: {stub}"));
    let w: Vec<&str> = t.split_whitespace().collect();
    let at = |k: &str| u32::from_str_radix(w[w.iter().position(|x| *x == k).unwrap() + 1], 16).unwrap();
    (rec, (at("before") & 0xff_ffff, at("after") & 0xff_ffff))
}

fn check(tag: &str, r: &Run, dh: i64) {
    eprintln!("{tag}: core:\n{}", r.core.lines().filter(|l| l.contains("re-land") || l.contains("Virtual Sound offset") || l.contains("landed at")).collect::<Vec<_>>().join("\n"));
    assert!(r.core.contains("re-landed live"), "{}", r.core);
    // the record: the mark, dH, the offset; the ring's frames around it as the record says
    let ((mark, count, vs), (before, after)) = record(&r.stub);
    eprintln!("{tag}: record mark {mark} count {count} vs {vs}; content index before the fade {before}, first after the cut {after}");
    assert_eq!(count, dh);
    assert_eq!(vs, -dh * 1_000_000_000 / 48000);
    assert!(mark > 48000, "{mark}");
    // the frame before the fade is content index i, the first after the cut i + 1 + the fade
    // + what was dropped (nothing skipped for silence)
    assert_eq!(after as i64 - before as i64, 1 + FADE as i64 + (-dh).max(0), "the cut at the marked frame");
    // what played: one cut, the content's time moved by exactly dH there
    let shift = the_cut(&r.played, 0, before, after);
    eprintln!("{tag}: the content's shift at the cut in what played {shift:.3} frames; silence fill inside {}", r.played.inner_underrun);
    assert!((shift - dh as f64).abs() < 0.5, "the content moved by dH, exactly: {shift}");
    let first = after;
    assert_eq!(r.played.inner_underrun, 0, "no run dry inside the stream");
    // the told delay against when each frame was heard: exact before, exact with dH after
    let t_cut = heard_from(&r.played, 0, first);
    let t0 = r.log.samples.first().map_or(0, |s| s.t1);
    let (nb, wb, na, wa) = errors_across(&r.played, &r.log, 0, t_cut, 0.0, dh as f64, |t| t > t0 + 30_000_000);
    eprintln!("{tag}: told against heard: before the cut {nb} samples, worst {wb:.2} frames; after (H moved by {dh}) {na} samples, worst {wa:.2}");
    assert!(nb > 20 && na > 20, "{nb} {na}");
    assert!(wb < RENDER_EXACT_FRAMES && wa < RENDER_EXACT_FRAMES, "{wb} {wa}");
    // the told delay never moved: its largest step across the SET as away from it
    let near = told_steps(&r.log, 0, r.t_set.saturating_sub(300_000_000), r.t_set + 500_000_000);
    let away = told_steps(&r.log, 0, t0 + 30_000_000, r.t_set.saturating_sub(300_000_000));
    eprintln!("{tag}: the told delay's largest step: across the SET {near:.2} frames, before it {away:.2}");
    assert!(near < 2.0 * RENDER_EXACT_FRAMES, "the told delay moved at the re-land: {near} frames");
}

/// The offset made 20 ms later (H +960 frames): the ring's last 10 ms fade, then 960 frames
/// of silence; the content after it heard 960 frames later, the told delay unmoved
#[test]
fn a_later_offset_mid_stream_inserts_its_h_at_the_mark_and_tells_the_same_delay() {
    let Some(r) = run("reland_later", "-20", &[]) else { return };
    check("later", &r, 960);
}

/// The offset made 20 ms sooner (H -960): the same fade, then the player's next 960 frames
/// dropped; the content after it heard 960 frames sooner, the told delay unmoved
#[test]
fn a_sooner_offset_mid_stream_drops_its_h_at_the_mark_and_tells_the_same_delay() {
    let Some(r) = run("reland_sooner", "20", &[]) else { return };
    check("sooner", &r, -960);
}

/// A drop larger than the player has written past what the engine took (400 ms, its buffer
/// 200 ms): taken as it writes; nothing it wrote inside the drop plays, the content after it
/// heard 19200 frames sooner, the told delay unmoved
#[test]
fn a_drop_larger_than_the_player_has_written_is_taken_as_it_writes() {
    let Some(r) = run("reland_big_drop", "400", &["--buffer-ms", "200"]) else { return };
    check("big drop", &r, -19200);
}

/// After a re-land, a seek lands the new H once: the told delay against when each frame is
/// heard is off by the new H (960) after the seek as after the re-land, never by twice it.
/// The page says δ 0, so H is the offset alone
#[test]
fn the_seek_after_a_re_land_lands_the_new_h_once() {
    let Some(mut rig) = Rig::new("reland_seek", &fakes(), CORE).rt() else { return };
    let page = rig.page.display().to_string();
    let mut stub = rig.stub_spawn("r", &["--lead-ms", "10", "--declared-ms", "20", "--offset-ms", "0", "--offset-after-ms", "2000:-20"]);
    wait_for(&rig, "core.log", "renderer attached", 5);
    let (out, log) = rig.client("c", &[PCM, &["--seconds", "7", "--page", &page, "--delta-ms", "0", "--settle-after", "0.3", "--script", "4.5:gen,4.5:flush"]].concat());
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let _ = stub.kill();
    let _ = stub.wait();
    let core = rig.read("core.log");
    rig.stop();
    eprintln!("seek: core:\n{}", core.lines().filter(|l| l.contains("re-land") || l.contains("landed") || l.contains("settled")).collect::<Vec<_>>().join("\n"));
    assert!(core.contains("re-landed live"), "{core}");
    let played = Played::new(&rig.output());
    let t_flush = log.events.iter().filter(|e| e.0 == "flush").map(|e| e.2).max().expect("the client's flush");
    let t0 = log.samples.first().map_or(0, |s| s.t1);
    // before the seek: 0 before the cut, 960 after it; after the seek: 960
    let stub_log = rig.read("r.stub");
    let (_, (before, first)) = record(&stub_log);
    let shift = the_cut(&played, 0, before, first);
    assert!((shift - 960.0).abs() < 0.5, "{shift}");
    let t_cut = heard_from(&played, 0, first);
    let (nb, wb, na, wa) = errors_across(&played, &log, 0, t_cut, 0.0, 960.0, |t| t > t0 + 30_000_000 && t < t_flush);
    let segs: Vec<u32> = log.samples.iter().map(|s| s.seg).collect::<std::collections::BTreeSet<_>>().into_iter().collect();
    let seg = *segs.last().unwrap();
    let (ns, ws, _, _) = errors_across(&played, &log, seg, f64::MAX, 960.0, 0.0, |t| t > t_flush + 300_000_000);
    let (_, twice, _, _) = errors_across(&played, &log, seg, f64::MAX, 1920.0, 0.0, |t| t > t_flush + 300_000_000);
    eprintln!("seek: before it {nb} samples worst {wb:.2}, after the re-land {na} worst {wa:.2}; after the seek (H 960) {ns} samples worst {ws:.2} (against H twice: {twice:.1})");
    assert!(nb > 10 && na > 10 && ns > 10, "{nb} {na} {ns}");
    assert!(wb < RENDER_EXACT_FRAMES && wa < RENDER_EXACT_FRAMES, "{wb} {wa}");
    assert!(ws < RENDER_EXACT_FRAMES, "after the seek the H is the new one, once: {ws}");
}

/// A proto-4 renderer (before the live re-land) is taken and renders as before: its SET's
/// new offset re-lands nothing (the next landing takes it), no frame inserted or dropped
#[test]
fn a_proto_4_renderer_renders_as_before() {
    let Some(mut rig) = Rig::new("reland_proto4", &fakes(), CORE).rt() else { return };
    let mut stub = rig.stub_spawn("r", &["--lead-ms", "10", "--declared-ms", "20", "--offset-ms", "0", "--offset-after-ms", "1500:-20", "--proto", "4"]);
    wait_for(&rig, "core.log", "renderer attached", 5);
    let (out, log) = rig.client("c", &[PCM, &["--seconds", "4"]].concat());
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let _ = stub.kill();
    let _ = stub.wait();
    let core = rig.read("core.log");
    let stub_log = rig.read("r.stub");
    rig.stop();
    assert!(core.contains("on the renderer route"), "{core}");
    assert!(stub_log.contains("offset"), "{stub_log}");
    assert!(!core.contains("re-landed live"), "{core}");
    assert!(core.contains("no live re-land: a proto-4 renderer"), "{core}");
    let played = Played::new(&rig.output());
    let o = offsets(&played, 0, 9600, 3 * 48000, 480);
    assert!(o.len() > 200 && o.iter().all(|x| x.1 == o[0].1), "nothing inserted or dropped: {o:?}");
    let t0 = log.samples.first().map_or(0, |s| s.t1);
    let (n, w, _, _) = errors_across(&played, &log, 0, f64::MAX, 0.0, 0.0, |t| t > t0 + 30_000_000);
    assert!(n > 20 && w < RENDER_EXACT_FRAMES, "{n} {w}");
}
