// SPDX-License-Identifier: GPL-2.0-or-later
//! The plugin's stall bound (plugin/pcm_yse.c `engine_stalled`, on by default): a running
//! stream with frames waiting that the engine takes nothing of for longer than the core's own
//! nets is a defect, said as one and reported to the player as an xrun it recovers from. It
//! counts only while the core says it waits on nothing (`yse_stream.core_waits` 0): a wait the
//! core makes on purpose is not a stall. The bound fired on the box at every film start and
//! seek with nothing in it to tell those apart (build 30d: a DEFECT 2.1 to 2.2 s in, an xrun,
//! the sound 2 s late), so it was off, and a stream the core never read had no bound.
mod common;
use common::*;
use std::time::{Duration, Instant};

fn fakes() -> Vec<Fake> {
    vec![Fake { name: "yfake_a", ppm: 30.0, fifo: 32 }, Fake { name: "yfake_b", ppm: -20.0, fifo: 16 }]
}
const CORE: &[&str] = &["--pcm", "hdmi=yfake_a", "--pcm", "surround71=yfake_b", "--fifo-frames", "hdmi=32", "--fifo-frames", "surround71=16"];

/// what the plugin says when the bound fires
const FIRED: &str = "DEFECT: the engine took nothing";

fn wait_for(rig: &Rig, file: &str, what: &str, secs: u64) {
    let t0 = Instant::now();
    while !rig.read(file).contains(what) {
        assert!(t0.elapsed() < Duration::from_secs(secs), "no '{what}' in {file}:\n{}", rig.read(file));
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// the player with a script on the default device (the bound on), the page written; (its
/// stderr, its log, the core's log)
fn run(tag: &str, mode: &str, secs: &str, script: &str, extra: &[&str]) -> Option<(String, ClientLog, String)> {
    let mut rig = Rig::new(tag, &fakes(), CORE).rt()?;
    let page = rig.page.display().to_string();
    let start = rig.start_file().display().to_string();
    // a bitstream through the device with its IEC958 arguments (Kodi's passthrough device)
    let dev = if mode == "pcm" { "yse" } else { "yse_hdmi" };
    let mut args = vec!["--device", dev, "--mode", mode, "--seconds", secs, "--page", &page, "--settle-after", "0.3", "--start-file", &start, "--script", script];
    args.extend_from_slice(extra);
    let (out, log) = rig.client("c", &args);
    let core = rig.read("core.log");
    rig.stop();
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(out.status.success(), "{tag}: {err}");
    Some((err, log, core))
}

/// Kodi's start (and its seek's restart), on the box: it fills the device's ring and starts
/// the PCM, then waits for its picture (caching, the wait for sync) with its clock stopped,
/// the sink writing what it has as room comes; the clock starts 2.5 s later, past the
/// bound. The clock stopped before it ever ran (a start) or after (a seek's caching, the soft
/// hold), PCM and a bitstream: no DEFECT, no xrun from the bound, nothing the player wrote
/// refused
#[test]
fn a_prefill_with_the_clock_starting_late_is_never_bounded() {
    for (tag, mode, script) in [
        ("stall_start_pcm", "pcm", "0:stopw:2500"),
        ("stall_start_eac3", "eac3", "0:stopw:2500"),
        ("stall_caching_pcm", "pcm", "1:stopw:2500"),
        ("stall_caching_eac3", "eac3", "1:stopw:2500"),
    ] {
        let Some((err, log, core)) = run(tag, mode, "6", script, &[]) else { return };
        eprintln!("{tag}: xruns {:?}, write errors {}", log.xruns, log.write_errors);
        assert!(!err.contains(FIRED), "{tag}: the bound fired: {err}");
        assert_eq!(log.write_errors, 0, "{tag}: {err}");
        assert!(!core.contains("DEFECT"), "{tag}: {core}");
    }
}

/// A pause (the clock's stop, Kodi's snd_pcm_pause 140 ms later, 2.5 s held), a seek while
/// paused, and a timed un-pause, each held past the bound: no false fire
#[test]
fn pauses_and_seeks_held_past_the_bound_are_never_bounded() {
    for (tag, mode, script) in [
        ("stall_pause_pcm", "pcm", "1.5:stop:2500"),
        ("stall_pause_eac3", "eac3", "1.5:stop:2500"),
        ("stall_seek_pcm", "pcm", "1.5:stopdrop:2500"),
        ("stall_seek_eac3", "eac3", "1.5:stopdrop:2500"),
        ("stall_timed_pcm", "pcm", "1.5:stopt:2500"),
    ] {
        let Some((err, log, core)) = run(tag, mode, "3", script, &["--late-ms", "140"]) else { return };
        eprintln!("{tag}: xruns {:?}, write errors {}", log.xruns, log.write_errors);
        assert!(!err.contains(FIRED), "{tag}: the bound fired: {err}");
        assert_eq!(log.write_errors, 0, "{tag}: {err}");
        assert!(!core.contains("DEFECT"), "{tag}: {core}");
    }
}

/// A wait the core makes on purpose, longer than the bound: Virtual Sound On under a bitstream
/// (its renderer decodes it; no make-before-break for a bitstream), the renderer 4 s from its
/// first read to saying when it plays (the box: 3.0 s). The stream is held until then
/// (`core_waits`: the renderer's latency), the player's frames told played taken at that pace
/// and dropped, as the landing would: its write never waits as long as the bound (it waited the
/// whole hold before, 4.07 s on the rig, the player here taking no underrun, its stop threshold
/// past its buffer). No DEFECT, no xrun
#[test]
fn a_renderer_latency_measured_past_the_bound_is_not_a_stall() {
    let Some(mut rig) = Rig::new("stall_render_latency", &fakes(), CORE).rt() else { return };
    // the stand-in made real-time before the player starts, let go once the player plays
    let mut stub = rig.stub_spawn_gated("r", &["--lead-ms", "20", "--declared-ms", "100", "--codecs", "0x1bc", "--map-after-ms", "4000"]);
    let mut c = rig.client_spawn("c", &["--device", "yse_hdmi", "--mode", "eac3", "--seconds", "8", "--no-stop-threshold"]);
    std::thread::sleep(Duration::from_millis(1000));
    rig.go("r");
    wait_for(&rig, "core.log", "its latency measured", 10);
    let _ = c.wait();
    let _ = stub.kill();
    let _ = stub.wait();
    let err = rig.read("c.stderr");
    let core = rig.read("core.log");
    rig.stop();
    let log = rig.client_log("c");
    eprintln!("renderer latency: {}", core.lines().filter(|l| l.contains("renderer")).collect::<Vec<_>>().join("\n"));
    // the hold reached, and outlasting the bound (plugin/pcm_yse.c stall_ns: the core's 2 s net
    // for a cut, and the holder's hang bound, half the ring less a period); the player's write
    // never waiting that long: the longest time between two of its delay reads, one after each
    // write
    assert!(core.contains("to the renderer") && core.contains("its latency measured"), "{core}");
    let (rate, _, _, period, buffer) = log.opens[0];
    let bound = 2e9 + (buffer - period) as f64 * 1e9 / rate as f64 / 2.0;
    let held = core.lines().filter(|l| l.contains("its latency measured: content")).find_map(|l| l.split("; held ").nth(1)?.split(" ms").next()?.parse::<f64>().ok()).unwrap_or(0.0) * 1e6;
    let waits = write_waits(&log);
    let gap = waits.iter().copied().fold(0.0, f64::max) * 1e6;
    // (the client's E-AC-3 writes: one burst, 6144 frames)
    // and the old backend's play-out once, at the switch to the renderer
    let play_out: f64 = core.lines().find_map(|l| l.split("plays out ").nth(1)?.split(" ms").next()?.parse().ok()).unwrap_or(0.0);
    let most = (write_wait_bound_ms(&log, 6144) + play_out) * 1e6;
    eprintln!("renderer latency: held {:.1} ms, the player's write waited {:.1} ms at most ({:.1} ms by the hold's mechanics and the switch), the bound {:.1} ms", held / 1e6, gap / 1e6, most / 1e6, bound / 1e6);
    assert!(held > bound, "the hold did not outlast the bound: {:.1} ms", held / 1e6);
    assert!(gap < most, "the player's write waited {:.1} ms in the hold, past {:.1} ms", gap / 1e6, most / 1e6);
    assert!(!err.contains(FIRED), "the bound fired on the core's wait: {err}");
    assert!(log.xruns.is_empty(), "{:?}: {err}", log.xruns);
}

/// Whatever the engine does wrong, a player never waits for ever: on the box (29d) a stream
/// nothing read held Kodi's sink in poll until Kodi restarted. The holder and the core stopped
/// (SIGSTOP: nothing reads, nothing signals, the socket stays up, the core's waits 0 as it
/// plays): within the bound the player's write returns an error it recovers from, and the
/// defect is said; the engine back (SIGCONT), the player goes on
#[test]
fn a_player_whose_stream_nothing_reads_is_never_left_waiting() {
    let Some(mut rig) = Rig::new("stall_bound", &fakes(), CORE).rt() else { return };
    let mut c = rig.client_spawn("c", &["--device", "yse", "--mode", "pcm", "--seconds", "8"]);
    std::thread::sleep(Duration::from_millis(1500));
    let pids: Vec<i32> = [rig.holder.as_ref(), rig.core.as_ref()].into_iter().flatten().map(|p| p.id() as i32).collect();
    let t_stop = Instant::now();
    for &p in &pids {
        unsafe { libc::kill(p, libc::SIGSTOP) };
    }
    // the bound and a write's own wait after it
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
    assert!(during.contains(FIRED), "the stall said as a defect within {:.1} s: {during}", waited.as_secs_f64());
    assert!(during.contains("recovering"), "the player's write returned with an error to recover from: {during}");
    // an xrun (EPIPE), which snd_pcm_recover takes, not -EIO, which it does not
    assert!(during.contains("Broken pipe") && !during.contains("Input/output error"), "the stall comes to the player as an xrun: {during}");
    // after the engine is back, the player writes again
    let last = text.lines().rfind(|l| l.starts_with("d ")).and_then(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok()).unwrap_or(0);
    assert!(last > 0, "{text}");
}

/// A core that says it waits on purpose (`core_waits`) and never takes the word back
/// (`YSE_CORE_FAULT=hold-unbounded`: its renderer-latency hold's own bounds off, a renderer that
/// never says when it plays): the plugin counts its stall bound from the longest the core waits
/// on purpose (YSE_CORE_WAIT_MOST_NS, 6 s), so the player's write returns an xrun it recovers
/// from, said as the defect. On the box (12-09) such a word held Kodi's write 22 to 113 s
#[test]
fn a_core_wait_on_purpose_past_its_longest_is_bounded() {
    let Some(mut rig) = Rig::new("stall_wait_unbounded", &fakes(), CORE).rt() else { return };
    rig.reap_core();
    rig.start_core_env(&[("YSE_CORE_FAULT", "hold-unbounded")]);
    let mut stub = rig.stub_spawn_gated("r", &["--lead-ms", "20", "--declared-ms", "100", "--codecs", "0x1bc", "--map-after-ms", "60000"]);
    let mut c = rig.client_spawn("c", &["--device", "yse_hdmi", "--mode", "eac3", "--seconds", "12", "--no-stop-threshold"]);
    std::thread::sleep(Duration::from_millis(1000));
    rig.go("r");
    wait_for(&rig, "core.log", "to the renderer", 5);
    let t_on = Instant::now();
    let t0 = Instant::now();
    while !rig.read("c.stderr").contains(FIRED) && t0.elapsed() < Duration::from_secs(12) {
        std::thread::sleep(Duration::from_millis(20));
    }
    let fired_after = t_on.elapsed().as_secs_f64();
    let _ = c.wait();
    let _ = stub.kill();
    let _ = stub.wait();
    let err = rig.read("c.stderr");
    rig.stop();
    eprintln!("wait unbounded: the bound fired {fired_after:.2} s after the On: {}", err.lines().filter(|l| l.contains("DEFECT") || l.contains("recover")).collect::<Vec<_>>().join(" | "));
    assert!(err.contains("the core saying it waits past the longest it waits"), "{err}");
    // the core's longest wait (6 s), the plugin's net past it (2 s and half the ring less a period), the rig's slack
    assert!(fired_after < 9.0, "the player waited {fired_after:.2} s");
    assert!(fired_after > 6.0, "the bound fired inside the core's wait on purpose: {fired_after:.2} s");
}
