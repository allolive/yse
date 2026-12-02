// SPDX-License-Identifier: GPL-2.0-or-later
//! A writer blocked for room is woken as the consumer makes it: never later
//! than the room for one period (avail_min) plus the consumer's notify step
//! (half a period) and a tick. A missed wakeup (the consumer's eventfd and
//! the plugin's poll losing an edge) would show as a write that comes a
//! period or more late, then an xrun (on the rig once: 350 ms, at load 49).
mod common;
use common::*;

fn fakes() -> Vec<Fake> {
    vec![Fake { name: "yfake_a", ppm: 30.0, fifo: 32 }, Fake { name: "yfake_b", ppm: -20.0, fifo: 16 }]
}
const CORE: &[&str] = &["--pcm", "hdmi=yfake_a", "--pcm", "surround71=yfake_b", "--fifo-frames", "hdmi=32", "--fifo-frames", "surround71=16"];

#[test]
fn a_blocked_writer_is_woken_as_room_is_made() {
    let modes: Vec<&str> = std::env::var("YSE_WAKE_MODES").map(|v| v.split(',').map(|x| Box::leak(x.to_string().into_boxed_str()) as &str).collect()).unwrap_or(vec!["pcm", "dts", "eac3"]);
    for mode in modes {
        woken_as_room_is_made("wake", mode, &[]);
    }
}

/// The writer's own files are the rig's, not the engine's: what the player's
/// thread writes between the poll that found room and its write (the
/// plugin's trace flushes each poll's line there, the client's log its
/// lines) goes to tmpfs, as the box's /run/yse files do. On this host's ext4
/// one 100-byte append and flush at SCHED_RR 1 blocked 32 ms (2 voluntary
/// switches, no page fault) with builds writing; the suite once measured a
/// DTS write 142.9 ms after the poll, the core and the holder on time. Each
/// flush to a disk made 80 ms late (test/late_shim.c): the writer is woken
/// as without it
#[test]
fn a_writer_s_trace_never_waits_on_a_disk() {
    let shim = build_dir().join("late_shim.so").display().to_string();
    woken_as_room_is_made("wake_disk", "dts", &[("LD_PRELOAD", shim.as_str()), ("YSE_LATE_DISK_FLUSH_US", "80000")]);
}

fn woken_as_room_is_made(tag: &str, mode: &str, client_env: &[(&str, &str)]) {
    let dev = if mode == "pcm" { "yse" } else { "yse_hdmi" };
    // the writer's polls and the core's wakeups traced, for this test
    unsafe { std::env::set_var("YSE_RIG_TRACE", "1") };
    let Some(mut rig) = Rig::new(&format!("{tag}_{mode}"), &fakes(), CORE).rt() else { return };
    let (out, log) = rig.client_env("c", &["--device", dev, "--mode", mode, "--seconds", "8"], client_env);
    rig.stop();
    assert!(out.status.success(), "{mode}: {}", String::from_utf8_lossy(&out.stderr));
    let trace = rig.dir.join("c.plugin.trace");
    let (rate, _, _, period, _) = log.opens[0];
    let period_ms = period as f64 * 1e3 / rate as f64;
    // the client delays after every write: two delays apart is one write's wait
    let mut gaps: Vec<f64> = log.samples.windows(2).map(|w| (w[1].t1 - w[0].t2) as f64 / 1e6).collect();
    gaps.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let worst = *gaps.last().unwrap();
    let bound = period_ms * 1.5 + 4.0 + 4.0;
    eprintln!("{mode}: period {period_ms:.1} ms; waits for room: median {:.2} ms, p99 {:.2} ms, worst {worst:.2} ms (bound {bound:.1}); xruns {}", gaps[gaps.len() / 2], gaps[gaps.len() * 99 / 100], log.xruns.len());
    assert!(log.xruns.is_empty() && log.write_errors == 0, "{mode}: {:?}", log.xruns);
    // the rig traces the writer's polls and the core's wakeups
    let (on_core, on_client) = wakeup_sides(&trace, &rig.dir.join("notify.trace"));
    eprintln!("{mode}: while the writer waited: wakeups at most {on_core:.2} ms apart, a wakeup answered by its poll within {on_client:.3} ms");
    assert!(worst < bound, "{mode}: a write waited {worst:.2} ms for room (core side {on_core:.2} ms, writer side {on_client:.2} ms)");
    assert!(on_tmpfs(&trace) && on_tmpfs(&rig.dir.join("c.client")), "{mode}: the writer's trace and log are on a disk: {}", trace.display());
}

/// from the traces: while the writer waited for room (its last poll found
/// none), the longest the core went between two wakeups (it takes what the
/// output plays: about a burst), and the longest a wakeup it gave waited for
/// the writer's next poll (the writer's scheduling) (ms)
fn wakeup_sides(pt: &std::path::Path, ct: &std::path::Path) -> (f64, f64) {
    let polls: Vec<(u64, bool)> = std::fs::read_to_string(pt)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let w: Vec<&str> = l.split_whitespace().collect();
            (w.first() == Some(&"p")).then(|| (w[1].parse().unwrap(), w[15] == "1"))
        })
        .collect();
    let notes: Vec<u64> = std::fs::read_to_string(ct).unwrap_or_default().lines().filter_map(|l| l.strip_prefix("n ").and_then(|r| r.split_whitespace().next()).and_then(|x| x.parse().ok())).collect();
    let waiting = |t: u64| polls.iter().rev().find(|p| p.0 <= t).is_some_and(|p| !p.1);
    let (mut core, mut client) = (0f64, 0f64);
    for w in notes.windows(2) {
        if waiting(w[0]) {
            core = core.max((w[1] - w[0]) as f64 / 1e6);
        }
    }
    for &n in &notes {
        if waiting(n)
            && let Some(p) = polls.iter().find(|p| p.0 >= n)
        {
            client = client.max((p.0 - n) as f64 / 1e6);
        }
    }
    (core, client)
}
