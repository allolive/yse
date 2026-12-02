// SPDX-License-Identifier: GPL-2.0-or-later
//! The told delay across route changes and reopens, against what the fake
//! backends played (during a backend change no frame passes the
//! driver point, so the delay grows by exactly the gap).
mod common;
use common::*;

/// The excuse for silence inside a stream is the holder's own measured
/// lateness, and only as much as it explains (`silence_explained`)
#[test]
fn silence_inside_a_stream_is_excused_only_by_the_holders_late_ticks() {
    // the run that failed on the laptop: a 10.104 ms gap, one tick past the allowance, 9 frames
    let log = "holder: tick gaps: max 10.104 ms between two ticks (98.145 s after it ran real-time), a tick ran at most 0.156 ms\n\
               holder: tick lateness: max 9.136 ms over 100035 ticks, 1 over 1 ms\n";
    let late = holder_late(log);
    assert_eq!(late, HolderLate { over: 1, max_gap_ms: 10.104 });
    assert!(silence_explained(9, late, 48000), "a late tick and the silence it explains");
    assert!(silence_explained(0, HolderLate::default(), 48000), "no silence: nothing to excuse");
    let on_time = holder_late("holder: tick gaps: max 1.039 ms between two ticks (50.596 s after it ran real-time), a tick ran at most 0.081 ms\n\
                               holder: tick lateness: max 0.039 ms over 99846 ticks, 0 over 1 ms\n");
    assert_eq!(on_time.over, 0);
    assert!(!silence_explained(9, on_time, 48000), "the same silence with no late tick is the engine's");
    // the gap explains (10.104 - 1) ms: 437 frames at 48 kHz, no more
    assert!(silence_explained(437, late, 48000));
    assert!(!silence_explained(438, late, 48000), "more silence than the gap explains");
    // a holder started twice: its late ticks add up, the longest gap is the longest
    let twice = holder_late(&format!("{log}holder: tick gaps: max 3.000 ms between two ticks (1.000 s after it ran real-time), a tick ran at most 0.1 ms\nholder: tick lateness: max 2.000 ms over 10 ticks, 2 over 1 ms\n"));
    assert_eq!(twice, HolderLate { over: 3, max_gap_ms: 10.104 });
}

#[test]
fn the_delay_stays_exact_across_1000_random_switches() {
    let fakes = vec![Fake { name: "yfake_a", ppm: 30.0, fifo: 32 }, Fake { name: "yfake_b", ppm: -20.0, fifo: 16 }];
    let core = ["--pcm", "hdmi=yfake_a", "--pcm", "surround71=yfake_b", "--fifo-frames", "hdmi=32", "--fifo-frames", "surround71=16", "--switch-every-ms", "40:160", "--seed", "7"];
    let Some(mut rig) = Rig::new("continuity", &fakes, &core).rt() else { return };
    let mut rng = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = move || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    // YSE_SWITCHES: a shorter run while investigating; the test's figure is 1000
    let target: usize = std::env::var("YSE_SWITCHES").ok().and_then(|v| v.parse().ok()).unwrap_or(1000);
    let mut runs = Vec::new();
    let mut reopens = 0usize;
    loop {
        let route_changes = rig.read("core.log").matches("route change").count();
        if route_changes + reopens >= target {
            break;
        }
        let rate = [44100, 48000, 96000][(next() % 3) as usize];
        let ch = [2, 6, 8][(next() % 3) as usize];
        let fmt = ["s16", "s32"][(next() % 2) as usize];
        let secs = 1.0 + (next() % 2000) as f64 / 1000.0;
        let tag = format!("c{}", runs.len());
        let seg = (runs.len() % 100).to_string();
        let (out, log) = rig.client(
            &tag,
            &["--device", "yse", "--mode", "pcm", "--rate", &rate.to_string(), "--channels", &ch.to_string(), "--format", fmt, "--seconds", &secs.to_string(), "--seg", &seg],
        );
        assert!(out.status.success(), "{tag}: {}", String::from_utf8_lossy(&out.stderr));
        assert_eq!((log.negative, log.write_errors), (0, 0), "{tag}");
        runs.push((tag, rate, ch, fmt));
        reopens += 1;
        assert!(runs.len() < 400, "too few route changes: {}", rig.read("core.log").matches("route change").count());
    }
    let route_changes = rig.read("core.log").matches("route change").count();
    rig.stop();
    let holder = rig.read("holder.log");
    let out = rig.output();
    let played = Played::new(&out);
    let mut all = Vec::new();
    let (mut n, mut over, mut clamped, mut unplayed, mut wide) = (0, 0, 0, 0, 0);
    let mut worst = (String::new(), 0.0f64);
    for (tag, rate, ch, fmt) in &runs {
        let log = rig.client_log(tag);
        let e = delay_errors(&played, &log, clamp_of(&log));
        n += e.n;
        over += e.over_one_frame;
        clamped += e.clamped;
        unplayed += e.skipped_unplayed;
        wide += e.wide;
        if e.max_abs > worst.1.abs() {
            worst = (format!("{tag} ({rate} Hz x {ch} {fmt})"), e.worst.map(|w| w.2).unwrap_or(0.0));
        }
        all.extend(e.all);
    }
    let mut a: Vec<f64> = all.iter().map(|x| x.abs()).collect();
    a.sort_by(|x, y| x.partial_cmp(y).unwrap());
    let mean = all.iter().sum::<f64>() / all.len() as f64;
    eprintln!(
        "continuity: {route_changes} route changes + {reopens} reopens over {} backend instances; {n} samples ({clamped} at the floor, {unplayed} of unplayed frames, {wide} with a delay call longer than a frame): \
         |error| p50 {:.3} p99 {:.3} max {:.3} frames, mean {mean:+.3}, {over} at or over one frame; worst in {}; silence fill {} frames ({} inside a stream)",
        out.len(),
        a[a.len() / 2],
        a[a.len() * 99 / 100],
        a.last().unwrap(),
        worst.0,
        played.underrun,
        played.inner_underrun
    );
    let (lost, dup) = content_holes(&played);
    eprintln!("content across route changes: {lost} frames lost, {dup} played twice or out of order");
    assert_eq!((lost, dup), (0, 0), "every written frame plays once, in order, across route changes");
    assert!(route_changes + reopens >= target);
    // one delay sample per period (rate / 20) over 1-3 s per run
    assert!(n > 30 * runs.len(), "{n}");
    assert_eq!(over, 0);
    // silence fill only after a backend's last frame (the gap of a route change), never inside;
    // but what the holder's own late ticks ran dry (its measured lateness, not the engine's)
    let late = holder_late(&holder);
    let rate = runs.iter().map(|r| r.1).max().unwrap_or(48000);
    eprintln!("silence inside a stream: {} frames; the holder: {} tick(s) past its allowance, the longest gap {:.3} ms", played.inner_underrun, late.over, late.max_gap_ms);
    assert!(silence_explained(played.inner_underrun, late, rate), "{} frames of silence inside a stream, {late:?}", played.inner_underrun);
    // the holder's tick never waited on anything (a driver, a file, the log):
    // a long one is what runs a backend dry, said here by its name
    let ran = holder.lines().filter_map(|l| l.split("a tick ran at most ").nth(1)).filter_map(|r| r.split_whitespace().next()?.parse::<f64>().ok()).fold(0.0, f64::max);
    eprintln!("the holder's longest tick {ran:.3} ms");
    assert!(ran < 2.0, "the holder's tick ran {ran} ms");
}

/// A delay call that starts inside the holder's timeline write (its seqlock
/// odd) waits the write out and tells the delay from the timeline after it.
/// The plugin used to give up after 64 retries (40 to 60 ns here), and told
/// the delay from its previous sample, a period old, whose driver point
/// stops at that sample's x_end: the frames played since were told again
/// (the random-switch run above, one sample in 1865: +1968 frames at 48 kHz,
/// the 2415 frames played since less the 447 that x_end lay ahead; here
/// 2002, 4402, 6802 ... in a row). The holder stops 300 us inside every other timeline
/// write here (YSE_HOLDER_FAULT=slow-publish), so one delay call in several
/// starts inside one; the plugin's close line (verbose) counts the naps its
/// reads took waiting (the path taken) and the delays told from an old
/// sample (none). Each sample is judged at its call's return, where the
/// plugin's clock is read after its copy.
#[test]
fn a_delay_read_inside_the_holders_timeline_write_waits_for_it() {
    let fakes = vec![Fake { name: "yfake_a", ppm: 30.0, fifo: 32 }, Fake { name: "yfake_b", ppm: -20.0, fifo: 16 }];
    let core = ["--pcm", "hdmi=yfake_a", "--pcm", "surround71=yfake_b", "--fifo-frames", "hdmi=32", "--fifo-frames", "surround71=16"];
    let Some(mut rig) = Rig::new("told_in_write", &fakes, &core).rt() else { return };
    rig.reap_core();
    rig.kill_holder();
    rig.start_holder_env(&[("YSE_HOLDER_FAULT", "slow-publish:300")]);
    rig.start_core();
    let (out, log) = rig.client_env(
        "c",
        &["--device", "yse", "--mode", "pcm", "--rate", "48000", "--channels", "6", "--format", "s32", "--seconds", "8"],
        &[("YSE_PLUGIN_VERBOSE", "1")],
    );
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(out.status.success(), "{stderr}");
    assert_eq!((log.negative, log.write_errors), (0, 0));
    rig.stop();
    let played = Played::new(&rig.output());
    let e = delay_errors_at_return(&played, &log, clamp_of(&log));
    let count = |what: &str| -> u64 {
        stderr.lines().filter_map(|l| l.split(what).nth(1)).filter_map(|r| r.split_whitespace().next()?.trim_end_matches(',').parse::<u64>().ok()).sum()
    };
    let (naps, fallbacks) = (count("timeline naps "), count("timeline fallbacks "));
    eprintln!(
        "told inside a timeline write: {} samples ({} longer than a frame: they waited), |error| max {:.3} frames, {} at or over one; the plugin's reads napped {naps} times, {fallbacks} delays from an old sample",
        e.n, e.wide, e.max_abs, e.over_one_frame
    );
    assert!(stderr.contains("yse: close:"), "the plugin's close line: {stderr}");
    assert_eq!(content_holes(&played), (0, 0));
    assert!(e.n > 60, "{}", e.n);
    assert_eq!(e.over_one_frame, 0, "{:?}", e.worst);
    assert_eq!(fallbacks, 0, "delays told from an old sample");
    assert!(naps > 0, "no read met a write: the path is not exercised");
}

/// The core reads the timeline in its real-time tick (the floor of a
/// landing, the generation's acknowledgement) and cannot wait out a write.
/// Its tick keeps the holder's phase: with the holder stopped 300 us inside
/// every timeline write (YSE_HOLDER_FAULT=slow-publish:300:1) the seqlock
/// read failed at all of 4896 ticks, so the generation was never
/// acknowledged (the player's open failed after 5 s: hw_params EIO) and the
/// landing finished on the floor alone at its 2 s bound (core.log DEFECT).
/// Through the timeline's latch (yse_shm.h) it reads the copy a write in
/// progress leaves whole, one publish older: the stream starts as with no
/// fault and every delay is exact.
#[test]
fn the_cores_tick_reads_the_timeline_through_a_write_stopped_at_its_phase() {
    let fakes = vec![Fake { name: "yfake_a", ppm: 30.0, fifo: 32 }, Fake { name: "yfake_b", ppm: -20.0, fifo: 16 }];
    let core = ["--pcm", "hdmi=yfake_a", "--pcm", "surround71=yfake_b", "--fifo-frames", "hdmi=32", "--fifo-frames", "surround71=16"];
    let Some(mut rig) = Rig::new("core_tl_in_write", &fakes, &core).rt() else { return };
    rig.reap_core();
    rig.kill_holder();
    rig.start_holder_env(&[("YSE_HOLDER_FAULT", "slow-publish:300:1")]);
    rig.start_core();
    let t0 = std::time::Instant::now();
    let (out, log) = rig.client("c", &["--device", "yse", "--mode", "pcm", "--rate", "48000", "--channels", "6", "--format", "s32", "--seconds", "4"]);
    let took = t0.elapsed().as_secs_f64();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    let core_log = rig.read("core.log");
    rig.stop();
    let played = Played::new(&rig.output());
    let e = delay_errors_at_return(&played, &log, clamp_of(&log));
    let floor: Vec<&str> = core_log.lines().filter(|l| l.contains("frames to the floor")).collect();
    eprintln!("the core at a stopped write: the client took {took:.2} s; {} samples, |error| max {:.3} frames, {} at or over one; {floor:?}", e.n, e.max_abs, e.over_one_frame);
    assert!(out.status.success(), "{stderr}");
    assert!(!stderr.contains("no acknowledgement"), "{stderr}");
    assert!(!core_log.contains("DEFECT"), "{core_log}");
    assert!(!floor.is_empty(), "the landing's floor was finished from a timeline: {core_log}");
    assert_eq!(content_holes(&played), (0, 0));
    assert!(e.n > 60, "{}", e.n);
    assert_eq!(e.over_one_frame, 0, "{:?}", e.worst);
}

/// re-reads a finished run (YSE_ANALYSE=1 cargo test ... analyse -- --ignored): the samples near one frame
#[test]
#[ignore]
fn analyse_the_last_run() {
    let dir = last_rig("continuity");
    let mut out = Vec::new();
    for f in ["yfake_a", "yfake_b"] {
        out.extend(Instance::load(&dir, f));
    }
    out.retain(|i| i.t_start > 0);
    out.sort_by_key(|i| i.t_start);
    let played = Played::new(&out);
    eprintln!("content holes (lost, back): {:?}", content_holes(&played));
    for i in &out {
        let d = i.data();
        let n = d.len() / i.fb;
        let last = (0..n).rev().find(|&k| content(&d[k * i.fb..(k + 1) * i.fb]).is_some()).unwrap_or(0) as u64;
        for u in i.under.iter().filter(|u| u.0 < last) {
            // what played just before: content or pads
            let before = (u.0.saturating_sub(4)..u.0).map(|k| content(&d[k as usize * i.fb..(k as usize + 1) * i.fb]).is_some()).collect::<Vec<_>>();
            eprintln!("inner underrun: {} inst {} rate {} at frame {} ({:.1} ms in) for {} frames, last content {last} of {n}; before: {before:?}", i.fake, i.inst, i.rate, u.0, u.0 as f64 * 1e3 / i.rate as f64, u.1);
        }
    }
    for n in 0.. {
        let path = dir.join(format!("c{n}.client"));
        let Ok(text) = std::fs::read_to_string(&path) else { break };
        let log = ClientLog::parse(&text);
        let rate = log.opens[0].0 as f64;
        for s in &log.samples {
            let Some(g) = played.global_of_after(s.seg, (s.written & 0xff_ffff) as u32, s.t1 as f64) else { continue };
            let mid = (s.t1 as f64 + s.t2 as f64) / 2.0;
            let r = g as f64 - played.driver_at(mid);
            let err = s.delay as f64 - r;
            if err.abs() >= 0.9 {
                // where the driver point was: which piece, how far into it
                let piece = played.inst.iter().rposition(|p| p.0 <= mid).unwrap_or(0);
                let since_ms = (mid - played.inst[piece].0) / 1e6;
                eprintln!(
                    "c{n} {rate} Hz: err {err:+.3} told {} ref {r:.3}; bracket {:.1} us = {:.3} frames; {since_ms:.1} ms into piece {piece}",
                    s.delay,
                    (s.t2 - s.t1) as f64 / 1e3,
                    (s.t2 - s.t1) as f64 * rate / 1e9
                );
                if err.abs() >= 50.0 {
                    let near: Vec<_> = played.pad_runs.iter().filter(|r| r.0 + 200_000 > g && r.0 < g + 1000).map(|r| (r.0 as i64 - g as i64, r.1, played.time_of(r.0).map(|t| (t - mid) / 1e6))).collect();
                    eprintln!("   pads near (offset from the frame, length, ms from the sample): {near:?}");
                }
                if err.abs() >= 1.0 && err.abs() < 50.0 {
                    for k in piece.saturating_sub(2)..(piece + 3).min(played.inst.len()) {
                        let p = played.inst[k];
                        eprintln!(
                            "   piece {k}: starts {:+.3} ms from the sample, global {} frames {} ends {:+.3} ms",
                            (p.0 - mid) / 1e6, p.1, p.2, (p.0 + p.2 as f64 * 1e9 / p.3 - mid) / 1e6
                        );
                    }
                    eprintln!("   frame played at global {g}, {:+.3} ms from the sample", (played.time_of(g).unwrap() - mid) / 1e6);
                }
            }
        }
    }
}

