// SPDX-License-Identifier: GPL-2.0-or-later
//! A log that stalls never stalls the output. stderr is the journal on the
//! box (a socket that blocks while journald is slow) and a file off it (page
//! cache writeback): the 50-run gate's first failure was the core's pump
//! blocked 12 ms in a log write, the output running into carrier pads the
//! holder could no longer cut, the told delay 195 frames short.

mod common;
use common::*;
use std::time::Duration;

fn fakes() -> Vec<Fake> {
    vec![Fake { name: "yfake_a", ppm: 0.0, fifo: 32 }, Fake { name: "yfake_b", ppm: 0.0, fifo: 16 }]
}
/// route changes every 40-120 ms: the core logs several lines in each stall
const CORE: &[&str] = &["--pcm", "hdmi=yfake_a", "--pcm", "surround71=yfake_b", "--fifo-frames", "hdmi=32", "--fifo-frames", "surround71=16", "--switch-every-ms", "40:120", "--seed", "3"];

fn tick_max_ms(log: &str, what: &str) -> f64 {
    log.lines()
        .filter_map(|l| l.split(what).nth(1))
        .filter_map(|r| r.split_whitespace().next()?.parse::<f64>().ok())
        .fold(0.0, f64::max)
}

/// a 6-channel stream across route changes, the given log stalling; then the
/// rig stopped and what played checked
fn check(rig: &mut Rig, st: StallingStderr, who: &str) -> u32 {
    let (out, log) = rig.client("c", &["--device", "yse", "--mode", "pcm", "--format", "s32", "--channels", "6", "--seconds", "4"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stalls = st.stalls.load(std::sync::atomic::Ordering::Relaxed);
    rig.stop();
    st.end();
    let played = Played::new(&rig.output());
    let e = delay_errors(&played, &log, clamp_of(&log));
    let (lost, dup) = content_holes(&played);
    eprintln!("{who}'s log stalling: {} samples, |error| max {:.3} frames, {} at or over one; content lost {lost} twice {dup}; silence inside {}", e.n, e.max_abs, e.over_one_frame, played.inner_underrun);
    assert!(e.n > 50);
    assert_eq!(e.over_one_frame, 0, "{:?}", e.worst);
    assert_eq!((lost, dup), (0, 0));
    assert_eq!(played.inner_underrun, 0);
    stalls
}

#[test]
fn a_core_whose_log_stalls_keeps_the_output_exact() {
    let Some(mut rig) = Rig::new("log_core", &fakes(), CORE).rt() else { return };
    rig.reap_core();
    let (st, err) = StallingStderr::new(&rig.dir.join("core.log"), Duration::from_millis(100), Duration::from_millis(30));
    rig.start_core_with(&[], err);
    let stalls = check(&mut rig, st, "the core");
    let core = rig.read("core.log");
    let late = tick_max_ms(&core, "tick lateness: max ");
    eprintln!("the core: {stalls} stalls of 30 ms; its longest late tick {late:.3} ms");
    assert!(stalls > 20, "{stalls}");
    assert!(core.contains("route change"), "the lines still reach the log");
    assert!(late < 4.0, "{late}");
}

#[test]
fn a_holder_whose_log_stalls_keeps_the_output_exact() {
    let Some(mut rig) = Rig::new("log_holder", &fakes(), CORE).rt() else { return };
    rig.reap_core();
    rig.kill_holder();
    let (st, err) = StallingStderr::new(&rig.dir.join("holder.log"), Duration::from_millis(100), Duration::from_millis(30));
    rig.start_holder_with(&[], err);
    rig.start_core();
    let stalls = check(&mut rig, st, "the holder");
    let holder = rig.read("holder.log");
    let ran = tick_max_ms(&holder, "a tick ran at most ");
    eprintln!("the holder: {stalls} stalls of 30 ms; its longest tick {ran:.3} ms");
    assert!(stalls > 20, "{stalls}");
    assert!(holder.contains("exit"), "the lines still reach the log, the last at exit");
    assert!(ran < 1.0, "{ran}");
}

/// `--log-file`: the holder and the core write the engine's own log file beside stderr (the
/// box's journal is overrun by the kernel's decoder messages within minutes), rotated to .1 at
/// its size: two files at most, every line whole, time-stamped, in each daemon's order, the
/// newest at the path, and every line of each daemon's stderr since the last rotation in it
#[test]
fn the_engine_writes_its_own_rotated_log_file() {
    let tag = "log_file";
    let dir = std::env::temp_dir().join(format!("yse-log-file-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("yse.log");
    let p = path.display().to_string();
    let max = "16384";
    let holder_args = format!("--log-file {p} --log-max-bytes {max}");
    let mut core: Vec<&str> = CORE.to_vec();
    core.extend_from_slice(&["--log-file", &p, "--log-max-bytes", max]);
    let Some(mut rig) = Rig::new_with_holder_env(tag, &fakes(), &core, &[("YSE_RIG_HOLDER_ARGS", &holder_args)]).rt() else { return };
    let (out, _log) = rig.client("c", &["--device", "yse", "--mode", "pcm", "--format", "s32", "--channels", "6", "--seconds", "6"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    rig.stop();
    let read = |p: &std::path::Path| std::fs::read_to_string(p).unwrap_or_default();
    let (now, old) = (read(&path), read(&dir.join("yse.log.1")));
    let files: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).filter(|n| !n.ends_with(".lock")).collect();
    eprintln!("{tag}: {files:?}, {} and {} bytes", now.len(), old.len());
    assert_eq!(files.len(), 2, "rotated once at least, two files kept: {files:?}");
    assert!(now.len() < 16384 + 1600 && old.len() < 16384 + 1600, "each under its size and a line");
    for l in old.lines().chain(now.lines()) {
        let (t, rest) = l.split_at(22.min(l.len()));
        assert!(t.as_bytes().get(15) == Some(&b'.') && (rest.starts_with(" core: ") || rest.starts_with(" holder: ")), "a line not time-stamped or torn: {l}");
    }
    // the newest lines of each daemon's stderr are the last of its lines in the file
    for (who, log) in [("core", rig.read("core.log")), ("holder", rig.read("holder.log"))] {
        let theirs: Vec<&str> = now.lines().filter(|l| l[22..].starts_with(&format!(" {who}: "))).map(|l| &l[23..]).collect();
        let tail: Vec<&str> = log.lines().filter(|l| l.starts_with(&format!("{who}: "))).collect();
        assert!(!theirs.is_empty(), "{who}: none of its lines in {p}");
        let k = theirs.len().min(20);
        assert_eq!(&theirs[theirs.len() - k..], &tail[tail.len() - k..], "{who}: its last lines, as on its stderr");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
