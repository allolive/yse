// SPDX-License-Identifier: GPL-2.0-or-later
//! IEC 61937 through plugin, core and holder into a fake backend.
mod common;
use common::*;
use yse_core::iec;

fn fakes() -> Vec<Fake> {
    vec![Fake { name: "yfake_a", ppm: 30.0, fifo: 32 }, Fake { name: "yfake_b", ppm: -20.0, fifo: 16 }]
}
const CORE: &[&str] = &["--pcm", "hdmi=yfake_a", "--pcm", "surround71=yfake_b", "--fifo-frames", "hdmi=32", "--fifo-frames", "surround71=16"];

struct Mode {
    name: &'static str,
    fb: usize,
    rate: u32,
    slot: u64,
    rep: u64,
}

const MODES: &[Mode] = &[
    Mode { name: "ac3", fb: 4, rate: 48000, slot: 1536, rep: 3 },
    Mode { name: "eac3", fb: 4, rate: 192000, slot: 6144, rep: 4 },
    Mode { name: "mat", fb: 16, rate: 192000, slot: 3840, rep: 4 },
    Mode { name: "dts", fb: 4, rate: 48000, slot: 512, rep: 3 },
    Mode { name: "dtshd", fb: 16, rate: 192000, slot: 2048, rep: 3 },
];

/// every pause burst's Pd and gap word
fn pause_gaps(data: &[u8], fb: usize) -> Vec<(u16, u16)> {
    let mut v = Vec::new();
    for f in 0..data.len() / fb {
        let o = f * fb;
        if let Some(h) = iec::Header::parse(&data[o..])
            && h.data_type() == iec::T_PAUSE
            && o + 10 <= data.len()
        {
            v.push((h.pd, u16::from_le_bytes([data[o + 8], data[o + 9]])));
        }
    }
    v
}

/// Kodi's family and its pause chunk at the client's 48 kHz codec rate
fn kodi_of(m: &Mode) -> iec::Kodi {
    match m.name {
        "ac3" => iec::Kodi::Ac3,
        "eac3" => iec::Kodi::Eac3,
        "mat" => iec::Kodi::TrueHd,
        "dts" => iec::Kodi::Dts512,
        _ => iec::Kodi::DtsHdMa,
    }
}

struct Run {
    data: Vec<u8>,
    s: iec::Structure,
    b: Bursts,
    log: ClientLog,
    underrun: u64,
    core_log: String,
    log_text: String,
}

fn run(test: &str, m: &Mode, seconds: f64, script: &str) -> Option<Run> {
    let mut rig = Rig::new(test, &fakes(), CORE).rt()?;
    let page = rig.page.display().to_string();
    let secs = seconds.to_string();
    let (out, log) = rig.client("c", &["--device", "yse_hdmi", "--mode", m.name, "--seconds", &secs, "--page", &page, "--script", script]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    rig.stop();
    let inst = rig.output();
    assert!(!inst.is_empty(), "nothing played");
    let mut data = Vec::new();
    let mut underrun = 0;
    for i in &inst {
        assert_eq!(i.fb, m.fb);
        let d = i.data();
        // silence fill before the instance's last data burst: an underrun inside the stream
        let last = iec::check_structure(&d, m.fb, m.rep).data.last().map(|x| x.0).unwrap_or(0);
        underrun += i.under.iter().filter(|u| u.0 < last).map(|u| u.1).sum::<u64>();
        data.extend(d);
    }
    let s = iec::check_structure(&data, m.fb, m.rep);
    let b = check_bursts(&data, m.fb, &s);
    Some(Run { data, s, b, log, underrun, core_log: rig.read("core.log"), log_text: rig.read("c.client") })
}

#[test]
fn every_codec_passes_bit_exact() {
    for m in MODES {
        let secs = 2.0;
        let Some(r) = run(&format!("exact_{}", m.name), m, secs, "") else { return };
        let written = (secs * m.rate as f64 / m.slot as f64).ceil() as u32;
        eprintln!(
            "{}: {} data bursts ok, {} bad, {} pause bursts, structure {:?}/{:?}/{:?}, leading {} trailing {} frames, underrun {}",
            m.name, r.b.ok, r.b.bad_crc, r.s.pause_bursts, r.s.overlaps, r.s.garbage_bytes, r.s.gaps_over, r.s.leading_zero_frames,
            r.s.trailing_zero_frames, r.underrun
        );
        assert_eq!(r.b.bad_crc, 0, "{}", m.name);
        assert_eq!(r.b.seqs, (0..written).collect::<Vec<_>>(), "{}: every burst once, in order", m.name);
        assert_eq!((r.s.overlaps, r.s.garbage_bytes, r.s.gaps_over), (0, 0, 0), "{}: {:?}", m.name, r.s);
        assert_eq!(r.underrun, 0, "{}", m.name);
        assert_eq!((r.log.negative, r.log.write_errors), (0, 0));
        assert!(!r.core_log.contains("codec_mismatches: 1"), "{}", m.name);
    }
}

#[test]
fn pause_bursts_never_break_a_burst() {
    // Kodi's zero fill (no IEC pause bursts), Kodi's own pause bursts, a
    // starved gap (the holder pads), then a seek (the tail is cut)
    let script = "0.4:pausez:300,0.8:pauseb:200,1.2:gap:150,1.6:flush";
    for m in MODES {
        let Some(r) = run(&format!("pause_{}", m.name), m, 2.4, script) else { return };
        eprintln!(
            "{}: {} data bursts ok, {} bad, {} pause bursts, overlaps {} garbage {} gaps over {} (worst excess {} frames), underrun {}",
            m.name, r.b.ok, r.b.bad_crc, r.s.pause_bursts, r.s.overlaps, r.s.garbage_bytes, r.s.gaps_over, r.s.worst_gap_excess, r.underrun
        );
        assert_eq!(r.b.bad_crc, 0, "{}", m.name);
        assert_eq!((r.s.overlaps, r.s.garbage_bytes), (0, 0), "{}: {:?}", m.name, r.s);
        // TrueHD and DTS-HD keep a pause carrier (today's AML behaviour); the
        // others carry the player's zeros through its pause, as today
        if m.name == "mat" || m.name == "dtshd" {
            assert_eq!(r.s.gaps_over, 0, "{}: {:?}", m.name, r.s);
        }
        assert_eq!(r.underrun, 0, "{}: the output never stopped", m.name);
        // in order, each once; the only hole is the tail the seek cut
        let mut holes = 0;
        for w in r.b.seqs.windows(2) {
            assert!(w[1] > w[0], "{}: out of order {w:?}", m.name);
            if w[1] != w[0] + 1 {
                holes += 1;
            }
        }
        assert!(holes <= 1, "{}: {holes} holes in {:?}", m.name, r.b.seqs);
        assert!(r.s.pause_bursts > 0);
        assert_eq!((r.log.negative, r.log.write_errors), (0, 0));
        // never a pause burst Kodi would not write: Pd 32, gap 0 or Kodi's own
        let chunk = iec::kodi_pause_chunk(kodi_of(m), 48000);
        let kodi_gap = u16::from_le_bytes([chunk[8], chunk[9]]);
        let gaps = pause_gaps(&r.data, m.fb);
        let odd: Vec<_> = gaps.iter().filter(|g| g.0 != 32 || (g.1 != 0 && g.1 != kodi_gap)).collect();
        assert!(odd.is_empty(), "{}: pause bursts Kodi would not write: {:?}", m.name, &odd[..odd.len().min(5)]);
        // TrueHD and DTS-HD: the player's zero fill comes out as Kodi's chunks, byte for byte
        if m.name == "mat" || m.name == "dtshd" {
            let n = r.data.windows(chunk.len()).step_by(m.fb).filter(|w| *w == &chunk[..]).count();
            eprintln!("{}: {n} of Kodi's pause chunks found byte for byte (gap {kodi_gap})", m.name);
            assert!(n >= 10, "{}: {n}", m.name);
        }
    }
}

/// On the box (image 062550): a DTS film's passthrough stream, opened a
/// second time at once (Kodi re-initialises the sink), continued on the
/// kept carrier and got -EPIPE at its first writes, every 28 ms after each
/// recovery: the film stalled. Two DTS streams in a row on one backend:
/// neither may report an underrun or a write error
#[test]
fn a_dts_stream_reopened_at_once_continues_on_its_carrier_without_an_underrun() {
    let Some(mut rig) = Rig::new("dts_reopen", &fakes(), CORE).rt() else { return };
    let a = ["--device", "yse_hdmi", "--mode", "dts", "--seconds", "0.6", "--seg", "0"];
    let (out, _) = rig.client("c0", &a);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let b = ["--device", "yse_hdmi", "--mode", "dts", "--seconds", "2", "--seg", "1"];
    let (out, log) = rig.client("c1", &b);
    let core = rig.read("core.log");
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    rig.stop();
    eprintln!("dts reopen: {}", stderr.lines().last().unwrap_or(""));
    assert!(core.contains("continues on backend"), "{core}");
    assert!(out.status.success(), "{stderr}");
    assert!(!stderr.contains("write errors 1") && stderr.contains("write errors 0"), "{stderr}");
    assert!(log.samples.len() > 20);
}

/// Where each data burst (by the seq the client wrote in it) played, as a
/// global frame of `Played` (the same pieces, in the same order)
fn burst_positions(out: &[Instance], fb: usize, rep: u64) -> std::collections::HashMap<u32, u64> {
    let mut all = Vec::new();
    for i in out {
        let d = i.data();
        let n = (d.len() / i.fb) as u64;
        let mut at = 0u64;
        for &(s, l) in &i.under {
            if s > at {
                all.extend_from_slice(&d[at as usize * fb..s as usize * fb]);
            }
            at = s + l;
        }
        if n > at {
            all.extend_from_slice(&d[at as usize * fb..n as usize * fb]);
        }
    }
    let s = iec::check_structure(&all, fb, rep);
    let mut pos = std::collections::HashMap::new();
    for (off, h) in &s.data {
        let a = *off as usize * fb + 8;
        if h.payload_bytes() >= 4 && a + 4 <= all.len() {
            pos.entry(u32::from_le_bytes([all[a], all[a + 1], all[a + 2], all[a + 3]])).or_insert(*off);
        }
    }
    pos
}

/// told − played for every delay sample of an IEC client that wrote burst k
/// at client frame k × slot: the next frame it writes, w, is burst w / slot
/// at w % slot into it
/// `h`: frames the sound is meant to be earlier than told (H, landed)
fn iec_delay_errors(out: &[Instance], log: &ClientLog, m: &Mode, h: f64) -> (usize, f64, f64, usize) {
    let p = Played::new(out);
    let pos = burst_positions(out, m.fb, m.rep);
    let (mut n, mut worst, mut sum, mut over) = (0usize, 0f64, 0f64, 0usize);
    for s in &log.samples {
        let k = (s.written / m.slot) as u32;
        let Some(&g) = pos.get(&k) else { continue };
        if (s.t2 - s.t1) as f64 * m.rate as f64 / 1e9 > 1.0 {
            continue;
        }
        let t = (s.t1 as f64 + s.t2 as f64) / 2.0;
        let reference = (g + s.written % m.slot) as f64 - p.driver_at(t);
        let err = s.delay as f64 - reference + h;
        if std::env::var_os("YSE_DUMP").is_some() {
            eprintln!("sample t {} written {} told {} ref {:.2} err {:.2}", s.t1, s.written, s.delay, reference, err);
        }
        n += 1;
        sum += err;
        if err.abs() >= 1.0 {
            over += 1;
        }
        if err.abs() > worst.abs() {
            worst = err;
        }
    }
    (n, worst, if n > 0 { sum / n as f64 } else { 0.0 }, over)
}

/// On the box (image 062550, build 7), AC-3 and E-AC-3 passthrough: every
/// 18 ms the holder logged "96 past it left" (128 or 256 at 192 kHz), and the
/// AML PCM's pointers showed why: the DMA (768 frames) ran from full to empty
/// and 96 frames past it, 2 ms of underrun, before the holder wrote again,
/// though the core ring held the next burst. The holder wrote through
/// snd_pcm_mmap_begin(), which offers the room as of the last pointer sync,
/// and a kernel PCM whose status is not mmapped syncs only on avail_update,
/// a rewind or forward (the underrun's forward was what synced it). The
/// box's backend here: a 256-frame FIFO, 4 ms periods, four of them, and
/// its pointer contract (test/hw_sync_shim.c). Every delay a bitstream
/// player is told is what then plays, to a frame, nothing underruns, and no
/// pad is left past a promise.
#[test]
fn a_bitstream_is_told_the_delay_that_plays() {
    let fakes = vec![Fake { name: "yfake_a", ppm: 30.0, fifo: 256 }, Fake { name: "yfake_b", ppm: -20.0, fifo: 256 }];
    let core = ["--pcm", "hdmi=yfake_a", "--pcm", "surround71=yfake_b", "--fifo-frames", "hdmi=256", "--fifo-frames", "surround71=256"];
    // the box's pointer contract: what mmap_begin offers is as of the last pointer sync
    let shim = build_dir().join("hw_sync_shim.so").display().to_string();
    let mut fails = Vec::new();
    for m in MODES.iter().filter(|m| m.name == "ac3" || m.name == "eac3") {
        let Some(mut rig) = Rig::new_with_holder_env(&format!("told_{}", m.name), &fakes, &core, &[("LD_PRELOAD", &shim)]).rt() else { return };
        let page = rig.page.display().to_string();
        let (out, log) = rig.client("c", &["--device", "yse_hdmi", "--mode", m.name, "--seconds", "3", "--page", &page]);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        rig.stop();
        let holder = rig.read("holder.log");
        let left: Vec<&str> = holder.lines().filter(|l| l.contains("past the promise cut") && !l.contains("(0 past it left)")).collect();
        let out = rig.output();
        let (n, worst, mean, over) = iec_delay_errors(&out, &log, m, 0.0);
        let under: u64 = out.iter().map(|i| i.underrun).sum();
        eprintln!(
            "{}: {} samples, told - played: worst {:.2} mean {:.3} frames, {} over a frame; {} frames of underrun; {} promise cuts left pads past the promise{}",
            m.name, n, worst, mean, over, under, left.len(), left.first().map(|l| format!(" ({l})")).unwrap_or_default()
        );
        assert!(n > 50, "{}: {} samples judged", m.name, n);
        if over > 0 || under > 0 || !left.is_empty() {
            fails.push(m.name);
        }
    }
    assert!(fails.is_empty(), "{fails:?}");
}

/// On the box (E-AC-3): one seek was two page generations and two flushes,
/// 435 ms apart, each filling to the floor. After them every delay the
/// player is told is H (δ_prev, here -12 ms) later than what plays, to a
/// frame, as after a single seek
#[test]
fn a_bitstream_seek_in_two_flushes_lands_h_once() {
    let m = MODES.iter().find(|m| m.name == "eac3").unwrap();
    let Some(mut rig) = Rig::new("seek_twice_eac3", &fakes(), CORE).rt() else { return };
    let page = rig.page.display().to_string();
    let (out, log) = rig.client(
        "c",
        &["--device", "yse_hdmi", "--mode", m.name, "--seconds", "4", "--page", &page, "--delta-ms", "-12", "--settle-after", "0.3", "--script", "1.5:gen,1.5:flush,1.93:gen,1.93:flush"],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let core = rig.read("core.log");
    rig.stop();
    assert!(core.contains("settled at delta -12.000 ms"), "{core}");
    let outp = rig.output();
    let t_last = log.events.iter().filter(|e| e.0 == "flush").map(|e| e.2).max().unwrap();
    let t_first = log.events.iter().filter(|e| e.0 == "flush").map(|e| e.2).min().unwrap();
    let h = -12e-3 * m.rate as f64;
    let judge = |keep: &dyn Fn(u64) -> bool, h: f64| {
        let l = ClientLog { samples: log.samples.iter().copied().filter(|s| keep(s.t1)).collect(), opens: log.opens.clone(), ..Default::default() };
        iec_delay_errors(&outp, &l, m, h)
    };
    let before = judge(&|t| t < t_first, 0.0);
    let after = judge(&|t| t > t_last + 100_000_000, h);
    eprintln!("eac3 seek in two flushes: before {before:?}; after (told - played - H) {after:?}; floor lines {:?}", core.lines().filter(|l| l.contains("to the floor")).collect::<Vec<_>>());
    assert!(before.0 > 20 && after.0 > 20);
    assert!(before.1.abs() < 1.0, "{before:?}");
    assert!(after.1.abs() < 1.0, "{after:?}");
}

/// Kodi's sink running with nothing to write (its PLAY and SILENCE loop,
/// which on this device writes no keep-alive of its own, for up to its "keep
/// audio device alive" time; or the source stalling mid-play): the player's
/// underrun. On a bitstream the output carries pause bursts throughout,
/// never the silence fill's zeros, which a receiver does not take as a
/// stream; the xrun is still the player's (EPIPE), and after its recovery
/// every burst plays once, in order
#[test]
fn a_bitstream_that_stops_feeding_while_running_keeps_its_pause_bursts() {
    for m in MODES.iter().filter(|m| matches!(m.name, "mat" | "eac3" | "dtshd" | "ac3")) {
        let Some(r) = run(&format!("starve_{}", m.name), m, 3.0, "1.0:starve:600") else { return };
        let xruns = r.log_text.lines().filter(|l| l.starts_with("# xrun") && l.ends_with("starved")).count();
        eprintln!(
            "{}: starved 600 ms running: xruns {xruns}, {} pause bursts, structure overlaps {} garbage {} gaps over {} (worst {}), underrun {}, bad {}",
            m.name, r.s.pause_bursts, r.s.overlaps, r.s.garbage_bytes, r.s.gaps_over, r.s.worst_gap_excess, r.underrun, r.b.bad_crc
        );
        assert!(xruns >= 1, "{}: the underrun is reported to the player", m.name);
        assert_eq!(r.underrun, 0, "{}: no silence fill inside the stream", m.name);
        assert_eq!((r.s.overlaps, r.s.garbage_bytes, r.s.gaps_over), (0, 0, 0), "{}: pause bursts continuous: {:?}", m.name, r.s);
        // the 600 ms less the client's 200 ms buffer played out first
        assert!(r.s.pause_bursts as f64 * m.rep as f64 >= 0.35 * m.rate as f64, "{}: the starve is pause bursts", m.name);
        assert_eq!(r.b.bad_crc, 0, "{}", m.name);
    }
}

/// The box (29d): Kodi's sink stays open between films and, with nothing to
/// play, running with nothing written; the next film's stream follows on the
/// same PCM (a flush, new content). After a long starve the stream goes on,
/// its delays exact, nothing unacknowledged
#[test]
fn a_bitstream_that_starves_then_flushes_goes_on_on_the_same_pcm() {
    for m in MODES.iter().filter(|m| matches!(m.name, "eac3" | "mat")) {
        let Some(r) = run(&format!("starve_flush_{}", m.name), m, 6.0, "1.0:starve:3000,1.1:flush") else { return };
        let segs = r.log.samples.iter().map(|s| s.seg).max().unwrap_or(0);
        let after = r.log.samples.iter().filter(|s| s.seg == segs).count();
        eprintln!("{}: starve then flush: {} samples after the flush (seg {segs}), underrun {}, gaps over {}", m.name, after, r.underrun, r.s.gaps_over);
        assert!(segs >= 1 && after > 10, "{}: the stream went on after the flush: {}", m.name, r.core_log);
        assert_eq!(r.underrun, 0, "{}", m.name);
    }
}

/// A core tick held 50 ms (test/late_shim.c, once, 1.5 s into an AC-3 stream), past what the
/// DMA and the core ring hold (the lead, and the whole data burst the core writes at once), the tick that grows the lead for it sleeping six holder ticks after it
/// (YSE_CORE_FAULT=relead-slow: its work outlasting the holder's ticks, as on a loaded host).
/// The holder pads a running bitstream with pause bursts when its DMA is under the low water
/// and the core ring empty, up to the start fill: through the stall and the sleep, each pad
/// is at most the start fill the lead had (the stall's own). The lead grown is the pump's
/// frames to fill: the start fill rises once they are committed over it (`starts_follow`).
/// Raised by `relead` at the top of the tick, the holder's pad inside the sleep went up to the
/// new start fill (768 frames, the whole DMA, for 480): 6 ms of pause bursts more in the
/// programme, all of it played that much later, the player told a delay 6 ms short
#[test]
fn a_lead_grown_by_a_stall_pads_a_bitstream_no_further() {
    let m = MODES.iter().find(|m| m.name == "ac3").unwrap();
    // the holder traces its pads (YSE_HOLDER_TRACE: "pad <backend> t <ns> n <frames> ...")
    let holder_trace = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("iec_stall_relead-{}.pads", std::process::id()));
    let _ = std::fs::remove_file(&holder_trace);
    let Some(mut rig) = Rig::new_with_holder_env("iec_stall_relead", &fakes(), CORE, &[("YSE_HOLDER_TRACE", holder_trace.to_str().unwrap())]).rt() else { return };
    let shim = build_dir().join("late_shim.so").display().to_string();
    let at_file = rig.run.join("late_tick_at");
    let at_path = at_file.display().to_string();
    rig.reap_core();
    rig.start_core_env(&[("LD_PRELOAD", &shim), ("YSE_LATE_TICK_US", "50000"), ("YSE_LATE_TICK_AT_FILE", &at_path), ("YSE_CORE_FAULT", "relead-slow")]);
    let watch = {
        let (c_log, at_file) = (rig.writer_file("c.client"), at_file.clone());
        std::thread::spawn(move || {
            let t0 = std::time::Instant::now();
            while t0.elapsed() < std::time::Duration::from_secs(20) {
                let text = std::fs::read_to_string(&c_log).unwrap_or_default();
                if let Some(at) = text.lines().find_map(|l| l.strip_prefix("# first_write ")?.trim().parse::<u64>().ok()) {
                    std::fs::write(&at_file, format!("{}\n", at + 1_500_000_000)).unwrap();
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        })
    };
    let page = rig.page.display().to_string();
    let (out, log) = rig.client("c", &["--device", "yse_hdmi", "--mode", m.name, "--seconds", "4", "--page", &page]);
    watch.join().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let core = rig.read("core.log");
    rig.stop();
    let stall_line = core.lines().find(|l| l.contains("late_shim: a core tick woke")).unwrap_or_else(|| panic!("no stall injected: {core}"));
    let num = |after: &str, before: &str| stall_line.split(after).nth(1).and_then(|r| r.split(before).next()).and_then(|v| v.trim().parse::<u64>().ok()).unwrap();
    // (the shim's instant is where the hold starts)
    let (woke, held_us) = (num("woke at ", " ns"), num("held ", " us"));
    let slept_ms = core.lines().find_map(|l| l.split("fault: the tick slept ").nth(1)?.split(" ms").next()?.parse::<f64>().ok()).unwrap_or_else(|| panic!("the lead did not grow: {core}"));
    let lead_ms = core.lines().find_map(|l| l.split("over the configured ").nth(1)?.split(')').next()?.parse::<f64>().ok()).unwrap();
    // the start fill the lead had: the pipeline target, the lead (yse_shm.h start_frames)
    let start = (lead_ms * m.rate as f64 / 1e3).ceil() as u64;
    let pads: Vec<(u64, u64)> = std::fs::read_to_string(&holder_trace)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let w: Vec<&str> = l.split_whitespace().collect();
            (w.first() == Some(&"pad")).then(|| (w[3].parse().unwrap(), w[5].parse().unwrap()))
        })
        .collect();
    // from the stall to well past the sleep's end and the first writes after it
    let to = woke + held_us * 1000 + ((slept_ms + 30.0) * 1e6) as u64;
    let inside: Vec<(u64, u64)> = pads.iter().copied().filter(|&(t, _)| t + 20_000_000 > woke && t < to).collect();
    eprintln!("stall: woke {woke}, slept {slept_ms:.3} ms, lead {lead_ms:.3} ms (start fill {start}): pads (ms from the wake, frames) {:?}", inside.iter().map(|&(t, n)| ((t as f64 - woke as f64) / 1e6, n)).collect::<Vec<_>>());
    assert!(!inside.is_empty(), "no pause bursts padded in the stall: the case is not made");
    assert!(inside.iter().all(|&(_, n)| n <= start), "a pad past the start fill the lead had ({start} frames): {inside:?}");
    assert!(!core.contains("DEFECT"), "{core}");
    if std::env::var_os("YSE_RIG_KEEP").is_none() {
        let _ = std::fs::remove_file(&holder_trace);
    }
    let _ = log;
}
