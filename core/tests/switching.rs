// SPDX-License-Identifier: GPL-2.0-or-later
//! Route changes at defined points of a stream's life (no randomness): each
//! case reproduces, every run, what the random-switch continuity test met
//! once in a while.
mod common;
use common::*;
use std::time::Instant;

fn fakes() -> Vec<Fake> {
    vec![Fake { name: "yfake_a", ppm: 30.0, fifo: 32 }, Fake { name: "yfake_b", ppm: -20.0, fifo: 16 }]
}
const CORE: &[&str] = &["--pcm", "hdmi=yfake_a", "--pcm", "surround71=yfake_b", "--fifo-frames", "hdmi=32", "--fifo-frames", "surround71=16"];

/// C: a route change in the tick the core takes a stream, before its
/// generation is acknowledged. The backend it leaves never started; it must
/// not be the one the stream moves to, and the stream must start: the
/// player is acknowledged at once (no 5 s wait) and every frame plays once.
#[test]
fn a_route_change_before_the_stream_started_lets_it_start() {
    let Some(mut rig) = Rig::new("switch_at_claim", &fakes(), CORE).rt() else { return };
    rig.reap_core();
    rig.start_core_env(&[("YSE_CORE_SWITCH", "claim")]);
    let t0 = Instant::now();
    let (out, log) = rig.client("c", &["--device", "yse", "--mode", "pcm", "--seconds", "1"]);
    // the client's own time: less what its start waited for rtkit's burst limit (the rig's,
    // before the client may open anything; 4.5 s of one such run's 5.55, the stream's own 1.0 s
    // and its 0.21 s drain on time, with other suites asking rtkit too)
    let (all, rt) = (t0.elapsed().as_secs_f64(), rig.rt_waited("c").max(0.0));
    let took = all - rt;
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    let core = rig.read("core.log");
    rig.stop();
    eprintln!("switch at claim: the client took {took:.2} s ({rt:.1} more waiting for rtkit); {} route change(s)", core.matches("route change").count());
    assert!(!stderr.contains("no acknowledgement"), "{stderr}");
    assert!(out.status.success(), "{stderr}");
    assert!(took < 3.0, "{took:.2} s ({rt:.1} more waiting for rtkit)");
    assert!(core.contains("route change"), "the switch happened: {core}");
    assert!(!core.contains("route change backend 0 -> 0") && !core.lines().any(|l| l.contains("route change backend") && {
        let w: Vec<&str> = l.split_whitespace().collect();
        w.iter().position(|x| *x == "->").is_some_and(|k| w[k - 1] == w[k + 1])
    }), "a backend followed itself: {core}");
    let played = Played::new(&rig.output());
    let written = log.samples.iter().map(|s| s.written).max().unwrap_or(0);
    let frames: u64 = played.runs.iter().map(|r| r.3).sum();
    assert_eq!(content_holes(&played), (0, 0));
    assert!(frames >= written.saturating_sub(log.opens[0].4), "{frames} of {written}");
}

/// a stream switched once at `point`, for each format: the told delay
/// against what played, to the frame; nothing lost or twice; no silence
/// fill inside the stream
fn switched_once(point: &str) {
    let Some(mut rig) = Rig::new(&format!("switch_at_{point}"), &fakes(), CORE).rt() else { return };
    rig.reap_core();
    rig.start_core_env(&[("YSE_CORE_SWITCH", point)]);
    let cases = [(44100, 2, "s16"), (48000, 8, "s32"), (96000, 8, "s32"), (96000, 2, "s16")];
    let mut logs = Vec::new();
    for (k, (rate, ch, fmt)) in cases.iter().enumerate() {
        let tag = format!("c{k}");
        let (out, log) = rig.client(
            &tag,
            &["--device", "yse", "--mode", "pcm", "--rate", &rate.to_string(), "--channels", &ch.to_string(), "--format", fmt, "--seconds", "1.5", "--seg", &k.to_string()],
        );
        assert!(out.status.success(), "{tag}: {}", String::from_utf8_lossy(&out.stderr));
        logs.push((tag, log));
    }
    let core = rig.read("core.log");
    rig.stop();
    let changes = core.matches("route change").count();
    let played = Played::new(&rig.output());
    for (tag, log) in &logs {
        let e = delay_errors(&played, log, clamp_of(log));
        eprintln!("switch at {point}, {tag}: {} samples, |error| max {:.3} frames, {} at or over one frame, worst {:?}", e.n, e.max_abs, e.over_one_frame, e.worst);
        assert!(e.n > 10, "{tag}");
        assert_eq!(e.over_one_frame, 0, "{tag}: worst {:?}", e.worst);
    }
    assert!(changes >= cases.len(), "each stream switched once: {changes}");
    assert_eq!(content_holes(&played), (0, 0));
    assert_eq!(played.inner_underrun, 0, "no silence fill inside a stream");
}

#[test]
fn a_route_change_right_after_the_acknowledgement_keeps_the_delay_exact() {
    switched_once("ack");
}

#[test]
fn a_route_change_at_the_first_client_frames_keeps_the_delay_exact() {
    switched_once("data");
}

/// B: a driver close that takes 30 ms (a slow release on the box; the rig's
/// fake under disk load took 28 ms). Closing the backend a route change left
/// must not hold the holder's tick: the backend the stream moved to never
/// runs dry (no silence fill inside it), the told delay stays exact, and no
/// tick runs over 3 ms.
#[test]
fn a_slow_driver_close_never_holds_the_tick() {
    let Some(mut rig) = Rig::new("slow_close", &fakes(), CORE).rt() else { return };
    rig.reap_core();
    rig.kill_holder();
    rig.start_holder_env(&[("YSE_HOLDER_FAULT", "slow-close:30")]);
    rig.start_core_env(&[("YSE_CORE_SWITCH", "data")]);
    let (out, log) = rig.client("c", &["--device", "yse", "--mode", "pcm", "--seconds", "2"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    rig.stop();
    // the holder says its longest tick at its exit
    let holder = rig.read("holder.log");
    assert!(holder.contains("a tick ran at most"), "{holder}");
    let played = Played::new(&rig.output());
    let e = delay_errors(&played, &log, clamp_of(&log));
    let ran = holder.lines().filter_map(|l| l.strip_prefix("holder: tick gaps: max ")).filter_map(|l| l.split("ran at most ").nth(1)?.split(' ').next()?.parse::<f64>().ok()).fold(0.0, f64::max);
    eprintln!("slow close: the longest tick {ran:.3} ms, silence fill inside {} frames, |error| max {:.3} frames", played.inner_underrun, e.max_abs);
    assert!(holder.contains("route change") || holder.contains("played out"), "{holder}");
    assert_eq!(played.inner_underrun, 0, "the stream's new backend never ran dry");
    assert!(ran < 3.0, "a tick ran {ran} ms");
    assert_eq!(e.over_one_frame, 0, "{:?}", e.worst);
    assert_eq!(content_holes(&played), (0, 0));
}

/// D (the gate, run 5): a stream that changed route ends while the backend
/// it left still plays out (write-closed, running); the next stream of the
/// same class continues on it. It must not be closed as played out with
/// that stream on it (its frames never played, its generation never
/// acknowledged), nor take this stream's frames as write-closed ones.
/// The route changes once the stream is draining with all it wrote taken
/// (YSE_CORE_SWITCH=drained: the backend left holds all that remains); its
/// close once played out is held 300 ms (YSE_HOLDER_FAULT=slow-playout), so
/// the next stream always comes while it runs; that player prepares and
/// writes its first frames 600 ms later (Kodi demuxing), after the play-out
#[test]
fn a_new_stream_on_a_backend_still_playing_out_plays() {
    let Some(mut rig) = Rig::new("switch_then_new_stream", &fakes(), CORE).rt() else { return };
    rig.reap_core();
    rig.kill_holder();
    rig.start_holder_env(&[("YSE_HOLDER_FAULT", "slow-playout:300")]);
    rig.start_core_env(&[("YSE_CORE_SWITCH", "drained")]);
    let (out, _) = rig.client("c0", &["--device", "yse", "--mode", "pcm", "--format", "s32", "--seconds", "0.6", "--seg", "0"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let t0 = Instant::now();
    let (out, log) = rig.client("c1", &["--device", "yse", "--mode", "pcm", "--format", "s32", "--seconds", "1.5", "--seg", "1", "--first-write-after-ms", "600"]);
    // less what its start waited for rtkit's burst limit (the rig's, as above)
    let (all, rt) = (t0.elapsed().as_secs_f64(), rig.rt_waited("c1").max(0.0));
    let took = all - rt;
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    let core = rig.read("core.log");
    rig.stop();
    let reused = core.lines().filter(|l| l.contains("continues on backend")).collect::<Vec<_>>();
    eprintln!("new stream after a switch: the second client took {took:.2} s ({rt:.1} more waiting for rtkit); {reused:?}");
    assert!(!stderr.contains("no acknowledgement"), "{stderr}");
    assert!(out.status.success(), "{stderr}");
    assert!(took < 3.0, "{took:.2} s ({rt:.1} more waiting for rtkit)");
    let played = Played::new(&rig.output());
    let e = delay_errors(&played, &log, clamp_of(&log));
    // (the silence between the two streams on the backend they share is the
    // kernel's fill of a DMA nothing was written to, as at any switch's gap)
    assert_eq!(content_holes(&played), (0, 0));
    eprintln!("new stream after a switch: |error| max {:.3} frames ({} over one)", e.max_abs, e.over_one_frame);
    // its end too plays out on the backend it continued on (the route change at its drain
    // leaves it there): to its last frame. The holder's play-out start from the stream before
    // stood (drain_t), so this play-out closed the backend at once, the FIFO's 28 last frames
    // (of 32) never heard
    let heard_to = played.runs.iter().filter(|r| r.0 == 1).map(|r| r.1 as u64 + r.3).max().unwrap_or(0);
    assert_eq!(heard_to, 72_000, "the second stream heard to its last frame");
    assert!(e.n > 10, "{}", e.n);
    assert_eq!(e.over_one_frame, 0, "{:?}", e.worst);
}

/// The stream of D writes at once (Kodi's sink with its data ready): its
/// prefill is told while the backend it continues on (the carrier kept)
/// plays out the stream before or runs on in the hardware's silence fill
/// after it, write-closed, nothing padded. Its floor goes in when the core
/// lands it, behind the pointer: the holder first moves appl past the fill
/// (snd_pcm_forward). The prefill reads were told the fill still in the
/// FIFO as frames to play before the stream's first (the driver point run
/// through it): 25 to 30 frames on yfake_a (FIFO 32), 10 to 12 on yfake_b
/// (16), the random-switch run up to 19. No frame plays in that fill, so
/// the told delay holds over it: exact from the first read. The play-out's
/// close is held long enough (YSE_HOLDER_FAULT=slow-playout) that the second
/// stream always finds the backend still open, whatever the rig's wait for
/// rtkit before it opens
#[test]
fn a_stream_continued_on_a_kept_carrier_is_told_exactly_from_its_first_write() {
    for (fake, ch) in [("yfake_a", "2"), ("yfake_b", "8")] {
        let tag = format!("kept_carrier_{fake}");
        let Some(mut rig) = Rig::new(&tag, &fakes(), CORE).rt() else { return };
        rig.reap_core();
        rig.kill_holder();
        rig.start_holder_env(&[("YSE_HOLDER_FAULT", "slow-playout:60000")]);
        rig.start_core_env(&[("YSE_CORE_SWITCH", "drained")]);
        let (out, _) = rig.client("c0", &["--device", "yse", "--mode", "pcm", "--format", "s32", "--channels", ch, "--seconds", "0.6", "--seg", "0"]);
        assert!(out.status.success(), "{tag}: {}", String::from_utf8_lossy(&out.stderr));
        let (out, log) = rig.client("c1", &["--device", "yse", "--mode", "pcm", "--format", "s32", "--channels", ch, "--seconds", "1.5", "--seg", "1"]);
        assert!(out.status.success(), "{tag}: {}", String::from_utf8_lossy(&out.stderr));
        let core = rig.read("core.log");
        rig.stop();
        let played = Played::new(&rig.output());
        let e = delay_errors(&played, &log, clamp_of(&log));
        let prefill: Vec<_> = log.samples.iter().filter(|s| s.written <= 9600).copied().collect();
        let pre = delay_errors(&played, &ClientLog { samples: prefill, opens: log.opens.clone(), ..Default::default() }, clamp_of(&log));
        eprintln!("{tag}: {} prefill samples |error| max {:.3}; all {} samples max {:.3} frames, {} at or over one", pre.n, pre.max_abs, e.n, e.max_abs, e.over_one_frame);
        assert!(core.contains("continues on backend"), "{tag}: the stream continued on the kept carrier: {core}");
        assert!(pre.n >= 3, "{tag}: the prefill was told: {}", pre.n);
        assert_eq!(pre.over_one_frame, 0, "{tag}: prefill {:?}", pre.worst);
        assert_eq!(e.over_one_frame, 0, "{tag}: {:?}", e.worst);
        assert_eq!(content_holes(&played), (0, 0), "{tag}");
    }
}

/// A route change the holder meets between its read of the core's view of
/// the backend left and its look at the streams on it: the core write-closes
/// that backend, then moves the stream (engine.rs switch_finish). Seen with no
/// stream on it and not closed, the backend took the carrier, padded up to
/// its start fill behind the stream's last frames: heard before the new
/// backend's first frame and in no delay told before it (on a loaded laptop
/// one frame, 1.5 frames of told delay; logging.rs's 6-channel run). Every
/// backend's service waits 300 us after its view here
/// (YSE_HOLDER_FAULT=late-view), so the core's commit lands in that window at
/// most of the route changes
#[test]
fn a_route_change_met_between_the_view_and_the_streams_pads_nothing() {
    let Some(mut rig) = Rig::new("switch_late_view", &fakes(), &[CORE, &["--switch-every-ms", "40:120", "--seed", "3"]].concat()).rt() else { return };
    rig.reap_core();
    rig.kill_holder();
    rig.start_holder_env(&[("YSE_HOLDER_FAULT", "late-view:300")]);
    rig.start_core();
    let (out, log) = rig.client("c", &["--device", "yse", "--mode", "pcm", "--format", "s32", "--channels", "6", "--seconds", "4"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let core = rig.read("core.log");
    rig.stop();
    let played = Played::new(&rig.output());
    let e = delay_errors(&played, &log, clamp_of(&log));
    let changes = core.matches("route change").count();
    // the floor at the stream's start (core.log: "frames to the floor") is the
    // only run of frames not the client's before its last (the carrier after
    // its close follows it)
    let floor = played.pad_runs.first().filter(|r| r.0 == 0).map_or(0, |r| r.1);
    let end = played.runs.iter().map(|r| r.2 + r.3).max().unwrap_or(0);
    let pads: Vec<_> = played.pad_runs.iter().filter(|r| r.0 != 0 && r.0 < end).copied().collect();
    eprintln!("late view: {changes} route changes; pads after the floor ({floor}) {pads:?}; {} samples, |error| max {:.3} frames, {} at or over one", e.n, e.max_abs, e.over_one_frame);
    assert!(changes > 20, "{changes}");
    assert!(pads.is_empty(), "the carrier padded behind a stream's last frames: {pads:?}");
    assert_eq!(content_holes(&played), (0, 0));
    assert!(e.n > 50);
    assert_eq!(e.over_one_frame, 0, "{:?}", e.worst);
}

/// one published timeline, from the holder's trace (YSE_HOLDER_TRACE): when
/// it was published, its line (t0, x0, running) and its end (e after c_e)
struct Published {
    pub_ns: u64,
    t0: u64,
    x0: f64,
    running: bool,
    ahead_of_client: f64,
    x_end: f64,
}

fn published(trace: &str) -> Vec<Published> {
    let mut v = Vec::new();
    for l in trace.lines().filter(|l| l.starts_with("tl ")) {
        let w: Vec<&str> = l.split_whitespace().collect();
        let at = |k: &str| w.iter().position(|x| *x == k).map(|i| w[i + 1]).unwrap();
        v.push(Published {
            pub_ns: at("pub").parse().unwrap(),
            t0: at("t0").parse().unwrap(),
            x0: at("x0").parse().unwrap(),
            running: at("run") == "1",
            ahead_of_client: at("e").parse::<f64>().unwrap() - at("c_e").parse::<f64>().unwrap(),
            x_end: at("x_end").parse().unwrap(),
        });
    }
    v
}

/// In a route change's gap (the old backend's last frame played, the new one
/// not started) no frame passes the driver point: the delay the plugin tells
/// for a given client frame holds (spec v2 B1: it grows by the gap). The
/// told delay of the frame the client writes next is e - X(now) + (wpos -
/// c_e); with the client's writes taken out, (e - c_e) - X(now) is what must
/// stand. It is evaluated every 10 us across every gap from the timelines the
/// holder published (each from its publish on), as the plugin reads them.
/// The old backend's pointer passes its last frame into the silence fill
/// before it is closed. The plugin ran X on past that frame until the next
/// publish held it, and moved up over the silence (snd_pcm_forward), the
/// holder counted it as frames, the driver point's hold and the new backend's
/// base stepping by each move: the told delay ran short by up to a tick of
/// frames (continuity.rs: 41 frames at 96 kHz, 14 at 48; here up to 81)
#[test]
fn in_a_route_changes_gap_the_told_delay_holds() {
    let Some(mut rig) = Rig::new("switch_gap_holds", &fakes(), &[CORE, &["--switch-every-ms", "40:120", "--seed", "5"]].concat()).rt() else { return };
    rig.reap_core();
    rig.kill_holder();
    let trace = rig.dir.join("holder.trace");
    let tr = trace.display().to_string();
    rig.start_holder_env(&[("YSE_HOLDER_TRACE", &tr)]);
    rig.start_core();
    let rate = 96_000u32;
    let (out, _log) = rig.client("c", &["--device", "yse", "--mode", "pcm", "--format", "s32", "--channels", "8", "--rate", &rate.to_string(), "--seconds", "4"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    rig.stop();
    let played = Played::new(&rig.output());
    let tls = published(&std::fs::read_to_string(&trace).unwrap());
    let told_at = |t: u64| {
        let k = tls.partition_point(|p| p.pub_ns <= t);
        let p = &tls[k.checked_sub(1)?];
        // as the plugin runs it (pcm_yse.c tl_x): on from x0, never past x_end
        let x = if p.running && t > p.t0 { (p.x0 + (t - p.t0) as f64 * rate as f64 / 1e9).min(p.x_end.max(p.x0)) } else { p.x0 };
        Some(p.ahead_of_client - x)
    };
    let (mut gaps, mut worst) = (0, (0.0f64, 0u64));
    for w in played.inst.windows(2) {
        let end = w[0].0 + w[0].2 as f64 * 1e9 / w[0].3;
        let next = w[1].0;
        // a route change's gap (a client's restart is none here: one client)
        if next - end > 5e6 || next - end < 40e3 {
            continue;
        }
        gaps += 1;
        let mut t = (end + 10e3) as u64;
        let first = told_at(t);
        while (t as f64) < next - 10e3 {
            if let (Some(a), Some(b)) = (first, told_at(t))
                && (b - a).abs() > worst.0.abs() {
                    worst = (b - a, t);
                }
            t += 10_000;
        }
    }
    eprintln!("gap: {gaps} route changes' gaps; the told delay moved at most {:+.2} frames in one", worst.0);
    assert!(gaps > 20, "{gaps}");
    assert!(worst.0.abs() < 1.0, "the told delay moved {:+.2} frames in a gap (at {})", worst.0, worst.1);
}
