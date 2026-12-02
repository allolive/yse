// SPDX-License-Identifier: GPL-2.0-or-later
//! A stream's end: the told delay once its last frame is heard, and a drain
//! after the renderer let its output go. The client (test/yse_end.c) opens its
//! PCM as a renderer opens its output (stop at the buffer: an underrun stops it),
//! keeps it ~2048 frames ahead for a second, then writes nothing more.
mod common;
use common::*;
use std::time::{Duration, Instant};

fn fakes() -> Vec<Fake> {
    vec![Fake { name: "yfake_a", ppm: 30.0, fifo: 32 }, Fake { name: "yfake_b", ppm: -20.0, fifo: 16 }]
}
const CORE: &[&str] = &["--pcm", "hdmi=yfake_a", "--pcm", "surround71=yfake_b", "--fifo-frames", "hdmi=32", "--fifo-frames", "surround71=16"];
const RATE: f64 = 48000.0;
const EPIPE: i64 = -32;

fn wait_for(rig: &Rig, file: &str, what: &str, n: usize, secs: u64) {
    let t0 = Instant::now();
    while rig.read(file).matches(what).count() < n {
        assert!(t0.elapsed() < Duration::from_secs(secs), "no '{what}' in {file}:\n{}", rig.read(file));
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// what a told delay is exact to, in frames, past the instants around its call: the suite's
/// bound (RENDER_EXACT_FRAMES in `render.rs`: the output's position and the told delay each a
/// whole frame, half a frame of rounding each, and half a frame more)
const EXACT_FRAMES: f64 = 1.5;
/// a real-time thread's wake-up lateness on this host (its kernel is PREEMPT_VOLUNTARY): the
/// worst measured beside a build (`render.rs`, the renderer route's drain)
const DRAIN_LATE_MS: f64 = 2.73;

/// what the client logged (instants in ms since its end): its delay reads (called, back,
/// return, value, state) and its drain (called, back, return)
#[derive(Debug, Default)]
struct End {
    queued: i64,
    polls: Vec<(f64, f64, i64, i64, String)>,
    drain: Option<(f64, f64, i64)>,
}

fn parse(log: &str) -> End {
    let mut e = End::default();
    for l in log.lines() {
        let f: Vec<&str> = l.split_whitespace().collect();
        match f.first() {
            Some(&"end") => e.queued = f[2].parse().unwrap(),
            Some(&"poll") => e.polls.push((f[1].parse().unwrap(), f[2].parse().unwrap(), f[3].parse().unwrap(), f[4].parse().unwrap(), f[5].to_string())),
            Some(&"drain") => e.drain = Some((f[1].parse().unwrap(), f[2].parse().unwrap(), f[3].parse().unwrap())),
            _ => {}
        }
    }
    e
}

fn run(rig: &Rig, tag: &str, args: &[&str]) -> End {
    let log = rig.writer_file(&format!("{tag}.end"));
    let out = rig.tool(tag, "yse-end", &[args, &["--log", log.to_str().unwrap()]].concat());
    let text = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(out.status.success(), "{tag}: {}\n{text}", String::from_utf8_lossy(&out.stderr));
    parse(&text)
}

/// The instant the last frame is heard (ms since the end), as every delay told before it
/// places it: each read (d frames, between t0 and t1) says t0 + d/rate .. t1 + d/rate, to
/// EXACT_FRAMES; the reads must agree (one window common to all of them)
fn told_end(tag: &str, e: &End) -> (f64, f64) {
    let x = EXACT_FRAMES * 1e3 / RATE;
    let (mut lo, mut hi) = (f64::MIN, f64::MAX);
    for p in e.polls.iter().filter(|p| p.2 == 0 && p.3 > 0) {
        let d = p.3 as f64 * 1e3 / RATE;
        lo = lo.max(p.0 + d - x);
        hi = hi.min(p.1 + d + x);
    }
    assert!(lo > f64::MIN && lo <= hi, "{tag}: the delays told place the last frame apart ({lo:.3} .. {hi:.3} ms): {e:?}");
    (lo, hi)
}

/// Every read once the last frame is heard says the underrun (-EPIPE), and none before it
fn underran_at_the_end(tag: &str, e: &End) {
    let (lo, hi) = told_end(tag, e);
    let after: Vec<_> = e.polls.iter().filter(|p| p.0 > hi).collect();
    eprintln!("{tag}: the last frame heard at {lo:.3} .. {hi:.3} ms after the end; {} reads past it, {} before", after.len(), e.polls.len() - after.len());
    assert!(after.len() >= 10, "{tag}: {e:?}");
    for p in &e.polls {
        if p.0 > hi {
            assert!(p.2 == EPIPE, "{tag}: {:.3} ms after the end, past its last frame ({hi:.3} ms), the delay read {} {} ({})", p.0, p.2, p.3, p.4);
        }
        if p.2 != 0 {
            assert!(p.2 == EPIPE && p.1 >= lo, "{tag}: {:.3} ms after the end, before its last frame ({lo:.3} ms), the delay read {} ({})", p.1, p.2, p.4);
        }
    }
}

/// Once the last frame written is heard, a stream that stops at an empty
/// buffer (ALSA's default stop threshold, the buffer) has underrun: a
/// hardware PCM is then in XRUN and its delay call returns -EPIPE (the
/// kernel's do_pcm_hwsync; alsa-lib's ioplug hands snd_pcm_delay straight to
/// the plugin). The plugin told the card's silence fill past the last frame
/// instead (on the renderer's output 7 to 13 frames here, 24 to 26 with the
/// box's fill, moving with it; 0 on a player's), so a client polling the
/// delay for its end never saw it. On the player's route and on the
/// renderer's output, raw and through a plug
fn stopped_at_its_end(tag: &str, out: &str, renderer: bool) {
    let Some(mut rig) = Rig::new(tag, &fakes(), CORE).rt() else { return };
    let sock = rig.render_sock.clone();
    let mut args = vec!["--out", out, "--end", "delay"];
    if renderer {
        args.extend(["--sock", &sock]);
    }
    let e = run(&rig, "c", &args);
    if renderer {
        wait_for(&rig, "core.log", "renderer attached", 1, 5);
    }
    rig.stop();
    underran_at_the_end(tag, &e);
}

#[test]
fn a_player_stream_stopped_at_its_end_says_it_underran() {
    stopped_at_its_end("end_player", "yse", false);
}

#[test]
fn the_renderers_output_stopped_at_its_end_says_it_underran() {
    stopped_at_its_end("end_render", "yse_render", true);
}

#[test]
fn the_renderers_output_through_a_plug_stopped_at_its_end_says_it_underran() {
    stopped_at_its_end("end_render_plug", "yse_render_plug", true);
}

/// A BYE lets the renderer's output go (Virtual Sound Off) once its last
/// frame is written: what it committed plays out on its backend. Its
/// timeline then came in another generation than the plugin's (the holder's
/// at the hand-over), so the delay told every frame written since the open
/// (49664) and a drain never saw its end, waiting out its bound (the queue's
/// time and a second: 1042 ms on the rig). The delay after the BYE places the
/// last frame where the one before it did, and says the underrun past it
#[test]
fn the_delay_after_the_renderer_said_bye_tells_the_queue() {
    let Some(mut rig) = Rig::new("end_bye_delay", &fakes(), CORE).rt() else { return };
    let sock = rig.render_sock.clone();
    let e = run(&rig, "c", &["--out", "yse_render", "--end", "delay", "--sock", &sock, "--bye"]);
    let core = rig.read("core.log");
    rig.stop();
    assert!(core.contains("the renderer's output lets go"), "{core}");
    underran_at_the_end("end_bye_delay", &e);
}

/// The drain after the BYE ends once the last frame is heard, where the
/// delay before it placed it: never before, and after it by the drain's
/// poll of the timeline (0.5 ms) and a wake-up's lateness (DRAIN_LATE_MS)
#[test]
fn a_drain_after_the_renderer_said_bye_ends_with_its_queue() {
    let Some(mut rig) = Rig::new("end_bye_drain", &fakes(), CORE).rt() else { return };
    let sock = rig.render_sock.clone();
    let e = run(&rig, "c", &["--out", "yse_render_plug", "--end", "drain", "--sock", &sock, "--bye"]);
    let core = rig.read("core.log");
    rig.stop();
    assert!(core.contains("the renderer's output lets go"), "{core}");
    let (lo, hi) = told_end("end_bye_drain", &e);
    let (t0, t1, rc) = e.drain.unwrap();
    eprintln!("end_bye_drain: the drain called at {t0:.3} ms, back at {t1:.3} ms; the last frame heard at {lo:.3} .. {hi:.3} ms");
    assert_eq!(rc, 0, "{e:?}");
    assert!(t1 >= lo && t1 <= hi + 0.5 + DRAIN_LATE_MS, "the drain back at {t1:.3} ms, the last frame heard at {lo:.3} .. {hi:.3} ms");
}
