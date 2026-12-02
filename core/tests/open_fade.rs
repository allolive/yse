// SPDX-License-Identifier: GPL-2.0-or-later
//! The renderer's own output at its open (Virtual Sound On, the renderer's
//! restart): the renderer paced by its output through `yse_render` (plug over
//! mmap_emul over the engine's plugin, as the image's 50-yse.conf has it),
//! a continuation after each write taken back before the next.
mod common;
use common::*;
use std::time::{Duration, Instant};

fn fakes() -> Vec<Fake> {
    vec![Fake { name: "yfake_a", ppm: 30.0, fifo: 128 }, Fake { name: "yfake_b", ppm: -20.0, fifo: 16 }]
}
const CORE: &[&str] = &["--pcm", "hdmi=yfake_a", "--pcm", "surround71=yfake_b", "--fifo-frames", "hdmi=128", "--fifo-frames", "surround71=16"];
const PCM: &[&str] = &["--device", "yse", "--mode", "pcm", "--format", "s32", "--channels", "2", "--rate", "48000"];

fn wait_for(rig: &Rig, file: &str, what: &str, secs: u64) {
    let t0 = Instant::now();
    while !rig.read(file).contains(what) {
        assert!(t0.elapsed() < Duration::from_secs(secs), "no '{what}' in {file}:\n{}", rig.read(file));
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// the renderer's output on the box: `yse_render` (the plug), FLOAT, paced 384 with blocks of 512,
/// its 240-frame continuation (the stand-in's is zeros)
const BOX_OUT: &[&str] = &["--out", "yse_render_plug", "--out-format", "float", "--paced", "384", "--block", "512", "--buffer", "8192", "--tail", "240", "--keep-out", "1"];
/// the renderer's output as it reads the device now: the pointer read now
/// before its rewindable, a continuation only where the next write leaves it and its guard
/// unread, judged at the programme writes are due at (384)
const AS_NOW: &[&str] = &["--tail-fresh", "1", "--tail-due", "384"];

/// A player's stream on the renderer route for `secs`, the stand-in renderer writing its output
/// with `out`; the rig stopped, (the rig, the stand-in's log)
fn run(tag: &str, secs: &str, out: &[&str], core_extra: &[&str]) -> Option<(Rig, String)> {
    let core: Vec<&str> = CORE.iter().chain(core_extra).copied().collect();
    let mut rig = Rig::new(tag, &fakes(), &core).rt()?;
    let page = rig.page.display().to_string();
    let start = rig.start_file().display().to_string();
    let mut s = rig.stub_spawn("r", &[&["--lead-ms", "20", "--declared-ms", "127", "--codecs", "0x1bc"], out].concat());
    wait_for(&rig, "core.log", "renderer attached", 5);
    let mut args: Vec<&str> = PCM.to_vec();
    args.extend_from_slice(&["--seconds", secs, "--page", &page, "--settle-after", "0.3", "--start-file", &start]);
    let (o, _log) = rig.client("c", &args);
    let _ = s.kill();
    let _ = s.wait();
    rig.stop();
    assert!(o.status.success(), "{tag}: {}", String::from_utf8_lossy(&o.stderr));
    let stub = rig.read("r.stub");
    Some((rig, stub))
}

/// The runs of the stand-in's continuation (zeros) in the programme each instance played
fn heard(rig: &Rig) -> Vec<Vec<(usize, usize)>> {
    rig.output().iter().map(|i| zero_runs(&i.data(), i.fb, 8)).collect()
}

/// The renderer's continuation at the open of its output, as the renderer writes it. The engine
/// reads all the renderer gives it while its core is under its pipeline target: the queue the
/// renderer keeps (a block once 384 are left) is all past the pointer by its next write, the
/// continuation with it. Read as before (snd_pcm_rewindable alone: the pointer as the last write
/// left it, 512 at every write) the rewind was taken and the continuation heard after every
/// block (the reference). Read now, none is put where the next write would find it read: what
/// the card plays is the programme alone.
#[test]
fn a_renderer_rewinding_as_on_the_box_now_hears_nothing_but_its_programme() {
    let tag = "open_fade_as_now";
    let Some((rig, stub)) = run(tag, "4", &[BOX_OUT, AS_NOW].concat(), &[]) else { return };
    let h = heard(&rig);
    let summary = stub.lines().rfind(|l| l.starts_with("tail: ")).unwrap_or("").to_string();
    eprintln!("{tag}: {summary}; continuation runs heard per instance {:?}", h.iter().map(Vec::len).collect::<Vec<_>>());
    assert!(h.iter().all(Vec::is_empty), "{tag}: the continuation heard: {h:?}\n{summary}");
    assert!(!stub.contains("taken back short") && !stub.contains("underrun"), "{tag}:\n{stub}");
    // the reference: read as before, heard after (nearly) every block
    drop(rig);
    let Some((rig, stub)) = run("open_fade_as_before", "2", BOX_OUT, &[]) else { return };
    let h = heard(&rig);
    let blocks = 2 * 48000 / 512;
    let n: usize = h.iter().map(Vec::len).sum();
    eprintln!("as before: {n} continuation runs heard in about {blocks} blocks");
    assert!(n > blocks / 2, "the reference no longer hears the continuation ({n} runs): {stub}");
}

/// A renderer that rewinds into frames the engine has read (its rewindable read from the
/// pointer as its last write left it, as the renderer did): ALSA's ioplug takes any rewind and the
/// plugin cannot take those frames back. They play; what the renderer writes for them is
/// dropped, so its frame count and the stream's stay one and every frame after them goes where
/// the renderer's count, and the delay it was told, put it. Placed after them instead, as
/// before, the plugin's count of what the renderer wrote stayed short of the stream's by them:
/// its next write moved the stream's end back under what the engine had read and landed over
/// frames written since (on the rig each block of 512 played 272 to 316 of its frames, the
/// content's place in the output moving by up to 16 frames from block to block).
#[test]
fn a_rewind_into_frames_the_engine_read_never_moves_the_programme() {
    let tag = "open_fade_rewind_read";
    // the output unconverted (S32, the player's frames as they are): the content index in it
    let out: &[&str] = &["--paced", "384", "--block", "512", "--buffer", "8192", "--tail", "240", "--keep-out", "1"];
    let Some((rig, stub)) = run(tag, "3", out, &[]) else { return };
    let played = Played::new(&rig.output());
    // past the start (the stand-in's first reads may pad), short of the end
    let (lo, hi) = (24000u32, 120000u32);
    let runs: Vec<_> = played.runs.iter().filter(|r| r.0 == 0 && r.1 >= lo && r.1 < hi).collect();
    let offs: Vec<i64> = runs.iter().map(|r| r.2 as i64 - r.1 as i64).collect();
    let (min, max) = (offs.iter().min().copied().unwrap_or(0), offs.iter().max().copied().unwrap_or(0));
    eprintln!("{tag}: {} runs of content, its place in the output {min} to {max}; the first {:?}", runs.len(), &runs[..runs.len().min(8)]);
    assert!(runs.len() > 100, "{tag}: the continuation not heard: the case not made ({} runs)\n{stub}", runs.len());
    assert_eq!(min, max, "{tag}: the content's place moved: frames written over others or after their place");
    assert!(runs.windows(2).all(|w| w[1].1 >= w[0].1 + w[0].3 as u32), "{tag}: content played twice or out of order: {runs:?}");
}

/// Exploration: OPEN_FADE_OUT the stand-in's output arguments, OPEN_FADE_CORE the core's extra
/// ones (`--trace-reads N`), OPEN_FADE_SECS the player's seconds
#[test]
#[ignore]
fn explore_open() {
    let tag = "open_fade_explore";
    let secs = std::env::var("OPEN_FADE_SECS").unwrap_or_else(|_| "6".into());
    let extra = std::env::var("OPEN_FADE_CORE").unwrap_or_default();
    let env_out = std::env::var("OPEN_FADE_OUT").ok();
    let outv: Vec<&str> = env_out.as_deref().map_or(BOX_OUT.to_vec(), |e| e.split_whitespace().collect());
    let Some((rig, stub)) = run(tag, &secs, &outv, &extra.split_whitespace().collect::<Vec<_>>()) else { return };
    let short: Vec<&str> = stub.lines().filter(|l| l.contains("taken back short") || l.contains("underrun") || l.starts_with("tail: ")).collect();
    eprintln!("{tag}: {} lines:\n{}", short.len(), short.join("\n"));
    let played = Played::new(&rig.output());
    eprintln!("played: {} runs, {} pad frames, first runs {:?}", played.runs.len(), played.pad_frames, &played.runs[..played.runs.len().min(12)]);
    for i in rig.output() {
        let z = zero_runs(&i.data(), i.fb, 8);
        eprintln!("{} #{}: {} frames, {} silence fill, {} zero runs inside the programme: {:?}", i.fake, i.inst, i.frames, i.underrun, z.len(), &z[..z.len().min(30)]);
    }
    eprintln!("rig dir {}", rig.dir.display());
}

/// runs of at least `min` all-zero frames between the first and the last frame that is not
/// (the stand-in's continuation is zeros: one heard is such a run in the programme)
pub fn zero_runs(d: &[u8], fb: usize, min: usize) -> Vec<(usize, usize)> {
    let n = d.len() / fb;
    let zero = |k: usize| d[k * fb..(k + 1) * fb].iter().all(|&b| b == 0);
    let (Some(first), Some(last)) = ((0..n).find(|&k| !zero(k)), (0..n).rev().find(|&k| !zero(k))) else { return vec![] };
    let mut v = vec![];
    let mut k = first;
    while k < last {
        if zero(k) {
            let s = k;
            while k < last && zero(k) {
                k += 1;
            }
            if k - s >= min {
                v.push((s, k - s));
            }
        } else {
            k += 1;
        }
    }
    v
}
