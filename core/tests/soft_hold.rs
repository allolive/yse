// SPDX-License-Identifier: GPL-2.0-or-later
//! The soft hold: Kodi stops its clock (the page's SetSpeed publish, speed 0)
//! and its snd_pcm_pause reaches the device up to three periods later, the
//! sink writing what it had queued meanwhile. The output stops at the clock's
//! stop (within a tick, PCM; at the end of the burst on air, a bitstream),
//! the player's pointer moves on at the real-time rate with what it writes
//! kept unheard, and at the clock's restart the held frames play first at
//! the place on the clock they had: nothing is lost, nothing plays twice,
//! and the content stands where it stood on the clock before the stop.
//! While held the told delay is what the frame the player writes next takes
//! on the player's clock to be heard, so its sync sees no lead.
mod common;
use common::hold::*;
use common::*;
use yse_core::iec;

fn fakes() -> Vec<Fake> {
    vec![Fake { name: "yfake_a", ppm: 30.0, fifo: 32 }, Fake { name: "yfake_b", ppm: -20.0, fifo: 16 }]
}
const CORE: &[&str] = &["--pcm", "hdmi=yfake_a", "--pcm", "surround71=yfake_b", "--fifo-frames", "hdmi=32", "--fifo-frames", "surround71=16"];

/// a bitstream: every data burst heard (its start, its content time from its
/// sequence), CRC checked, and whether they ran in order with none missing
fn iec_heard(rig: &Rig, fb: usize, rep: u64, slot: u64, rate: f64, log: &ClientLog) -> (Vec<(f64, f64)>, u64, u64, Vec<Told>) {
    let mut heard = Vec::new();
    let mut seqs = Vec::new();
    let mut bad = 0;
    for i in &rig.output() {
        let d = i.data();
        let s = iec::check_structure(&d, fb, rep);
        let b = check_bursts(&d, fb, &s);
        bad += b.bad_crc;
        let mut k = 0;
        for (off, h) in &s.data {
            let a = *off as usize * fb + 8;
            let len = h.payload_bytes();
            if a + len > d.len() || len < 8 {
                continue;
            }
            let seq = b.seqs.get(k).copied();
            k += 1;
            let Some(seq) = seq else { continue };
            heard.push((i.time_of(*off), seq as f64 * slot as f64 / rate));
            seqs.push(seq);
        }
    }
    let holes = seqs.windows(2).filter(|w| w[1] != w[0] + 1).count() as u64;
    // the frame written next is in the burst of that sequence
    let mut told = Vec::new();
    for s in &log.samples {
        if (s.t2 - s.t1) as f64 * rate / 1e9 > 1.0 {
            continue;
        }
        let t = (s.t1 as f64 + s.t2 as f64) / 2.0;
        let seq = s.written / slot;
        let frac = (s.written % slot) as f64 / rate * 1e9;
        if let Some(&(th, _)) = heard.iter().zip(&seqs).find(|(x, q)| **q as u64 == seq && x.0 >= s.t1 as f64 - 1e9).map(|(x, _)| x) {
            told.push((t, th + frac, s.delay, 0.0));
        }
    }
    (heard, bad, holes, told)
}

fn run_stop(tag: &str, mode: &str, dev: &str, script: &str, extra: &[&str]) -> Option<(Rig, ClientLog, String)> {
    let mut rig = Rig::new(tag, &fakes(), CORE).rt()?;
    let page = rig.page.display().to_string();
    let secs = if script.contains("stopw") { "6" } else { "3" };
    let start = rig.start_file().display().to_string();
    let mut args = vec!["--device", dev, "--mode", mode, "--seconds", secs, "--page", &page, "--settle-after", "0.3", "--script", script, "--start-file", &start];
    args.extend_from_slice(extra);
    let (out, log) = rig.client("c", &args);
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    let text = rig.read("c.client");
    rig.stop();
    assert!(out.status.success(), "{tag}: {err}");
    assert_eq!((log.write_errors, log.negative), (0, 0), "{tag}");
    Some((rig, log, text))
}

/// The timed start, un-pause (as Kodi asks for it): the player asks on the page,
/// the engine releases its hold with nothing played again and answers when the
/// player's clock is to read its stop (at_ns): the instant the first held frame
/// plays. The clock restarts so. Every frame plays once, in order, the sound
/// going on from the sample the pause stopped at; the content stands where it
/// stood on the clock before the stop, and the sound had stopped at the stop
/// (Olivier, 12-07: an ordinary un-pause replays no lead-in)
#[test]
fn an_unpause_with_the_timed_start_goes_on_from_the_paused_sample_where_the_clock_wants_it() {
    let tag = "tstart_pcm";
    let Some((rig, log, text)) = run_stop(tag, "pcm", "yse", "1.5:stopt:600", &["--late-ms", "140"]) else { return };
    let core = rig.read("core.log");
    let (seq, at, n, ms) = timed_log(&text).unwrap_or_else(|| panic!("{tag}: no timed start: {text}"));
    assert_eq!(seq, 1);
    assert!(core.contains("timed start 1"), "{core}");
    let played = Played::new(&rig.output());
    let (lost, dup) = content_holes(&played);
    let clock = Clock::from_log(&text);
    let (heard, told) = pcm_heard(&played, &log, 0);
    let h = assess(&heard, &clock, &told, 48000.0);
    eprintln!("{tag}: lead-in {n} frames ({ms} ms), at_ns {at:.0}; lost {lost}, twice {dup}; {h:?}");
    assert_eq!((n, ms), (0, 0), "{tag}: nothing replayed");
    assert_eq!((lost, dup), (0, 0), "{tag}: every frame once");
    let back: Vec<u64> = played.runs.windows(2).filter(|w| w[0].0 == w[1].0 && (w[1].1 as u64) < w[0].1 as u64 + w[0].3).map(|w| w[0].1 as u64 + w[0].3 - w[1].1 as u64).collect();
    assert!(back.is_empty(), "{tag}: the content went back {back:?}");
    assert!(h.moved_ms.abs() < 0.5, "{tag}: the content moved {:.3} ms on the clock", h.moved_ms);
    // the sound stopped at the stop, and came back at at_ns, where the clock
    // reads its stop
    let t_stop = clock.stops[0].0;
    let tail = heard.iter().filter(|x| x.0 < at - 5e6).map(|x| x.0).fold(f64::MIN, f64::max);
    let back = heard.iter().filter(|x| x.0 > t_stop + 50e6).map(|x| x.0).fold(f64::MAX, f64::min);
    eprintln!("{tag}: sound until {:.2} ms after the stop, back {:+.2} ms from at_ns", (tail - t_stop) / 1e6, (back - at) / 1e6);
    assert!((tail - t_stop) / 1e6 < TAIL_MS, "{tag}: the sound went on {:.2} ms after the stop", (tail - t_stop) / 1e6);
    assert!(((back - at) / 1e6).abs() < TAIL_MS, "{tag}: the sound came back {:+.2} ms from at_ns", (back - at) / 1e6);
}

/// The timed start's anchor on the display's grid: Kodi puts its clock's
/// stop on at_ns, and the display draws on its refresh grid; at_ns off it by
/// r moved the picture's phase by r (on 29d +14 to -18 ms). at_ns is the stop
/// instant plus whole refreshes (here a 41.708 ms display); nothing replayed
#[test]
fn a_timed_unpause_lands_the_clock_on_the_display_grid() {
    // the engine's own grid (page proto 2: none given), then the player's (proto 3)
    for (tag, given) in [("tstart_grid", "0"), ("tstart_grid_given", "1")] {
    let Some((rig, _log, text)) = run_stop(tag, "pcm", "yse", "1.5:stopt:600", &["--late-ms", "140", "--refresh-ms", "41.708", "--start-grid", given]) else { return };
    let (_, at, n, ms) = timed_log(&text).unwrap_or_else(|| panic!("{tag}: no timed start: {text}"));
    let stop: f64 = text.lines().find_map(|l| l.strip_prefix("# clockstop ").and_then(|v| v.trim().parse().ok())).unwrap();
    let p = 41.708e6;
    let r = (at - stop) % p;
    let off = r.min(p - r) / 1e6;
    eprintln!("{tag}: at_ns {:.3} ms after the stop: {:.3} refreshes, off the grid {off:.3} ms; lead-in {n} frames ({ms} ms)", (at - stop) / 1e6, (at - stop) / p);
    assert!(off < 0.1, "{tag}: at_ns {off:.3} ms off the display's grid");
    assert_eq!(n, 0, "{tag}: nothing replayed");
    let _ = rig;
    }
}

/// The timed start on a bitstream: the un-pause goes on from the first held
/// burst, whole, nothing played again (no jump back), the content on the clock
#[test]
fn an_unpause_with_the_timed_start_goes_on_from_the_held_burst() {
    for (mode, fb, rep, slot, every, at) in [("mat", 16usize, 4u64, 3840u64, 8u64, 16u32), ("mat", 16, 4, 3840, 8, 30000), ("eac3", 4, 4, 6144, 1, 16)] {
        let tag = format!("tstart_{mode}_{at}");
        let ev = every.to_string();
        let at_s = at.to_string();
        let Some((rig, log, text)) = run_stop(&tag, mode, "yse_hdmi", "1.5:stopt:600", &["--late-ms", "140", "--truehd-sync-every", &ev, "--truehd-sync-at", &at_s]) else { return };
        let (seq, at, n, ms) = timed_log(&text).unwrap_or_else(|| panic!("{tag}: no timed start: {text}"));
        let clock = Clock::from_log(&text);
        let (heard, bad, holes, told) = iec_heard(&rig, fb, rep, slot, 192000.0, &log);
        let h = assess(&heard, &clock, &told, 192000.0);
        let seqs: Vec<u64> = heard.iter().map(|x| (x.1 * 192000.0 / slot as f64).round() as u64).collect();
        let jumps: Vec<(u64, u64)> = seqs.windows(2).filter(|w| w[1] != w[0] + 1).map(|w| (w[0], w[1])).collect();
        eprintln!("{tag}: timed start {seq}: lead-in {n} frames ({ms} ms), at {at:.0}; bad {bad}, holes {holes}, jumps {jumps:?}; moved {:.3} ms", h.moved_ms);
        assert_eq!(bad, 0, "{tag}");
        assert_eq!((n, ms), (0, 0), "{tag}: nothing replayed");
        assert!(jumps.is_empty(), "{tag}: {jumps:?}");
        assert!(h.moved_ms.abs() < 0.5, "{tag}: the content moved {:.3} ms on the clock", h.moved_ms);
    }
}

/// Kodi's user pause (and its caching pause, the same path): the clock stops,
/// 140 ms (60 ms) of the sink's queue are written, then snd_pcm_pause; held
/// 600 ms; the clock restarts and snd_pcm_pause(0) follows 3 ms later
#[test]
fn a_pause_after_the_clock_stop_stops_the_sound_there_pcm() {
    for (tag, late) in [("soft_pcm_140", "140"), ("soft_pcm_caching_60", "60")] {
        let Some((rig, log, text)) = run_stop(tag, "pcm", "yse", "1.5:stop:600", &["--late-ms", late]) else { return };
        let core = rig.read("core.log");
        let (_, _, errs) = pause_log(&text);
        assert!(errs.iter().all(|&e| e == 0), "{errs:?}");
        let played = Played::new(&rig.output());
        assert_eq!(content_holes(&played), (0, 0), "{tag}: every frame once, in order");
        let clock = Clock::from_log(&text);
        let (heard, told) = pcm_heard(&played, &log, 0);
        let h = assess(&heard, &clock, &told, 48000.0);
        eprintln!("{tag}: {h:?}");
        assert!(core.contains("held at the clock's stop"), "{core}");
        assert!(h.tail_ms < TAIL_MS, "{tag}: the sound went on {:.2} ms after the stop", h.tail_ms);
        assert!(h.moved_ms.abs() < 0.5, "{tag}: the content moved {:.3} ms on the clock", h.moved_ms);
        let pad = hold_pad(&rig.read("holder.log"));
        assert!(h.told_while_stopped_ok(pad, 2.0), "{tag}: told while stopped off by {:.1} to {:.1} frames (the pad {pad:.1})", h.held_told_lo, h.held_told_hi);
        let after = ClientLog { samples: log.samples.iter().copied().filter(|s| s.t1 as f64 > clock.stops[0].1 + 50e6).collect(), opens: log.opens.clone(), ..Default::default() };
        let e = delay_errors(&played, &after, clamp_of(&log));
        assert!(e.n > 20 && e.over_one_frame == 0, "{tag}: after the restart {:?}", e.worst);
    }
}

#[test]
fn a_pause_after_the_clock_stop_stops_the_sound_there_bitstream() {
    // (mode, fb, pause rep, slot, rate)
    for (mode, fb, rep, slot) in [("mat", 16usize, 4u64, 3840u64), ("eac3", 4, 4, 6144)] {
        let tag = format!("soft_{mode}");
        let Some((rig, log, text)) = run_stop(&tag, mode, "yse_hdmi", "1.5:stop:600", &["--late-ms", "140"]) else { return };
        let core = rig.read("core.log");
        let (_, _, errs) = pause_log(&text);
        assert!(errs.iter().all(|&e| e == 0), "{errs:?}");
        let clock = Clock::from_log(&text);
        let (heard, bad, holes, told) = iec_heard(&rig, fb, rep, slot, 192000.0, &log);
        let h = assess(&heard, &clock, &told, 192000.0);
        eprintln!("{tag}: {h:?}; bad {bad} holes {holes}");
        assert!(core.contains("held at the clock's stop"), "{core}");
        assert_eq!((bad, holes), (0, 0), "{tag}: every burst once, in order");
        // the burst on air when the stop is seen plays to its end
        let burst_ms = slot as f64 / 192.0;
        assert!(h.tail_ms < TAIL_MS + burst_ms, "{tag}: the sound went on {:.2} ms after the stop", h.tail_ms);
        assert!(h.moved_ms.abs() < 0.5, "{tag}: the content moved {:.3} ms on the clock", h.moved_ms);
        let pad = hold_pad(&rig.read("holder.log"));
        assert!(h.told_while_stopped_ok(pad, 8.0), "{tag}: told while stopped off by {:.1} to {:.1} frames (the pad {pad:.1})", h.held_told_lo, h.held_told_hi);
    }
}

/// a seek while paused: drop + prepare and the flush mark while held, nothing
/// written until the restart: what was held never plays, what follows does,
/// and its delays are exact
#[test]
fn a_seek_while_soft_held_cuts_what_is_held() {
    let Some((rig, log, text)) = run_stop("soft_seek", "pcm", "yse", "1.5:stopdrop:600", &["--late-ms", "140"]) else { return };
    let played = Played::new(&rig.output());
    let clock = Clock::from_log(&text);
    let (t_stop, t_restart) = clock.stops[0];
    let late0 = played.runs.iter().filter(|r| r.0 == 0).filter_map(|r| played.time_of(r.2 + r.3 - 1)).fold(f64::MIN, f64::max);
    let seg1: u64 = played.runs.iter().filter(|r| r.0 == 1).map(|r| r.3).sum();
    eprintln!("seek while soft-held: seg 0 last heard {:.2} ms after the stop; {seg1} frames after the seek", (late0 - t_stop) / 1e6);
    assert!(late0 - t_stop < TAIL_MS * 1e6, "a held frame played after the seek");
    assert!(seg1 > 48000, "{seg1}");
    let after = ClientLog { samples: log.samples.iter().copied().filter(|s| s.seg == 1 && s.t1 as f64 > t_restart + 50e6).collect(), opens: log.opens.clone(), ..Default::default() };
    let e = delay_errors(&played, &after, clamp_of(&log));
    assert!(e.n > 20 && e.over_one_frame == 0, "after the seek {:?}", e.worst);
    // the restart is the SetSpeed publish's own instant, not one taken back
    // across the seek's clock jump (the box: releases 203 to 320 ms late)
    let core = rig.read("core.log");
    let holder = rig.read("holder.log");
    let seen: f64 = core.lines().find_map(|l| l.split("clock restarted at ").nth(1)).and_then(|r| r.split_whitespace().next()).unwrap().parse().unwrap();
    eprintln!("the engine's restart {:.3} ms off the client's", (seen - t_restart) / 1e6);
    assert!((seen - t_restart).abs() < 1e6, "{seen} {t_restart}");
    // after the seek's cut the hold is told with the engine's pipeline
    // target (new content: no place on the clock to keep), so its release
    // lands where it was told, under load too
    let late: f64 = holder.lines().find_map(|l| l.split("released ").nth(1).and_then(|r| r.strip_suffix(" ms late for the clock's restart"))).map_or(0.0, |x| x.parse().unwrap());
    eprintln!("the release landed {late:.2} ms past the place it was told with");
    assert_eq!(late, 0.0, "{holder}");
}

/// Kodi's stop while soft-held: the PCM closes paused; what was held never
/// plays and the next stream plays
#[test]
fn a_stop_while_soft_held_cuts_what_is_held() {
    let Some(mut rig) = Rig::new("soft_close", &fakes(), CORE).rt() else { return };
    let page = rig.page.display().to_string();
    let (out, _log) = rig.client("c", &["--device", "yse", "--mode", "pcm", "--seconds", "3", "--page", &page, "--script", "1.5:stopclose:400", "--late-ms", "140"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let text = rig.read("c.client");
    let clock_stop: f64 = text.lines().find(|l| l.starts_with("# clockstop")).unwrap().split_whitespace().nth(2).unwrap().parse().unwrap();
    let (out2, _) = rig.client("c2", &["--device", "yse", "--mode", "pcm", "--seconds", "1", "--seg", "1", "--page", &page]);
    assert!(out2.status.success(), "{}", String::from_utf8_lossy(&out2.stderr));
    let core = rig.read("core.log");
    rig.stop();
    let played = Played::new(&rig.output());
    let late0 = played.runs.iter().filter(|r| r.0 == 0).filter_map(|r| played.time_of(r.2 + r.3 - 1)).fold(f64::MIN, f64::max);
    let next: u64 = played.runs.iter().filter(|r| r.0 == 1).map(|r| r.3).sum();
    eprintln!("stop while soft-held: seg 0 last heard {:.2} ms after the stop; the next stream played {next}", (late0 - clock_stop) / 1e6);
    assert!(core.contains("closed soft-held") || core.contains("released"), "{core}");
    assert!(late0 - clock_stop < TAIL_MS * 1e6, "a held frame played after the stop");
    assert!(next > 40000, "{next}");
}

/// the clock stopped and no pause comes, the sink writing Kodi's silence (its
/// pause bursts, TrueHD) longer than the core ring holds: the silence past it
/// is dropped (counted), no burst is lost, and the told delay stays exact
#[test]
fn a_soft_hold_overflowing_with_silence_drops_only_the_silence() {
    let Some((rig, log, text)) = run_stop("soft_over_sil", "mat", "yse_hdmi", "1.0:stopz:4000", &[]) else { return };
    let core = rig.read("core.log");
    let clock = Clock::from_log(&text);
    let (heard, bad, holes, _) = iec_heard(&rig, 16, 4, 3840, 192000.0, &log);
    let stats = core.lines().rfind(|l| l.contains("stream 0") && l.contains("dropped_frames")).unwrap_or("").to_string();
    eprintln!("overflow with silence: {} bursts heard, bad {bad} holes {holes}; {stats}", heard.len());
    assert!(!core.contains("SOFT HOLD OVERFLOW"), "{core}");
    assert_eq!((bad, holes), (0, 0));
    assert!(!stats.contains("dropped_frames: 0,"), "the silence past the ring was dropped: {stats}");
    // the pointer kept the real-time pace: the player wrote what 4 s take, and
    // its ring
    let silence: f64 = text.lines().find(|l| l.starts_with("# clockstart")).and_then(|l| l.split_whitespace().nth(4)).unwrap().parse().unwrap();
    let stopped = (clock.stops[0].1 - clock.stops[0].0) / 1e9;
    eprintln!("silence written {silence} frames in {stopped:.3} s: {:.3} x real time", silence / (stopped * 192000.0));
    assert!(silence < (stopped * 192000.0 + 38400.0) * 1.02, "the pointer ran ahead of the real-time rate");
}

/// the clock stopped and no pause comes, the sink writing content longer than
/// the core ring holds: it is said loudly, the hold ends and plays from the
/// hold point, nothing is dropped and the player's writes never stop
#[test]
fn a_soft_hold_overflowing_with_content_ends_the_hold_and_drops_nothing() {
    let Some((rig, log, text)) = run_stop("soft_over_real", "mat", "yse_hdmi", "1.0:stopw:4000", &[]) else { return };
    // the pointer kept the real-time pace throughout, the overflow included
    let clock = Clock::from_log(&text);
    let (a, b) = clock.stops[0];
    let w_at = |t: f64| log.samples.iter().filter(|s| (s.t1 as f64) <= t).map(|s| s.written).max().unwrap_or(0) as f64;
    let wrote = w_at(b) - w_at(a);
    eprintln!("content written while stopped: {wrote} frames in {:.3} s: {:.3} x real time", (b - a) / 1e9, wrote / ((b - a) / 1e9 * 192000.0));
    assert!(wrote < ((b - a) / 1e9 * 192000.0 + 38400.0) * 1.02, "the pointer ran ahead of the real-time rate");
    let core = rig.read("core.log");
    let (heard, bad, holes, _) = iec_heard(&rig, 16, 4, 3840, 192000.0, &log);
    eprintln!("overflow with content: {} bursts heard, bad {bad} holes {holes}", heard.len());
    assert!(core.contains("SOFT HOLD OVERFLOW"), "{core}");
    assert_eq!((bad, holes), (0, 0), "nothing dropped");
    // the pointer never stood: the longest wait between two writes stays a few periods
    let mut worst = 0u64;
    for w in log.samples.windows(2) {
        worst = worst.max(w[1].t1.saturating_sub(w[0].t2));
    }
    eprintln!("longest wait between two delays: {:.1} ms", worst as f64 / 1e6);
    assert!(worst < 200_000_000, "{worst}");
}

/// the release's landing over many pauses (YSE_SOFT_RUNS, default 20), PCM
/// with the pause 140 ms after the stop: how far each first held frame
/// lands from the place the hold told (the holder's own figure, frames),
/// how late past the told lead a release came, and the content's place on
/// the clock after the restart against before the stop
#[test]
#[ignore]
fn release_landing_over_many_pauses() {
    let runs: usize = std::env::var("YSE_SOFT_RUNS").ok().and_then(|v| v.parse().ok()).unwrap_or(20);
    let (mut placed, mut late, mut moved) = (Vec::new(), Vec::new(), Vec::new());
    for k in 0..runs {
        let Some((rig, log, text)) = run_stop(&format!("soft_many_{k}"), "pcm", "yse", "1.0:stop:300", &["--late-ms", "140"]) else { return };
        let holder = rig.read("holder.log");
        for l in holder.lines() {
            if let Some(r) = l.split("frames placed)").next().and_then(|x| x.rsplit('(').next())
                && l.contains("released at the clock's restart")
            {
                placed.push(r.trim().parse::<f64>().unwrap());
            }
            if let Some(x) = l.split("released ").nth(1).and_then(|r| r.strip_suffix(" ms late for the clock's restart")) {
                late.push(x.parse::<f64>().unwrap());
            }
        }
        let played = Played::new(&rig.output());
        let clock = Clock::from_log(&text);
        let (heard, told) = pcm_heard(&played, &log, 0);
        moved.push(assess(&heard, &clock, &told, 48000.0).moved_ms);
    }
    let stat = |v: &[f64]| {
        let mut a = v.to_vec();
        a.sort_by(|x, y| x.partial_cmp(y).unwrap());
        if a.is_empty() { (0.0, 0.0, 0.0) } else { (a[0], a[a.len() / 2], a[a.len() - 1]) }
    };
    eprintln!("{runs} pauses: placed (frames from the told place) min/med/max {:?}; late releases {} {:?}; content moved (ms) min/med/max {:?}", stat(&placed), late.len(), late, stat(&moved));
    assert!(placed.iter().all(|p| p.abs() < 1.0), "{placed:?}");
    assert!(late.is_empty(), "{late:?}");
}

/// a lead longer than the DMA buffer (here the pipeline target after a seek's
/// cut, with the core allowed 20 ms of lateness: 26 ms against the 16 ms
/// buffer; on the box a bitstream's burst does the same) is placed over the
/// next ticks: the held frames land where the hold told, not at the buffer's
/// end (on the box 13 to 14 ms early)
#[test]
fn a_lead_longer_than_the_dma_buffer_lands_as_told() {
    let core: Vec<&str> = CORE.iter().copied().chain(["--core-late-us", "20000"]).collect();
    let Some(mut rig) = Rig::new("soft_long_lead", &fakes(), &core).rt() else { return };
    let page = rig.page.display().to_string();
    let (out, _log) = rig.client("c", &["--device", "yse", "--mode", "pcm", "--seconds", "3", "--page", &page, "--script", "1.5:stopdrop:600", "--late-ms", "140"]);
    let holder = rig.read("holder.log");
    rig.stop();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let placed: Vec<f64> = holder
        .lines()
        .filter(|l| l.contains("released at the clock's restart"))
        .filter_map(|l| l.split(" frames placed)").next().and_then(|x| x.rsplit('(').next()).and_then(|x| x.trim().parse().ok()))
        .collect();
    eprintln!("long lead: placed {placed:?} frames from the told place; {}", holder.lines().filter(|l| l.contains("released at")).collect::<Vec<_>>().join(" | "));
    assert!(!placed.is_empty() && placed.iter().all(|p| p.abs() < 1.0), "{holder}");
    assert!(!holder.contains("late for the clock's restart"), "{holder}");
}

/// Virtual Sound with a renderer that does not pause (its HELLO without
/// YSE_RFLAG_PAUSES): the renderer's own output stream carries what was
/// landed already and is never soft-held by itself (on the box the
/// renderer's output was held at a seek's clock stop); the renderer route's
/// pause hold (vs_pause.rs) is made only with a renderer that pauses
#[test]
fn the_renderers_own_output_is_never_soft_held() {
    let Some(mut rig) = Rig::new("soft_vs", &fakes(), CORE).rt() else { return };
    let page = rig.page.display().to_string();
    let mut r1 = rig.stub_spawn("r1", &["--lead-ms", "10", "--declared-ms", "20", "--no-pause"]);
    let t0 = std::time::Instant::now();
    while !rig.read("core.log").contains("renderer attached") {
        assert!(t0.elapsed() < std::time::Duration::from_secs(5), "no renderer");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let (out, _log) = rig.client("c", &["--device", "yse", "--mode", "pcm", "--format", "s32", "--seconds", "3", "--page", &page, "--script", "1.5:stop:400", "--late-ms", "140"]);
    let _ = r1.kill();
    let _ = r1.wait();
    let core = rig.read("core.log");
    rig.stop();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(core.contains("clock stopped"), "the stop was seen: {core}");
    let held: Vec<&str> = core.lines().filter(|l| l.contains("held at the clock's stop")).collect();
    eprintln!("Virtual Sound on, a clock stop: {held:?}");
    assert!(held.is_empty(), "{held:?}");
    assert!(core.contains("the renderer does not pause"), "{core}");
}

/// Kodi's pause 3 ms after its clock's stop (little of its queue written
/// after it: the hold keeps the DMA tail and that, under the pause's carrier
/// level) and its snd_pcm_pause(0) 6 ms after the restart: released, the
/// stream is still paused while its held frames play. It is resuming, not
/// pausing (the holder's `resuming`): its frames follow the held ones with
/// no gap and the content keeps its place on the clock. (The pause's carrier
/// behind the held frames, which the renderer's output met on the renderer
/// route, vs_pause.rs, did not show here before the fix either: Kodi's own
/// queue comes in after its resume and the pads past its promise are cut
/// then. This guards the direct route's side of the change.)
#[test]
fn a_short_hold_resumed_after_its_release_plays_on_without_a_gap() {
    let tag = "soft_short_resume";
    let Some((rig, log, text)) = run_stop(tag, "pcm", "yse", "1.5:stop:600", &["--late-ms", "3", "--resume-gap-ms", "6"]) else { return };
    let holder = rig.read("holder.log");
    let played = Played::new(&rig.output());
    let clock = Clock::from_log(&text);
    let (heard, told) = pcm_heard(&played, &log, 0);
    let h = assess(&heard, &clock, &told, 48000.0);
    let held: f64 = holder.lines().find_map(|l| l.split("held at the clock's stop: ").nth(1).and_then(|r| r.split(' ').next()).and_then(|x| x.parse().ok())).unwrap_or(0.0);
    eprintln!("{tag}: {held} frames held; {h:?}; holes {:?}", content_holes(&played));
    assert_eq!(content_holes(&played), (0, 0), "{tag}");
    assert!(held < 576.0, "{tag}: the hold keeps less than the pause's carrier level ({held})");
    assert!(h.moved_ms.abs() < 0.5, "{tag}: the content moved {:.3} ms on the clock", h.moved_ms);
}

/// A client's time is its own, not the rig's: what its start waited for rtkit's burst limit
/// (one run's `.rt`, the failed rig's: 6.5 s of its 8.1) is read back to take off.
#[test]
fn a_clients_wait_for_rtkit_is_read_off_its_log() {
    let log = "rig: real-time 1 through rtkit (rtkit's burst limit waited out: 6.5 s)\nrig: real-time 1 through rtkit\n";
    assert_eq!(common::rt_waited_in(log), 6.5);
    assert_eq!(common::rt_waited_in("rig: real-time 1 through rtkit\n"), 0.0);
    assert_eq!(common::rt_waited_in("rig: real-time 1 through rtkit (rtkit's burst limit waited out: 1.0 s)\nrig: real-time 1 through rtkit (rtkit's burst limit waited out: 2.5 s)\n"), 3.5);
}

/// On the box (29d), after an E-AC-3 seek while paused that Kodi restarted
/// with the timed start, then a stop: every later stream's prepare went
/// unacknowledged (5 s, Kodi's sink failed to open) for 30 minutes. The
/// same sequence here, then a new stream of each format: each plays
#[test]
fn a_timed_restart_after_a_seek_while_paused_leaves_the_next_streams_whole() {
    for (mode, dev) in [("eac3", "yse_hdmi"), ("mat", "yse_hdmi"), ("pcm", "yse")] {
        let tag = format!("tstart_after_{mode}");
        let Some(mut rig) = Rig::new(&tag, &fakes(), CORE).rt() else { return };
        let page = rig.page.display().to_string();
        let start = rig.start_file().display().to_string();
        let (out, _) = rig.client("c1", &["--device", dev, "--mode", mode, "--seconds", "3", "--page", &page, "--settle-after", "0.3", "--late-ms", "140", "--start-file", &start, "--script", "1.2:stopdropt:600"]);
        assert!(out.status.success(), "{tag}: first stream: {}", String::from_utf8_lossy(&out.stderr));
        for (k, m2) in ["eac3", "mat", "pcm"].iter().enumerate() {
            let d2 = if *m2 == "pcm" { "yse" } else { "yse_hdmi" };
            let t0 = std::time::Instant::now();
            let c = format!("c{}", k + 2);
            let (out, log) = rig.client(&c, &["--device", d2, "--mode", m2, "--seconds", "1.5", "--page", &page, "--start-file", &start]);
            let err = String::from_utf8_lossy(&out.stderr).to_string();
            // the client's own time: less what its start waited for rtkit's burst limit (the
            // rig's, before the client may open anything; 6.5 s of one such run's 8.1)
            let (all, rt) = (t0.elapsed().as_secs_f64(), rig.rt_waited(&c));
            eprintln!("{tag}: then {m2}: {all:.1} s ({rt:.1} of it waiting for rtkit), {} samples, errors {}", log.samples.len(), log.write_errors);
            assert!(out.status.success() && !err.contains("no acknowledgement"), "{tag}: then {m2}: {err}\n{}", rig.read("core.log"));
            assert!(all - rt < 4.0, "{tag}: then {m2} took {:.1} s ({rt:.1} of it waiting for rtkit)", all - rt);
        }
        rig.stop();
    }
}

/// A pause whose restart the core learns only from the page, after one late wake of the core
/// earlier in the run (`YSE_CORE_FAULT=stall-in-commit`: a 2 ms stall, the core's worst lateness
/// then about 2 ms, which sizes the hold's pad, `hold_margin`). The release places the first held
/// frame where the clock puts it, the pad no part of it: the content keeps its place on the
/// clock, the delay told while stopped long by the pad at most, exact after the restart.
/// Before, placed with the whole pad: the content moved later by it at every such restart (the
/// rig under load 0.5 to 3.7 ms; the box's worst latenesses, core 1.74 ms and holder 2.97 ms,
/// several ms at each)
#[test]
fn a_restart_after_a_late_wake_keeps_the_content_on_the_clock() {
    let tag = "soft_late_wake";
    let Some(mut rig) = Rig::new(tag, &fakes(), CORE).rt() else { return };
    rig.reap_core();
    rig.start_core_env(&[("YSE_CORE_FAULT", "stall-in-commit:400:2")]);
    let page = rig.page.display().to_string();
    let start = rig.start_file().display().to_string();
    let (out, log) = rig.client("c", &["--device", "yse", "--mode", "pcm", "--seconds", "3", "--page", &page, "--settle-after", "0.3", "--script", "1.5:stop:600", "--start-file", &start, "--late-ms", "140"]);
    let text = rig.read("c.client");
    rig.stop();
    assert!(out.status.success(), "{tag}");
    let holder = rig.read("holder.log");
    let pad = hold_pad(&holder);
    let played = Played::new(&rig.output());
    assert_eq!(content_holes(&played), (0, 0), "{tag}: every frame once, in order");
    let clock = Clock::from_log(&text);
    let (heard, told) = pcm_heard(&played, &log, 0);
    let h = assess(&heard, &clock, &told, 48000.0);
    eprintln!("{tag}: the pad {pad:.1} frames; {h:?}; {}", holder.lines().filter(|l| l.contains("released at") || l.contains("late for")).collect::<Vec<_>>().join(" | "));
    assert!(pad > 48.0, "{tag}: the late wake did not grow the pad ({pad:.1} frames)\n{holder}");
    assert!(h.moved_ms.abs() < 0.5, "{tag}: the content moved {:.3} ms on the clock", h.moved_ms);
    assert!(h.told_while_stopped_ok(pad, 2.0), "{tag}: told while stopped off by {:.1} to {:.1} frames (the pad {pad:.1})", h.held_told_lo, h.held_told_hi);
    let after = ClientLog { samples: log.samples.iter().copied().filter(|s| s.t1 as f64 > clock.stops[0].1 + 50e6).collect(), opens: log.opens.clone(), ..Default::default() };
    let e = delay_errors(&played, &after, clamp_of(&log));
    assert!(e.n > 20 && e.over_one_frame == 0, "{tag}: after the restart {:?}", e.worst);
}
