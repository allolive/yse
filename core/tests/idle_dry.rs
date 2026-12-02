// SPDX-License-Identifier: GPL-2.0-or-later
//! A player's sink left running with nothing to write (Kodi after a stop, or with nothing
//! playing: its PLAY and SILENCE loop writes nothing on this device). The DMA runs dry under it
//! as hardware would, the next frame at once; that is the player's underrun, said once per run,
//! and never the engine's DEFECT. The box pass (11-30) logged 2000 to 3100 DEFECT lines for 4 s
//! after each stop and each idle VS Off (seeku2, pci, ptx, mc, vsidle, sw1, sw2).
mod common;
use common::*;
use std::time::Duration;

fn fakes() -> Vec<Fake> {
    vec![Fake { name: "yfake_a", ppm: 30.0, fifo: 32 }, Fake { name: "yfake_b", ppm: -20.0, fifo: 16 }]
}
const CORE: &[&str] = &["--pcm", "hdmi=yfake_a", "--pcm", "surround71=yfake_b", "--fifo-frames", "hdmi=32", "--fifo-frames", "surround71=16"];
const PCM: &[&str] = &["--device", "yse", "--mode", "pcm", "--format", "s32", "--channels", "2", "--rate", "48000"];

fn wait_for(rig: &Rig, file: &str, what: &str, n: usize, secs: u64) {
    let t0 = std::time::Instant::now();
    while rig.read(file).matches(what).count() < n {
        assert!(t0.elapsed().as_secs() < secs, "no {n} x {what:?} in {file} within {secs} s: {}", rig.read(file));
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// after a stop: the sink running, nothing written for 3 s, then the next programme
#[test]
fn a_sink_left_running_after_a_stop_is_the_players_underrun_not_a_defect() {
    let Some(mut rig) = Rig::new("idle_stop", &fakes(), CORE).rt() else { return };
    let (out, _log) = rig.client("c", &[PCM, &["--seconds", "2", "--script", "1.0:starve:3000"]].concat());
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let holder = rig.read("holder.log");
    rig.stop();
    let said: Vec<&str> = holder.lines().filter(|l| l.contains("writes nothing") || l.contains("writes again") || l.contains("DEFECT")).collect();
    eprintln!("idle after a stop: {said:#?}");
    assert!(!holder.contains("DEFECT"), "the player's underrun taken for the engine's defect: {holder}");
    assert!(holder.contains("the player writes nothing under its running stream"), "its underrun not said: {holder}");
}

/// Virtual Sound Off and On five times with the sink open and nothing playing
#[test]
fn idle_virtual_sound_off_and_on_five_times_is_no_defect() {
    let Some(mut rig) = Rig::new("idle_vs", &fakes(), CORE).rt() else { return };
    let mut c = rig.client_spawn("c", &[PCM, &["--seconds", "1.5", "--script", "0.5:starve:9000"]].concat());
    std::thread::sleep(Duration::from_millis(1000));
    for k in 1..=5 {
        // On, and Off (the renderer's bye) 0.7 s later; all within the 9 s the sink writes nothing.
        // The renderer paced by its output as on the box: with Kodi's ring read empty it pumps
        // its output whole blocks all the same (the read, then a block computed and written
        // whenever the queue is under its set point, a starved one too). A renderer that writes only what it is given runs
        // its own output dry under an idle player: its defect, said as the renderer's
        // (`an_idle_player_starves_only_a_renderer_that_writes_only_its_input`). Since the On is
        // make before break (engine/mbb.rs) the latency is measured within this 0.7 s, and such a
        // stand-in starved its output after the landing
        let mut stub = rig.stub_spawn(&format!("r{k}"), &["--lead-ms", "10", "--declared-ms", "20", "--bye-after-ms", "700", "--paced", "384", "--block", "512"]);
        wait_for(&rig, "core.log", "to the renderer", k, 5);
        wait_for(&rig, "core.log", "from the renderer: its next frame plays", k, 5);
        let _ = stub.wait();
        std::thread::sleep(Duration::from_millis(300));
    }
    assert!(c.wait().unwrap().success());
    let (core, holder) = (rig.read("core.log"), rig.read("holder.log"));
    rig.stop();
    let said: Vec<&str> = holder.lines().filter(|l| l.contains("writes nothing") || l.contains("writes again") || l.contains("DEFECT")).collect();
    eprintln!("idle VS Off/On x5: {said:#?}");
    assert_eq!(core.matches("from the renderer: its next frame plays").count(), 5, "five Offs landed on the backend: {core}");
    assert!(!holder.contains("DEFECT"), "the player's underrun taken for the engine's defect: {holder}");
}

/// The renderer's output starved by a renderer that writes only what it is given (not
/// the box's renderer's way: it renders its blocks whole) under an idle player: the holder says it as the
/// renderer's output empty, never as the engine's core late, and the player's own underrun
/// stays the player's
#[test]
fn an_idle_player_starves_only_a_renderer_that_writes_only_its_input() {
    let Some(mut rig) = Rig::new("idle_vs_unpaced", &fakes(), CORE).rt() else { return };
    let mut c = rig.client_spawn("c", &[PCM, &["--seconds", "1.5", "--script", "0.5:starve:9000"]].concat());
    std::thread::sleep(Duration::from_millis(1000));
    let mut stub = rig.stub_spawn("r", &["--lead-ms", "10", "--declared-ms", "20", "--bye-after-ms", "2000"]);
    wait_for(&rig, "core.log", "to the renderer", 1, 5);
    wait_for(&rig, "core.log", "from the renderer", 1, 8);
    let _ = stub.wait();
    assert!(c.wait().unwrap().success());
    let holder = rig.read("holder.log");
    rig.stop();
    let renderer: Vec<&str> = holder.lines().filter(|l| l.contains("DEFECT") && l.contains("the renderer's output empty")).collect();
    let other: Vec<&str> = holder.lines().filter(|l| l.contains("DEFECT") && !l.contains("the renderer's output empty")).collect();
    eprintln!("idle, a renderer writing only its input: {} renderer starvation(s), other DEFECTs {other:#?}", renderer.len());
    assert!(!renderer.is_empty(), "its starvation said: {holder}");
    assert!(other.is_empty(), "said as the engine's: {other:#?}");
}
