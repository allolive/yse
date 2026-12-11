// SPDX-License-Identifier: GPL-2.0-or-later
//! The holder's tick is the holder's (--tick-us), said in the session (yse_shm.h
//! `holder_tick_ns`): the core sizes from it what lands within one holder tick, its pipeline
//! target and the promise a carrier keeps (YSE_PROMISE_FRAMES, `shm::promise_frames`). The
//! core assumed 1 ms: a holder at 2 ms was found frames a tick short of what it needs.

mod common;
use common::*;

fn fakes() -> Vec<Fake> {
    vec![Fake { name: "yfake_a", ppm: 0.0, fifo: 32 }, Fake { name: "yfake_b", ppm: 0.0, fifo: 16 }]
}
const CORE: &[&str] = &["--pcm", "hdmi=yfake_a", "--pcm", "surround71=yfake_b", "--fifo-frames", "hdmi=32", "--fifo-frames", "surround71=16"];

/// the configured lead the core's lateness report counts from (engine.rs `report_lateness`:
/// its tick, the holder's tick and the lateness each is allowed), ms
fn configured_lead_ms(core: &str) -> Vec<f64> {
    core.lines().filter_map(|l| l.split("over the configured ").nth(1)).filter_map(|r| r.split(')').next()?.parse::<f64>().ok()).collect()
}

fn holder_at(tick_us: u64) {
    let tag = format!("holder_tick_{tick_us}");
    let args = format!("--tick-us {tick_us}");
    let Some(mut rig) = Rig::new_with_holder_env(&tag, &fakes(), CORE, &[("YSE_RIG_HOLDER_ARGS", &args)]).rt() else { return };
    let (out, log) = rig.client("c", &["--device", "yse", "--mode", "pcm", "--format", "s16", "--channels", "2", "--seconds", "3"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    rig.stop();
    let (core, holder) = (rig.read("core.log"), rig.read("holder.log"));
    assert!(holder.contains(&format!("tick {tick_us} us")), "the holder at {tick_us} us");
    // the core's tick 1 ms and the 4 ms of lateness each is allowed (Config's defaults), the
    // holder's tick its own
    let want = 1.0 + 4.0 + tick_us as f64 / 1000.0 + 4.0;
    let leads = configured_lead_ms(&core);
    eprintln!("holder tick {tick_us} us: the configured lead {leads:?} ms (want {want:.3})");
    assert!(!leads.is_empty() && leads.iter().all(|&l| (l - want).abs() < 1e-3), "the core's target from the holder's tick: {leads:?}, want {want}");
    // and the output exact on it: nothing lost, nothing twice, no silence inside, told exact
    let played = Played::new(&rig.output());
    let e = delay_errors(&played, &log, clamp_of(&log));
    let (lost, dup) = content_holes(&played);
    assert!(e.n > 50);
    assert_eq!(e.over_one_frame, 0, "{:?}", e.worst);
    assert_eq!((lost, dup), (0, 0));
    assert_eq!(played.inner_underrun, 0);
}

/// the default tick, as before
#[test]
fn a_holder_at_its_default_tick_sizes_the_core_by_it() {
    holder_at(1000);
}

/// a holder at twice it: the core's target a millisecond longer, the output exact
#[test]
fn a_holder_at_another_tick_sizes_the_core_by_it() {
    holder_at(2000);
}
