// SPDX-License-Identifier: GPL-2.0-or-later
//! Core death and hang: the holder keeps the output going,
//! the player never blocks or sees an error, a bitstream keeps its pause
//! carrier (no zeros), PCM comes back at its level, never faded in.
mod common;
use common::*;
use std::time::{Duration, Instant};
use yse_core::iec;

fn fakes() -> Vec<Fake> {
    vec![Fake { name: "yfake_a", ppm: 30.0, fifo: 32 }, Fake { name: "yfake_b", ppm: -20.0, fifo: 16 }]
}
const CORE: &[&str] = &["--pcm", "hdmi=yfake_a", "--pcm", "surround71=yfake_b", "--fifo-frames", "hdmi=32", "--fifo-frames", "surround71=16"];

/// play `secs`; at 1.5 s the core gets `sig`, at 3 s a new core starts
fn takeover(test: &str, args: &[&str], sig: i32, secs: f64) -> Option<(Rig, ClientLog)> {
    let mut rig = Rig::new(test, &fakes(), CORE).rt()?;
    let s = secs.to_string();
    let mut a: Vec<&str> = args.to_vec();
    a.extend(["--seconds", &s]);
    // the core that takes over, real-time before the stream starts
    let next = rig.core_gated("core2", &[]);
    let mut c = rig.client_spawn("c", &a);
    let t0 = Instant::now();
    std::thread::sleep(Duration::from_millis(1500));
    rig.signal_core(sig);
    std::thread::sleep(Duration::from_millis(1500));
    rig.reap_core();
    rig.release_core(next, "core2");
    let st = c.wait().unwrap();
    assert!(st.success(), "client: {}", rig.read("c.stderr"));
    assert!(t0.elapsed() < Duration::from_secs_f64(secs + 3.0));
    let log = rig.client_log("c");
    rig.stop();
    Some((rig, log))
}

/// the longest the client went between two delay samples (a write blocked that long)
fn longest_stall_ms(log: &ClientLog) -> f64 {
    log.samples.windows(2).map(|w| (w[1].t1 - w[0].t2) as f64 / 1e6).fold(0.0, f64::max)
}

fn bitstream(test: &str, mode: &str, fb: usize, rep: u64, sig: i32, kodi: iec::Kodi) {
    let Some((rig, log)) = takeover(test, &["--device", "yse_hdmi", "--mode", mode], sig, 5.0) else { return };
    let holder = rig.read("holder.log");
    assert!(holder.contains("core gone"), "{holder}");
    let inst = rig.output();
    let mut data = Vec::new();
    let mut inner = 0;
    for i in &inst {
        let d = i.data();
        let last = iec::check_structure(&d, fb, rep).data.last().map(|x| x.0).unwrap_or(0);
        inner += i.under.iter().filter(|u| u.0 < last).map(|u| u.1).sum::<u64>();
        data.extend(d);
    }
    let s = iec::check_structure(&data, fb, rep);
    let b = check_bursts(&data, fb, &s);
    let stall = longest_stall_ms(&log);
    eprintln!(
        "{test}: {} instance(s), {} data bursts ok, {} bad, {} pause bursts, overlaps {} garbage {} gaps over {}, silence fill inside {inner} frames, longest client stall {stall:.1} ms",
        inst.len(), b.ok, b.bad_crc, s.pause_bursts, s.overlaps, s.garbage_bytes, s.gaps_over
    );
    assert_eq!(inst.len(), 1, "one backend instance: the output never stopped");
    assert_eq!((s.overlaps, s.garbage_bytes, s.gaps_over), (0, 0, 0), "{s:?}");
    assert_eq!(inner, 0, "no zeros: the carrier held");
    assert_eq!(b.bad_crc, 0);
    // bursts in order; data again after the new core took the stream
    assert!(b.seqs.windows(2).all(|w| w[1] > w[0]));
    let last = *b.seqs.last().unwrap();
    assert!(last as f64 > 0.9 * (b.seqs.len() as f64), "data resumed after the takeover: {last}");
    assert_eq!((log.negative, log.write_errors), (0, 0));
    // the holder's pads are what Kodi writes: Pd 32, gap 0 or Kodi's own
    let chunk = iec::kodi_pause_chunk(kodi, 48000);
    let kodi_gap = u16::from_le_bytes([chunk[8], chunk[9]]);
    let mut odd = 0;
    for f in 0..data.len() / fb {
        let o = f * fb;
        if let Some(h) = iec::Header::parse(&data[o..])
            && h.data_type() == iec::T_PAUSE
            && o + 10 <= data.len()
        {
            let g = u16::from_le_bytes([data[o + 8], data[o + 9]]);
            if h.pd != 32 || (g != 0 && g != kodi_gap) {
                odd += 1;
            }
        }
    }
    assert_eq!(odd, 0, "pause bursts Kodi would not write");
}

#[test]
fn a_killed_core_leaves_an_ac3_carrier_with_no_zeros() {
    bitstream("kill_ac3", "ac3", 4, 3, libc::SIGKILL, iec::Kodi::Ac3);
}

#[test]
fn a_hung_core_is_replaced_and_mat_keeps_its_carrier() {
    bitstream("stop_mat", "mat", 16, 4, libc::SIGSTOP, iec::Kodi::TrueHd);
}

#[test]
fn pcm_comes_back_at_its_level() {
    let Some((rig, log)) = takeover("kill_pcm", &["--device", "yse", "--mode", "pcm", "--tone"], libc::SIGKILL, 6.0) else { return };
    let inst = rig.output();
    assert_eq!(inst.len(), 1);
    let d = inst[0].data();
    let lvl: Vec<i32> = d.as_chunks::<4>().0.iter().map(|f| i16::from_le_bytes([f[0], f[1]]) as i32).collect();
    // the tone, then the holder's silence, then the tone again at its level from its first frame
    let first = lvl.iter().position(|&v| v == 0x4000).expect("tone played");
    let gap = first + lvl[first..].iter().position(|&v| v == 0).expect("silence while the core was gone");
    let back = gap + lvl[gap..].iter().position(|&v| v != 0).expect("sound came back");
    let rate = 48000.0;
    eprintln!("pcm takeover: silence {:.1} ms, comes back at {:#x}, longest client stall {:.1} ms", (back - gap) as f64 / rate * 1e3, lvl[back], longest_stall_ms(&log));
    // never faded in: the user's volume is the level
    assert_eq!(lvl[back], 0x4000, "back at its level from its first frame");
    assert_eq!((log.negative, log.write_errors), (0, 0));
}

/// A core that dies inside its commit leaves the backend's
/// sequence odd. The holder takes the stream only once that core has exited,
/// repairs the sequence, keeps the AC-3 carrier, and the next core takes over.
#[test]
fn a_core_killed_inside_its_commit_is_taken_over() {
    let Some(mut rig) = Rig::new("die_in_commit", &fakes(), CORE).rt() else { return };
    // the two cores that follow, real-time before the stream starts
    let faulty = rig.core_gated("core2", &[("YSE_CORE_FAULT", "die-in-commit:20")]);
    let last = rig.core_gated("core3", &[]);
    let mut c = rig.client_spawn("c", &["--device", "yse_hdmi", "--mode", "ac3", "--seconds", "6"]);
    std::thread::sleep(Duration::from_millis(1000));
    // the healthy core goes; one that dies inside its 20th commit (AC-3 commits
    // once a burst, 31 a second: about 0.6 s) takes over
    rig.signal_core(libc::SIGKILL);
    std::thread::sleep(Duration::from_millis(300));
    rig.reap_core();
    rig.release_core(faulty, "core2");
    let t0 = Instant::now();
    let mut k = rig.core.take().unwrap();
    let st = loop {
        if let Some(st) = k.try_wait().unwrap() {
            break st;
        }
        if t0.elapsed() > Duration::from_secs(3) {
            let _ = k.kill();
            let _ = k.wait();
            panic!("the faulty core did not die inside a commit within 3 s");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(st.code(), Some(3), "the faulty core died inside a commit");
    std::thread::sleep(Duration::from_millis(500));
    rig.release_core(last, "core3");
    let st = c.wait().unwrap();
    assert!(st.success(), "client: {}", rig.read("c.stderr"));
    let log = rig.client_log("c");
    rig.stop();
    let holder = rig.read("holder.log");
    assert!(holder.matches("core gone").count() >= 2, "{holder}");
    let inst = rig.output();
    assert_eq!(inst.len(), 1, "one backend instance: the output never stopped");
    let d = inst[0].data();
    let s = iec::check_structure(&d, 4, 3);
    let b = check_bursts(&d, 4, &s);
    let last = s.data.last().map(|x| x.0).unwrap_or(0);
    let inner: u64 = inst[0].under.iter().filter(|u| u.0 < last).map(|u| u.1).sum();
    eprintln!("die in commit: {} data bursts ok, {} pause bursts, silence fill inside {inner} frames", b.ok, s.pause_bursts);
    assert_eq!((s.overlaps, s.garbage_bytes, s.gaps_over), (0, 0, 0), "{s:?}");
    assert_eq!(inner, 0, "the carrier held through both takeovers");
    assert_eq!(b.bad_crc, 0);
    let lastseq = *b.seqs.last().unwrap();
    assert!(lastseq as f64 > 0.9 * (b.seqs.len() as f64), "data resumed after the takeovers");
    assert_eq!((log.negative, log.write_errors), (0, 0));
}

/// A core preempted inside its commit for longer than the
/// DMA fill is covered by the holder's pads (from the last consistent view),
/// not by silence fill; the core is not taken for dead (under the hang time)
#[test]
fn a_core_stalled_inside_its_commit_is_padded_not_silence_filled() {
    let Some(mut rig) = Rig::new("stall_in_commit", &fakes(), CORE).rt() else { return };
    rig.reap_core();
    rig.start_core_env(&[("YSE_CORE_FAULT", "stall-in-commit:30:40")]);
    let mut c = rig.client_spawn("c", &["--device", "yse_hdmi", "--mode", "ac3", "--seconds", "3"]);
    let st = c.wait().unwrap();
    assert!(st.success(), "client: {}", rig.read("c.stderr"));
    let log = rig.client_log("c");
    rig.stop();
    let holder = rig.read("holder.log");
    assert!(!holder.contains("core gone (no beat)"), "a 40 ms stall is no hang: {holder}");
    // the stall happened: the core's tick ran late by it
    let core = rig.read("core.log");
    let late = core.lines().filter_map(|l| l.strip_prefix("core: tick lateness: max ")).filter_map(|l| l.split(' ').next()?.parse::<f64>().ok()).fold(0.0, f64::max);
    assert!(late >= 39.0, "the stall did not happen: {late} ms");
    let inst = rig.output();
    assert_eq!(inst.len(), 1);
    let d = inst[0].data();
    let s = iec::check_structure(&d, 4, 3);
    let last = s.data.last().map(|x| x.0).unwrap_or(0);
    let inner: u64 = inst[0].under.iter().filter(|u| u.0 < last).map(|u| u.1).sum();
    eprintln!("stall in commit: silence fill inside {inner} frames, {} pause bursts", s.pause_bursts);
    assert_eq!(inner, 0, "padded, never silence fill");
    assert_eq!((s.overlaps, s.garbage_bytes, s.gaps_over), (0, 0, 0), "{s:?}");
    assert_eq!((log.negative, log.write_errors), (0, 0));
}

/// The holder dies mid-stream. A blocking write waiting for
/// room returns an error instead of waiting for a pointer that never moves:
/// the first error comes within a second of the death; the player's
/// recovery then fails too (Kodi reopens the device; this client, which
/// counts its seconds in frames written, gives up after 100 writes in a row
/// that took nothing, and must end by itself, well inside its limit)
#[test]
fn a_dead_holder_ends_blocking_writes_with_an_error() {
    let Some(mut rig) = Rig::new("holder_dies", &fakes(), CORE).rt() else { return };
    let mut c = rig.client_spawn("c", &["--device", "yse", "--mode", "pcm", "--seconds", "3"]);
    std::thread::sleep(Duration::from_millis(1500));
    rig.reap_core();
    // the client says each failed write on stderr (its log is read only
    // once it is complete: a line being written is not a line)
    let errors_before = rig.read("c.stderr").matches("writei").count();
    let t_kill = Instant::now();
    rig.kill_holder();
    let (mut first, mut ended) = (None, None);
    while t_kill.elapsed() < Duration::from_secs(10) {
        if first.is_none() && rig.read("c.stderr").matches("writei").count() > errors_before {
            first = Some(t_kill.elapsed());
        }
        if let Some(st) = c.try_wait().unwrap() {
            ended = Some((t_kill.elapsed(), st));
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let stderr = rig.read("c.stderr");
    eprintln!("holder died: first write error after {first:?}, the client ended after {:?} ({} bytes of stderr)", ended.as_ref().map(|e| e.0), stderr.len());
    let first = first.unwrap_or_else(|| panic!("no write error after the holder died: {stderr}"));
    assert!(first < Duration::from_secs(1), "{first:?}");
    let (t, st) = ended.unwrap_or_else(|| panic!("the client did not end by itself within 10 s: {stderr}"));
    assert_eq!(st.code(), Some(4), "it gave up: {stderr}");
    assert!(t < Duration::from_secs(5), "{t:?}");
    assert!(stderr.len() < 64 * 1024, "the errors are said once, not for ever");
    rig.stop();
}

/// Whatever the engine does wrong, a player never waits for ever: on the box
/// (29d) a stream nothing read held Kodi's sink in poll until Kodi restarted.
/// The holder and the core stopped (SIGSTOP: nothing reads, nothing signals,
/// the socket stays up): within the bound the player's write returns an
/// error it recovers from, and the defect is said; the engine back (SIGCONT),
/// the player goes on
#[test]
fn a_player_whose_stream_nothing_reads_is_never_left_waiting() {
    let Some(mut rig) = Rig::new("stall_bound", &fakes(), CORE).rt() else { return };
    // the bound is off unless the config asks for it (stall_bound): this device asks
    let mut c = rig.client_spawn("c", &["--device", "yse_bounded", "--mode", "pcm", "--seconds", "8"]);
    std::thread::sleep(Duration::from_millis(1500));
    let pids: Vec<i32> = [rig.holder.as_ref(), rig.core.as_ref()].into_iter().flatten().map(|p| p.id() as i32).collect();
    let t_stop = std::time::Instant::now();
    for &p in &pids {
        unsafe { libc::kill(p, libc::SIGSTOP) };
    }
    // the bound (2 s) and a write's own wait after it
    std::thread::sleep(Duration::from_millis(3500));
    let during = rig.read("c.stderr");
    for &p in &pids {
        unsafe { libc::kill(p, libc::SIGCONT) };
    }
    let waited = t_stop.elapsed();
    let _ = c.wait();
    let text = rig.read("c.client");
    rig.stop();
    eprintln!("stall bound: while the engine was stopped the client said: {}", during.lines().filter(|l| l.contains("DEFECT") || l.contains("recovering")).collect::<Vec<_>>().join(" | "));
    assert!(during.contains("DEFECT: the engine took nothing"), "the stall said as a defect within {:.1} s: {during}", waited.as_secs_f64());
    assert!(during.contains("recovering"), "the player's write returned with an error to recover from: {during}");
    // an xrun (EPIPE), which snd_pcm_recover takes, not -EIO, which it does not
    assert!(during.contains("Broken pipe") && !during.contains("Input/output error"), "the stall comes to the player as an xrun: {during}");
    // after the engine is back, the player writes again
    let last = text.lines().rfind(|l| l.starts_with("d ")).and_then(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok()).unwrap_or(0);
    assert!(last > 0, "{text}");
}
