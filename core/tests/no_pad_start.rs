// SPDX-License-Identifier: GPL-2.0-or-later
//! A stream's start and a seek on the renderer route put nothing but the
//! player's content into it from its first frame on: a short sound started
//! from idle (Kodi's GUI sounds: a stream each, tens of ms) comes out whole,
//! its first frame first, nothing dropped at its head, nothing cut at its
//! tail, no zero inside; after a seek the new content is likewise contiguous
//! from its first frame. The stand-in renderer passes the player's tagged
//! frames through unchanged and paces at the engine's floor, as on the box.
mod common;
use common::*;

const CORE: &[&str] = &["--pcm", "hdmi=yfake_a", "--fifo-frames", "hdmi=128"];
const PCM: &[&str] = &["--device", "yse", "--mode", "pcm", "--format", "s32", "--channels", "2", "--rate", "48000"];
const STUB: &[&str] = &["--lead-ms", "20", "--declared-ms", "100", "--codecs", "0x1bc", "--paced", "384", "--paced-floor", "1", "--block", "512"];

fn attached(rig: &Rig) {
    let t0 = std::time::Instant::now();
    while !rig.read("core.log").contains("renderer attached") {
        assert!(t0.elapsed().as_secs() < 5, "{}", rig.read("core.log"));
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Of segment `seg`: (its content's first and last index played, frames played once,
/// frames played twice, content indices missing between them, frames not the player's
/// inside it (pads and silence fill, from its first content frame to its last))
fn segment(p: &Played, seg: u32) -> (u32, u32, u64, u64, u64, u64) {
    let runs: Vec<&(u32, u32, u64, u64)> = p.runs.iter().filter(|r| r.0 == seg).collect();
    assert!(!runs.is_empty(), "segment {seg} never played");
    let mut seen = std::collections::BTreeMap::new();
    for r in &runs {
        for i in 0..r.3 as u32 {
            *seen.entry(r.1 + i).or_insert(0u32) += 1;
        }
    }
    let (first, last) = (*seen.keys().next().unwrap(), *seen.keys().next_back().unwrap());
    let once = seen.values().filter(|&&c| c == 1).count() as u64;
    let twice = seen.values().filter(|&&c| c > 1).count() as u64;
    let missing = (last - first + 1) as u64 - seen.len() as u64;
    let (g0, g1) = (runs.iter().map(|r| r.2).min().unwrap(), runs.iter().map(|r| r.2 + r.3).max().unwrap());
    // what was written between its first and last content frame that is not its content
    let other = (g1 - g0) - runs.iter().map(|r| r.3).sum::<u64>();
    let pads: u64 = p.pad_runs.iter().filter(|r| r.0 > g0 && r.0 < g1).map(|r| r.1).sum();
    (first, last, once, twice, missing, other.max(pads))
}

/// Five 50 ms sounds, each its own stream from idle, 300 ms apart: each plays whole.
#[test]
fn a_short_sound_from_idle_plays_whole_with_nothing_before_or_inside_it() {
    let fakes = vec![Fake { name: "yfake_a", ppm: 30.0, fifo: 128 }];
    let Some(mut rig) = Rig::new("gui_sound", &fakes, CORE).rt() else { return };
    let mut stub = rig.stub_spawn("r", STUB);
    attached(&rig);
    let n = 2400u32; // 50 ms at 48 kHz
    for k in 1..=5u32 {
        let (out, _) = rig.client(&format!("c{k}"), &[PCM, &["--seconds", "0.05", "--seg", &k.to_string()]].concat());
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
    let _ = stub.kill();
    let _ = stub.wait();
    rig.stop();
    let played = Played::new(&rig.output());
    for k in 1..=5u32 {
        let (first, last, once, twice, missing, other) = segment(&played, k);
        eprintln!("sound {k}: content {first}..={last}, {once} frames once, {twice} twice, {missing} missing, {other} frames not its own inside it");
        assert_eq!((first, last), (0, n - 1), "sound {k}: its head or its tail not played");
        assert_eq!((once, twice, missing, other), (n as u64, 0, 0, 0), "sound {k}");
    }
}

/// A stream started and then sought: from the first content frame on, and from the seek's
/// first new frame on, only content, contiguous (the seek itself drops what it skips: the
/// player's flush, not the engine's).
#[test]
fn a_start_and_a_seek_put_nothing_inside_the_programme() {
    let fakes = vec![Fake { name: "yfake_a", ppm: 30.0, fifo: 128 }];
    let Some(mut rig) = Rig::new("start_seek", &fakes, CORE).rt() else { return };
    let page = rig.page.display().to_string();
    let mut stub = rig.stub_spawn("r", STUB);
    attached(&rig);
    let (out, log) = rig.client("c", &[PCM, &["--seconds", "4", "--page", &page, "--settle-after", "0.3", "--script", "1.5:gen,1.5:flush"]].concat());
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let _ = stub.kill();
    let _ = stub.wait();
    rig.stop();
    let played = Played::new(&rig.output());
    let flushed = log.events.iter().find(|e| e.0 == "flush").map(|e| e.3).expect("the client's flush");
    // the content runs, in the order heard: before the seek one stretch, after it another
    let runs: Vec<(u32, u32, u64, u64)> = played.runs.clone();
    let cut = runs.iter().position(|r| r.1 as u64 >= flushed).expect("content after the seek");
    let (before, after) = runs.split_at(cut);
    let inside = |rs: &[(u32, u32, u64, u64)]| -> (u64, u64) {
        let (g0, g1) = (rs.first().unwrap().2, rs.iter().map(|r| r.2 + r.3).max().unwrap());
        let content: u64 = rs.iter().map(|r| r.3).sum();
        let gaps = rs.windows(2).filter(|w| w[1].1 as u64 != w[0].1 as u64 + w[0].3).count() as u64;
        ((g1 - g0) - content, gaps)
    };
    let (b_other, b_gaps) = inside(before);
    let (a_other, a_gaps) = inside(after);
    eprintln!("start..seek: {b_other} frames not content inside, {b_gaps} index gaps; seek..end: {a_other} frames not content inside, {a_gaps} index gaps; first content after the seek {} (flushed at {flushed})", after[0].1);
    assert_eq!(before[0].1, 0, "the start dropped the head");
    assert_eq!((b_other, b_gaps, a_other, a_gaps), (0, 0, 0, 0));
}
