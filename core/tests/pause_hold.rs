// SPDX-License-Identifier: GPL-2.0-or-later
//! A pause that holds (snd_pcm_pause on the engine's device): Kodi stops
//! writing and keeps its queue; the engine takes nothing more of the ring,
//! keeps what was written, holds the output under its carrier, and on the
//! resume plays on from the first frame it had not taken. Nothing is lost,
//! nothing plays twice, the delay while held stands where the pause left it,
//! no xrun is reported while held, a drop while held cuts what is held, and
//! the page's generation marks at the pause and the resume move nothing.
mod common;
use common::*;
use yse_core::iec;

fn fakes() -> Vec<Fake> {
    vec![Fake { name: "yfake_a", ppm: 30.0, fifo: 32 }, Fake { name: "yfake_b", ppm: -20.0, fifo: 16 }]
}
const CORE: &[&str] = &["--pcm", "hdmi=yfake_a", "--pcm", "surround71=yfake_b", "--fifo-frames", "hdmi=32", "--fifo-frames", "surround71=16"];

/// what the pipeline still held when the core stopped taking frames: the
/// engine's target (a core tick and its lateness, a holder tick and its
/// lateness: 2 + 4 + 1 + 4 ms) and the backend's FIFO; this plays out after
/// the pause
const TAIL_MS: f64 = 2.0 + 4.0 + 1.0 + 4.0 + 32.0 / 48.0;

/// (held at, resumed at, delays told while held, the PCM states while held)
fn hold_log(text: &str) -> (u64, u64, Vec<i64>, Vec<i32>, Vec<i32>) {
    let (mut at, mut back, mut d, mut st, mut errs) = (0, 0, Vec::new(), Vec::new(), Vec::new());
    for l in text.lines() {
        let w: Vec<&str> = l.split_whitespace().collect();
        match (w.first(), w.get(1)) {
            (Some(&"#"), Some(&"held")) => {
                at = w[3].parse().unwrap();
                errs.push(w[5].parse().unwrap());
            }
            (Some(&"#"), Some(&"resumed")) => {
                back = w[3].parse().unwrap();
                errs.push(w[5].parse().unwrap());
            }
            (Some(&"#"), Some(&"helddelay")) => {
                d.push(w[2].parse().unwrap());
                st.push(w[4].parse().unwrap());
            }
            _ => {}
        }
    }
    (at, back, d, st, errs)
}

/// the gap the hold left in the heard content: the time of the last content
/// frame before it and of the first after it (raw ns), where two runs of
/// consecutive content are more than 100 ms apart
fn heard_gap(p: &Played) -> (f64, f64) {
    for w in p.runs.windows(2) {
        let (Some(a), Some(b)) = (p.time_of(w[0].2 + w[0].3 - 1), p.time_of(w[1].2)) else { continue };
        if b - a > 100e6 {
            return (a, b);
        }
    }
    (0.0, 0.0)
}

#[test]
fn a_held_pcm_stream_loses_nothing_and_resumes_exact() {
    let Some(mut rig) = Rig::new("hold_pcm", &fakes(), CORE).rt() else { return };
    let (out, log) = rig.client("c", &["--device", "yse", "--mode", "pcm", "--seconds", "4", "--script", "2.0:hold:1000"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let text = rig.read("c.client");
    let stderr = rig.read("c.stderr");
    rig.stop();
    assert!(stderr.contains("can_pause 1"), "the engine's device can pause: {stderr}");
    let (at, back, d, st, errs) = hold_log(&text);
    assert!(errs.iter().all(|&e| e == 0), "snd_pcm_pause: {errs:?}");
    // the delay while held stands where the pause left it, and no xrun
    // (the state stays SND_PCM_STATE_PAUSED, 6) is reported while held
    eprintln!("held: {} delays {:?}..{:?}, states {:?}", d.len(), d.first(), d.last(), st.iter().collect::<std::collections::BTreeSet<_>>());
    assert!(d.len() > 100 && d.iter().all(|&x| x == d[0]), "{d:?}");
    assert!(st.iter().all(|&s| s == 6), "{st:?}");
    assert_eq!((log.write_errors, log.negative), (0, 0));
    let played = Played::new(&rig.output());
    // nothing lost, nothing twice: the content runs on across the hold
    let (lost, dup) = content_holes(&played);
    assert_eq!((lost, dup), (0, 0), "every written frame plays once, in order");
    // the sound stops within what the pipeline held, and comes back after the resume
    let (last, first) = heard_gap(&played);
    let tail = (last - at as f64) / 1e6;
    let back_ms = (first - back as f64) / 1e6;
    eprintln!("hold: the sound stopped {tail:.2} ms after the pause (bound {TAIL_MS:.2}), came back {back_ms:.2} ms after the resume");
    assert!(tail < TAIL_MS, "{tail}");
    // every delay told after the resume is when that frame is heard
    let after = ClientLog { samples: log.samples.iter().copied().filter(|s| s.t1 > back).collect(), opens: log.opens.clone(), ..Default::default() };
    let e = delay_errors(&played, &after, clamp_of(&log));
    eprintln!("after the resume: {} samples, |error| max {:.3} frames", e.n, e.max_abs);
    assert!(e.n > 20);
    assert_eq!(e.over_one_frame, 0, "{:?}", e.worst);
}

/// a seek while held (Kodi: snd_pcm_drop + prepare, then new content): what
/// was held never plays, what follows does
#[test]
fn a_drop_while_held_cuts_what_is_held() {
    let Some(mut rig) = Rig::new("hold_drop", &fakes(), CORE).rt() else { return };
    let (out, log) = rig.client("c", &["--device", "yse", "--mode", "pcm", "--seconds", "3", "--script", "1.5:holddrop:500"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    rig.stop();
    let ev_written = log.events.iter().find(|e| e.0 == "holddrop").map(|e| e.3).unwrap();
    let played = Played::new(&rig.output());
    let last0 = played.runs.iter().filter(|r| r.0 == 0).map(|r| r.1 as u64 + r.3).max().unwrap();
    let seg1: u64 = played.runs.iter().filter(|r| r.0 == 1).map(|r| r.3).sum();
    eprintln!("drop while held: {ev_written} frames written before it, {last0} of them played; {seg1} frames after it played");
    assert!(last0 < ev_written, "a held frame played after the drop");
    assert!(ev_written - last0 > 4800, "what the player had buffered was held and cut: {}", ev_written - last0);
    assert!(seg1 > 48000, "{seg1}");
    assert_eq!((log.write_errors, log.negative), (0, 0));
}

/// Kodi moves the page's generation at the pause and the resume (AMLCodec
/// SetSpeed): a LAND with nothing to move. H stays what it landed at, nothing
/// is inserted or dropped, and every delay after the resume is H late, exactly
#[test]
fn generation_marks_at_the_pause_and_the_resume_move_nothing() {
    let Some(mut rig) = Rig::new("hold_gen", &fakes(), CORE).rt() else { return };
    let page = rig.page.display().to_string();
    let (out, log) = rig.client(
        "c",
        &["--device", "yse", "--mode", "pcm", "--seconds", "5", "--page", &page, "--delta-ms", "12", "--settle-after", "0.3", "--script", "2.5:flush,4.0:gen,4.0:hold:600,4.0:gen"],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let core = rig.read("core.log");
    let text = rig.read("c.client");
    rig.stop();
    let (_, back, _, _, _) = hold_log(&text);
    let played = Played::new(&rig.output());
    // the seek lands H = 12 ms (576 frames inserted); the hold's marks add nothing
    let stats = core.lines().filter(|l| l.contains("stream 0:") && l.contains("Stats {")).last().unwrap_or("").to_string();
    eprintln!("after the hold: {stats}");
    assert!(stats.contains("inserted_frames: 576,") && stats.contains("dropped_frames: 0,"), "{stats}");
    let h = 12e-3 * 48000.0;
    let mut worst = 0f64;
    let mut n = 0;
    for s in log.samples.iter().filter(|s| s.seg == 1 && s.t1 > back) {
        let Some(g) = played.global_of_after(1, (s.written & 0xff_ffff) as u32, s.t1 as f64) else { continue };
        if (s.t2 - s.t1) as f64 * 48000.0 / 1e9 > 1.0 {
            continue;
        }
        let x = s.delay as f64 - (g as f64 - played.driver_at((s.t1 as f64 + s.t2 as f64) / 2.0)) + h;
        worst = worst.max(x.abs());
        n += 1;
    }
    eprintln!("after the resume: {n} samples, |told - true + H| max {worst:.3} frames");
    assert!(n > 10);
    assert!(worst < 1.0, "{worst}");
    let (lost, dup) = content_holes(&played);
    // the seek's cut is the only hole
    assert_eq!(dup, 0);
    let _ = lost;
}

/// E-AC-3 held: the carrier plays this session's pause bursts while held, and
/// the bursts the player wrote all play, once each, in order, across it
#[test]
fn a_held_bitstream_keeps_its_carrier_and_every_burst() {
    let Some(mut rig) = Rig::new("hold_eac3", &fakes(), CORE).rt() else { return };
    let (out, log) = rig.client("c", &["--device", "yse_hdmi", "--mode", "eac3", "--seconds", "3", "--script", "1.5:hold:800"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let text = rig.read("c.client");
    rig.stop();
    let (_, _, d, st, errs) = hold_log(&text);
    assert!(errs.iter().all(|&e| e == 0), "{errs:?}");
    assert!(!d.is_empty() && d.iter().all(|&x| x == d[0]) && st.iter().all(|&s| s == 6), "{d:?} {st:?}");
    let inst = rig.output();
    let mut data = Vec::new();
    for i in &inst {
        data.extend(i.data());
    }
    let s = iec::check_structure(&data, 4, 4);
    let b = check_bursts(&data, 4, &s);
    let holes = b.seqs.windows(2).filter(|w| w[1] != w[0] + 1).count();
    eprintln!(
        "held E-AC-3: {} data bursts ({} bad), {} pause bursts, holes {holes}, overlaps {} garbage {} gaps over {}",
        b.ok, b.bad_crc, s.pause_bursts, s.overlaps, s.garbage_bytes, s.gaps_over
    );
    assert_eq!(b.bad_crc, 0);
    assert_eq!(holes, 0, "every burst once, in order: {:?}", b.seqs);
    assert!(b.seqs.first() == Some(&0));
    // 0.8 s held: the carrier is pause bursts, 25 a second at least (E-AC-3: one per 32 ms block of four)
    assert!(s.pause_bursts > 20, "{}", s.pause_bursts);
    assert_eq!((s.overlaps, s.garbage_bytes), (0, 0));
    assert_eq!((log.write_errors, log.negative), (0, 0));
}

/// Kodi's stop or a device change while held: the PCM is closed paused, a
/// drop: what was held never plays, and the engine goes on (the next stream
/// plays)
#[test]
fn a_close_while_held_is_a_drop() {
    let Some(mut rig) = Rig::new("hold_close", &fakes(), CORE).rt() else { return };
    let (out, log) = rig.client("c", &["--device", "yse", "--mode", "pcm", "--seconds", "3", "--script", "1.5:holdclose:400"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let text = rig.read("c.client");
    assert!(text.contains("# closedheld") && text.contains("err 0"), "{text}");
    let written = log.events.iter().find(|e| e.0 == "holdclose").map(|e| e.3).unwrap();
    // a stream after it plays
    let (out2, _) = rig.client("c2", &["--device", "yse", "--mode", "pcm", "--seconds", "1", "--seg", "1"]);
    assert!(out2.status.success(), "{}", String::from_utf8_lossy(&out2.stderr));
    rig.stop();
    let played = Played::new(&rig.output());
    let last0 = played.runs.iter().filter(|r| r.0 == 0).map(|r| r.1 as u64 + r.3).max().unwrap();
    let next: u64 = played.runs.iter().filter(|r| r.0 == 1).map(|r| r.3).sum();
    eprintln!("close while held: {written} written, {last0} played; the next stream played {next}");
    assert!(last0 < written && written - last0 > 4800, "{last0} of {written}");
    assert!(next > 40000, "{next}");
}

/// On the box (build 19) a TrueHD seek through the hold left no sound and
/// every prepare unacknowledged. Kodi's seek: the page's generation and flush
/// marks, a write or two of zeros (the first makes a LAND at its wpos, which
/// waits until rd reaches it), the post-seek pause held before the core got
/// there, then the flush's drop + prepare. The LAND waited for a rd the hold
/// had stopped, and the drop and the new generation behind it were never
/// applied. Also a user pause held, then a seek while paused (a drop and a
/// prepare). TrueHD, E-AC-3 and PCM: the prepare is acknowledged and what
/// follows plays
#[test]
fn a_seek_through_the_hold_plays_on() {
    let cases: &[(&str, &str, &str)] = &[
        ("mat", "yse_hdmi", "1.2:gen,1.2:flush,1.2:pausez:20,1.2:holddrop:80"),
        ("eac3", "yse_hdmi", "1.2:gen,1.2:flush,1.2:pausez:20,1.2:holddrop:80"),
        ("pcm", "yse", "1.2:gen,1.2:flush,1.2:pausez:20,1.2:holddrop:80"),
        ("mat", "yse_hdmi", "1.2:gen,1.2:pausez:20,1.2:holddrop:800"),
        ("eac3", "yse_hdmi", "1.2:gen,1.2:pausez:20,1.2:holddrop:800"),
        ("pcm", "yse", "1.2:gen,1.2:pausez:20,1.2:holddrop:800"),
        ("mat", "yse_hdmi", "1.2:holddrop:800"),
        ("ac3", "yse_hdmi", "1.2:gen,1.2:flush,1.2:pausez:20,1.2:holddrop:80"),
        ("dtshd", "yse_hdmi", "1.2:gen,1.2:flush,1.2:pausez:20,1.2:holddrop:80"),
    ];
    for (k, &(mode, dev, script)) in cases.iter().enumerate() {
        let Some(mut rig) = Rig::new(&format!("hold_seek_{k}"), &fakes(), CORE).rt() else { return };
        let page = rig.page.display().to_string();
        let (out, log) = rig.client("c", &["--device", dev, "--mode", mode, "--seconds", "3", "--page", &page, "--script", script]);
        let err = String::from_utf8_lossy(&out.stderr).to_string();
        rig.stop();
        assert!(out.status.success(), "{mode} {script}: {err}");
        assert!(!err.contains("no acknowledgement"), "{mode} {script}: {err}");
        assert_eq!(log.write_errors, 0, "{mode} {script}");
        let inst = rig.output();
        let after = if mode == "pcm" {
            let p = Played::new(&inst);
            let last = p.runs.iter().map(|r| r.0).max().unwrap_or(0);
            p.runs.iter().filter(|r| r.0 == last && last > 0).map(|r| r.3).sum::<u64>() / 2400
        } else {
            let (fb, rep) = match mode {
                "mat" | "dtshd" => (16, if mode == "mat" { 4 } else { 3 }),
                "ac3" => (4, 3),
                _ => (4, 4),
            };
            let mut data = Vec::new();
            for i in &inst {
                data.extend(i.data());
            }
            let s = iec::check_structure(&data, fb, rep);
            let b = check_bursts(&data, fb, &s);
            assert_eq!(b.bad_crc, 0, "{mode}");
            b.seqs.windows(2).position(|w| w[1] != w[0] + 1).map(|p| b.seqs.len() - p - 1).unwrap_or(0) as u64
        };
        eprintln!("{mode} {script}: {after} units after the seek");
        assert!(after > 20, "{mode} {script}: {after}");
    }
}

/// a search over where the hold lands after Kodi's seek (YSE_HOLD_SEARCH=1):
/// zeros, pause bursts or nothing written between the flush mark and the
/// hold, the drop 0 to 150 ms after the hold, MAT
#[test]
#[ignore]
fn search_seek_while_held_timings() {
    let mut bad = Vec::new();
    for fill in ["", "1.2:pausez:20,", "1.2:pausez:60,", "1.2:pauseb:60,"] {
        for drop_ms in [0, 2, 5, 10, 20, 40, 80, 150] {
            let tag = format!("hold_search_{}_{drop_ms}", fill.len());
            let Some(mut rig) = Rig::new(&tag, &fakes(), CORE).rt() else { return };
            let page = rig.page.display().to_string();
            let script = format!("1.2:flush,{fill}1.2:holddrop:{drop_ms}");
            let (out, _log) = rig.client("c", &["--device", "yse_hdmi", "--mode", "mat", "--seconds", "2.5", "--page", &page, "--script", &script]);
            let err = String::from_utf8_lossy(&out.stderr).to_string();
            rig.stop();
            let ok = out.status.success() && !err.contains("no acknowledgement");
            eprintln!("{script}: {}", if ok { "ok" } else { "STUCK" });
            if !ok {
                bad.push(script);
            }
        }
    }
    assert!(bad.is_empty(), "{bad:?}");
}
