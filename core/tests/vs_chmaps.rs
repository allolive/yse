// SPDX-License-Identifier: GPL-2.0-or-later
//! What the engine's device advertises under Virtual Sound, independent of
//! the TV (engine/vscaps.rs). On the box, with the TV off the AML card offers
//! no channel maps (it takes them from the HDMI sink's ELD), and Kodi sent
//! Virtual Sound 2 channels. Here the fake card offers none: under the
//! renderer the device offers the renderer's maps, a 5.1 player opened then
//! sets the renderer's 6-channel map, and every channel reaches the renderer
//! where it reads it; TrueHD (8 channels at 192 kHz) reaches it bit-exact.
//! With the renderer gone the card's (none) are advertised again, and the
//! player is told both changes through the renderer's file.
mod common;
use common::*;
use std::time::{Duration, Instant};
use yse_core::iec;

const CORE: &[&str] = &["--pcm", "hdmi=yfake_a", "--pcm", "surround71=yfake_b"];

fn fakes() -> Vec<Fake> {
    vec![Fake { name: "yfake_a", ppm: 0.0, fifo: 0 }, Fake { name: "yfake_b", ppm: 0.0, fifo: 0 }]
}

fn wait_for(rig: &Rig, file: &str, what: &str, n: usize, secs: u64) {
    let t0 = Instant::now();
    while rig.read(file).matches(what).count() < n {
        assert!(t0.elapsed() < Duration::from_secs(secs), "no '{what}' x{n} in {file}:\n{}", rig.read(file));
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// the renderer file's caps_generation
fn caps_generation(rig: &Rig) -> u32 {
    let b = std::fs::read(&rig.renderer_file).unwrap();
    assert!(b.len() >= 20, "{} bytes", b.len());
    u32::from_le_bytes([b[16], b[17], b[18], b[19]])
}

/// a rig whose card offers no channel maps (the TV off), probed at a fresh start
fn no_maps_rig(test: &str) -> Option<Rig> {
    let mut rig = Rig::new(test, &fakes(), CORE).rt()?;
    let gate = rig.dir.join("maps-never");
    let g = gate.display().to_string();
    rig.reap_core();
    rig.kill_holder();
    rig.start_holder_env(&[("YFAKE_CHMAPS_FILE", &g)]);
    rig.start_core();
    wait_for(&rig, "core.log", "advertising", 1, 5);
    let core = rig.read("core.log");
    assert!(core.lines().any(|l| l.contains("the card offers") && l.contains(" 0 channel maps")), "{core}");
    Some(rig)
}

const SND_CHMAP_RL: u32 = 5;
const SND_CHMAP_RR: u32 = 6;
const SND_CHMAP_FC: u32 = 7;
const SND_CHMAP_LFE: u32 = 8;

#[test]
fn under_virtual_sound_a_card_with_no_maps_gives_a_5_1_player_the_renderer_s_order() {
    let Some(mut rig) = no_maps_rig("vs_maps") else { return };
    // Virtual Sound off: the card's, none (Kodi's legacy order then, as today)
    let (out, _) = rig.client("off", &["--device", "yse", "--mode", "pcm", "--format", "s32", "--channels", "6", "--seconds", "0.3"]);
    let off_err = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(out.status.success() && off_err.contains("offers maps of no channels"), "{off_err}");
    assert_eq!(caps_generation(&rig), 0, "no renderer: nothing said");
    std::thread::sleep(Duration::from_millis(300));

    let mut stub = rig.stub_spawn("r", &["--lead-ms", "10", "--declared-ms", "20", "--bye-after-ms", "4000", "--from-ring"]);
    wait_for(&rig, "core.log", "(the renderer's: Virtual Sound renders)", 1, 5);
    let g_on = caps_generation(&rig);
    assert!(g_on >= 1, "the player told at On");
    let (out, _) = rig.client("on", &["--device", "yse", "--mode", "pcm", "--format", "s32", "--channels", "6", "--chtags", "--seg", "5", "--seconds", "1.5"]);
    let on_err = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(out.status.success(), "{on_err}");
    assert!(on_err.contains("offers maps of 2,4,5,6,8 channels"), "{on_err}");
    assert!(on_err.contains("map set 3,4,5,6,7,8"), "the renderer's 5.1, FL FR RL RR FC LFE: {on_err}");
    wait_for(&rig, "core.log", "on the renderer route", 1, 3);
    // Off: the card's again, said again
    let _ = stub.wait();
    let t0 = Instant::now();
    while rig.read("core.log").lines().rfind(|l| l.contains("advertising")).is_some_and(|l| l.contains("renderer's")) {
        assert!(t0.elapsed() < Duration::from_secs(3), "{}", rig.read("core.log"));
        std::thread::sleep(Duration::from_millis(10));
    }
    let core = rig.read("core.log");
    let last = core.lines().rfind(|l| l.contains("advertising")).unwrap().to_string();
    assert!(last.contains(" 0 channel maps"), "{last}");
    assert!(caps_generation(&rig) > g_on, "the player told at Off");
    rig.stop();

    // what the renderer played (its output, unchanged from its ring): every
    // channel where the player put it and where the renderer reads it
    let want = [SND_CHMAP_RL, SND_CHMAP_RR, SND_CHMAP_FC, SND_CHMAP_LFE];
    let (mut frames, mut wrong) = (0u64, 0u64);
    for i in rig.output().iter().filter(|i| i.ch == 6 && i.fb == 24) {
        for fr in i.data().as_chunks::<24>().0 {
            // the On player's (the Off one's went to the card before)
            if content(fr).is_none_or(|(seg, _)| seg != 5) {
                continue;
            }
            frames += 1;
            for (k, &pos) in want.iter().enumerate() {
                let c = k + 2;
                let t = u32::from_le_bytes(fr[4 * c..4 * c + 4].try_into().unwrap());
                if t != 0x7a00_0000 | pos << 8 | c as u32 {
                    wrong += 1;
                }
            }
        }
    }
    eprintln!("5.1 under Virtual Sound, no maps from the card: {frames} content frames, {wrong} channels out of place");
    assert!(frames > 48_000, "{frames} content frames reached the renderer's output");
    assert_eq!(wrong, 0);
}

/// TrueHD passthrough (IEC 61937, 8 channels at 192 kHz) under Virtual Sound
/// with a card that offers no maps: the device takes it and the renderer
/// gets every burst, bit-exact
#[test]
fn under_virtual_sound_truehd_reaches_the_renderer_whatever_the_card_s_maps() {
    let Some(mut rig) = no_maps_rig("vs_maps_mat") else { return };
    let mut stub = rig.stub_spawn("r", &["--lead-ms", "10", "--declared-ms", "20", "--codecs", "0x1bc", "--bye-after-ms", "4000", "--from-ring"]);
    wait_for(&rig, "core.log", "(the renderer's: Virtual Sound renders)", 1, 5);
    let (out, _) = rig.client("c", &["--device", "yse_hdmi", "--mode", "mat", "--seconds", "2"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    wait_for(&rig, "core.log", "on the renderer route", 1, 3);
    let _ = stub.wait();
    rig.stop();
    let mut data = Vec::new();
    for i in rig.output().iter().filter(|i| i.rate == 192_000 && i.ch == 8) {
        data.extend(i.data());
    }
    let s = iec::check_structure(&data, 16, 4);
    let b = check_bursts(&data, 16, &s);
    eprintln!("TrueHD under Virtual Sound, no maps from the card: {} bursts ok, {} bad", b.ok, b.bad_crc);
    assert_eq!(b.bad_crc, 0);
    assert!(b.ok >= 80, "{} bursts reached the renderer's output", b.ok);
    assert!(b.seqs.windows(2).all(|w| w[1] == w[0] + 1), "every burst once, in order");
}
