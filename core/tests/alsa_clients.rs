// SPDX-License-Identifier: GPL-2.0-or-later
//! The plugin under real alsa-lib clients: the Kodi-pattern client
//! (writei, delay, drain, drop, prepare; never snd_pcm_pause), aplay and
//! speaker-test. The reference is what the fake backend played and when.
mod common;
use common::*;

fn fakes() -> Vec<Fake> {
    vec![Fake { name: "yfake_a", ppm: 30.0, fifo: 32 }, Fake { name: "yfake_b", ppm: -20.0, fifo: 16 }]
}
const CORE: &[&str] = &["--pcm", "hdmi=yfake_a", "--pcm", "surround71=yfake_b", "--fifo-frames", "hdmi=32", "--fifo-frames", "surround71=16"];

#[test]
fn the_kodi_pattern_client_gets_an_exact_delay() {
    let Some(mut rig) = Rig::new("kodi_pattern", &fakes(), CORE).rt() else { return };
    let (out, log) = rig.client("c", &["--device", "yse", "--mode", "pcm", "--seconds", "4"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!((log.negative, log.write_errors), (0, 0));
    rig.stop();
    let played = Played::new(&rig.output());
    assert_eq!(played.inner_underrun, 0, "the fake never ran dry inside the stream");
    let e = delay_errors(&played, &log, clamp_of(&log));
    eprintln!("kodi pattern 48 kHz: n {} max {:.3} mean {:+.3}, drain {:.1} ms", e.n, e.max_abs, e.mean, log.drain_ms);
    // the first write reports what the fake measures, and the real fill is at the floor
    let s0 = log.samples.iter().find(|s| s.written > 0).unwrap();
    let g = played.global_of(0, s0.written as u32).unwrap();
    let real = g as f64 - played.driver_at((s0.t1 + s0.t2) as f64 / 2.0);
    eprintln!("first write: told {} real {real:.2} floor {}", s0.delay, floor_of(&log, 0));
    assert!((s0.delay as f64 - real).abs() < 1.0);
    assert!(s0.delay >= floor_of(&log, 0));
    assert!(e.n > 50);
    assert_eq!(e.over_one_frame, 0, "{e:?}");
    // every frame written played, once, in order
    let segs: Vec<_> = played.runs.iter().filter(|r| r.0 == 0).collect();
    assert_eq!(segs.len(), 1, "one contiguous run: {:?}", &played.runs[..played.runs.len().min(5)]);
    assert_eq!(segs[0].1, 0);
    assert_eq!(segs[0].3, 4 * 48000);
}

#[test]
fn aplay_plays_bit_exact() {
    let Some(mut rig) = Rig::new("aplay", &fakes(), CORE).rt() else { return };
    // 1.5 s of a known S16 stereo signal as a wav
    let n = 72000usize;
    let mut pcm = Vec::with_capacity(n * 4);
    for i in 0..n {
        let l = ((i as f64 * 0.031).sin() * 12000.0) as i16;
        let r = ((i as f64 * 0.017).cos() * 9000.0) as i16;
        pcm.extend_from_slice(&l.to_le_bytes());
        pcm.extend_from_slice(&r.to_le_bytes());
    }
    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + pcm.len() as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&48000u32.to_le_bytes());
    wav.extend_from_slice(&(48000u32 * 4).to_le_bytes());
    wav.extend_from_slice(&4u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
    wav.extend_from_slice(&pcm);
    let path = rig.dir.join("in.wav");
    std::fs::write(&path, &wav).unwrap();
    let out = std::process::Command::new("aplay")
        .args(["-q", "-D", "yse"])
        .arg(&path)
        .env("ALSA_CONFIG_PATH", rig.alsa_path())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    rig.stop();
    let data: Vec<u8> = rig.output().iter().flat_map(|i| i.data()).collect();
    let start = data.chunks_exact(4).position(|f| f != [0, 0, 0, 0]).expect("something played") * 4;
    assert!(data.len() >= start + pcm.len(), "all of it played before aplay returned (drain)");
    if data[start..start + pcm.len()] != pcm[..] {
        let k = (0..pcm.len()).find(|&k| data[start + k] != pcm[k]).unwrap();
        panic!("not bit exact from byte {k} (frame {}) of {}", k / 4, pcm.len());
    }
    let after = data[start + pcm.len()..].chunks_exact(4).filter(|f| *f != [0, 0, 0, 0]).count();
    assert_eq!(after, 0, "nothing after it but the carrier");
}

#[test]
fn speaker_test_runs_through_the_plugin() {
    let Some(mut rig) = Rig::new("speaker_test", &fakes(), CORE).rt() else { return };
    let out = std::process::Command::new("timeout")
        .args(["20", "speaker-test", "-D", "yse", "-c", "2", "-r", "48000", "-F", "S16_LE", "-t", "sine", "-l", "1"])
        .env("ALSA_CONFIG_PATH", rig.alsa_path())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    rig.stop();
    let out_i = rig.output();
    let nonzero: usize = out_i.iter().map(|i| i.data().chunks_exact(4).filter(|f| *f != [0, 0, 0, 0]).count()).sum();
    let played = Played::new(&out_i);
    let underrun = played.inner_underrun;
    eprintln!("speaker-test: {nonzero} non-zero frames played, silence fill inside the stream {underrun}");
    // one loop: a sine on each of the 2 channels; speaker-test plays at least a second per channel
    assert!(nonzero >= 2 * 48000, "{nonzero}");
    assert_eq!(underrun, 0);
}

/// Underruns are the player's and are reported as hardware reports them:
/// once its last written frame has played, the next write
/// gets -EPIPE, the player prepares and goes on; the engine pads nothing
/// meanwhile (the backend plays its silence fill), and the delay is exact
/// again after the recovery.
#[test]
fn a_starved_player_gets_an_xrun_as_from_hardware() {
    let Some(mut rig) = Rig::new("xrun", &fakes(), CORE).rt() else { return };
    // 400 ms without a write against a 200 ms buffer
    let (out, log) = rig.client("c", &["--device", "yse", "--mode", "pcm", "--seconds", "3", "--script", "1.0:gap:400"]);
    assert_eq!(out.status.code(), Some(3), "the client saw write errors: {}", String::from_utf8_lossy(&out.stderr));
    rig.stop();
    let played = Played::new(&rig.output());
    assert_eq!(log.xruns.len(), 1, "{:?}", log.xruns);
    let (t_x, written) = log.xruns[0];
    let last = played.global_of(0, written as u32 - 1).expect("the last frame before the gap played");
    let t_last = played.time_of(last).unwrap();
    let gap_end = log.events.iter().find(|e| e.0 == "gap").map(|e| e.2 as f64 + 400e6).unwrap();
    eprintln!(
        "xrun reported {:.2} ms after the last written frame played ({:.2} ms after the gap ended); pads {} frames (after the recovery's prepare), silence fill {}",
        (t_x as f64 - t_last) / 1e6,
        (t_x as f64 - gap_end) / 1e6,
        played.pad_frames,
        played.underrun
    );
    assert!(t_x as f64 >= t_last, "never before the last written frame played");
    // between the last frame played and the xrun, nothing but the silence fill
    let hiding: u64 = played
        .pad_runs
        .iter()
        .filter(|r| r.0 > last && played.time_of(r.0).is_some_and(|t| t < t_x as f64))
        .map(|r| r.1)
        .sum();
    assert_eq!(hiding, 0, "no pads hide the underrun");
    assert!(played.inner_underrun > 0, "the backend ran into its silence fill");
    // exact again after the recovery
    let after = ClientLog { samples: log.samples.iter().copied().filter(|s| s.t1 > t_x).collect(), opens: log.opens.clone(), ..Default::default() };
    let e = delay_errors(&played, &after, clamp_of(&log));
    eprintln!("after the recovery: {e:?}");
    assert!(e.n > 10);
    assert_eq!(e.over_one_frame, 0);
}

/// no holder: the plugin hands the player the card's own PCM (here a file
/// PCM over null, which keeps every frame the player writes, standing for
/// the AML hdmi device), and every client frame goes there, in order
#[test]
fn with_no_holder_the_player_gets_the_cards_own_pcm() {
    let Some(mut rig) = Rig::new("no_holder", &[Fake { name: "yfake_a", ppm: 0.0, fifo: 0 }], &["--pcm", "hdmi=yfake_a"]).rt() else { return };
    rig.reap_core();
    rig.kill_holder();
    let (out, log) = rig.client("c", &["--device", "yse_direct", "--mode", "pcm", "--seconds", "1"]);
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    rig.stop();
    assert!(stderr.contains("client: direct_file ") || stderr.contains("client: yse_direct"), "{stderr}");
    let raw = std::fs::read(rig.run.join("direct.raw")).unwrap();
    let fb = 4;
    let tags: Vec<u32> = raw.chunks_exact(fb).map(|f| u32::from_le_bytes([f[0], f[1], f[2], f[3]])).collect();
    let written = log.samples.iter().map(|s| s.written).max().unwrap_or(0);
    // the client's content: 0x80 | seg << 24 | index (test/yse_kodi_client.c)
    let in_order = tags.iter().enumerate().all(|(i, &v)| v == 0x8000_0000 | i as u32);
    eprintln!("no holder: {} frames on the card's own PCM of {written} written, in order {in_order}, {} write errors", tags.len(), log.write_errors);
    assert_eq!(tags.len() as u64, written);
    assert!(in_order);
    assert_eq!(log.write_errors, 0, "{stderr}");
}

/// Kodi lists the AML card's devices by opening them, so one the
/// holder holds drops out of a list made meanwhile. A device change (a sound
/// card's, an ELD's: what makes Kodi list again) while the holder holds the
/// card asks Kodi for a new list once it lets the card go, never before; one
/// while nothing is held asks nothing (the list made then was whole)
#[test]
fn a_device_change_while_the_card_is_held_asks_kodi_to_list_again_once_it_is_let_go() {
    let fakes = [Fake { name: "yfake_a", ppm: 0.0, fifo: 0 }, Fake { name: "yfake_b", ppm: 0.0, fifo: 0 }];
    let Some(mut rig) = Rig::new("devchange", &fakes, &["--pcm", "hdmi=yfake_a", "--pcm", "surround71=yfake_b"]).rt() else { return };
    let uevent = rig.dir.join("uevent");
    let ue = uevent.display().to_string();
    rig.reap_core();
    rig.kill_holder();
    rig.start_holder_env(&[("YSE_HOLDER_UEVENT", &ue)]);
    rig.start_core();
    // nothing held: no list owed
    rig.signal_holder(libc::SIGUSR2);
    std::thread::sleep(std::time::Duration::from_millis(100));
    let page = rig.page.display().to_string();
    let mut c = rig.client_spawn("c", &["--device", "yse", "--mode", "pcm", "--seconds", "1.5", "--page", &page, "--end-session"]);
    std::thread::sleep(std::time::Duration::from_millis(600));
    assert!(!uevent.exists(), "nothing asked while nothing was owed");
    rig.signal_holder(libc::SIGUSR2);
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(!uevent.exists(), "never while the card is held");
    assert!(c.wait().unwrap().success(), "{}", rig.read("c.stderr"));
    let t0 = std::time::Instant::now();
    while !uevent.exists() && t0.elapsed() < std::time::Duration::from_secs(5) {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let holder = rig.read("holder.log");
    rig.stop();
    let written = std::fs::read_to_string(&uevent).unwrap_or_default();
    eprintln!("device change: written {written:?} {:.2} s after the player's end", t0.elapsed().as_secs_f64());
    assert_eq!(written, "change\n", "{holder}");
}

/// On the box the AML card offered no channel maps at boot (the TV off: it
/// takes them from the HDMI sink's ELD), the core advertised none, and kept
/// advertising none once the TV was on: Kodi sends 5.1/7.1 in ALSA's order
/// to a card that plays FL FR LFE FC RL RR..., the channels in the wrong
/// speakers. With the fake offering none at start and then some, a 6-channel
/// player opened after the maps appear gets its map set on the card
#[test]
fn channel_maps_the_card_offers_after_the_start_reach_the_player() {
    let fakes = [Fake { name: "yfake_a", ppm: 0.0, fifo: 0 }, Fake { name: "yfake_b", ppm: 0.0, fifo: 0 }];
    let Some(mut rig) = Rig::new("late_maps", &fakes, &["--pcm", "hdmi=yfake_a", "--pcm", "surround71=yfake_b"]).rt() else { return };
    let gate = rig.dir.join("maps");
    let g = gate.display().to_string();
    rig.reap_core();
    rig.kill_holder();
    rig.start_holder_env(&[("YFAKE_CHMAPS_FILE", &g)]);
    // a new holder: a session without caps, as at a boot; the core probes at its start
    rig.start_core();
    let t0 = std::time::Instant::now();
    while !rig.read("core.log").contains("advertising") && t0.elapsed() < std::time::Duration::from_secs(5) {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let before = rig.read("core.log").matches("advertising").count();
    assert!(rig.read("core.log").lines().filter(|l| l.contains("advertising")).last().is_some_and(|l| l.contains(" 0 channel maps")), "{}", rig.read("core.log"));
    std::fs::write(&gate, b"").unwrap();
    let t1 = std::time::Instant::now();
    while rig.read("core.log").matches("advertising").count() <= before && t1.elapsed() < std::time::Duration::from_secs(6) {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let core = rig.read("core.log");
    eprintln!("late maps: {:?} after the card offered them", t1.elapsed());
    assert!(core.lines().filter(|l| l.contains("advertising")).last().is_some_and(|l| !l.contains(" 0 channel maps")), "{core}");
    let (out, _) = rig.client("c", &["--device", "yse", "--mode", "pcm", "--channels", "6", "--seconds", "0.5"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    rig.stop();
    let meta = std::fs::read_to_string(rig.run.join("yfake_a.meta")).unwrap_or_default()
        + &std::fs::read_to_string(rig.run.join("yfake_b.meta")).unwrap_or_default();
    assert!(meta.contains("channels 6"), "the 6-channel map set on the card: {meta}");
}

/// a fresh holder (a session without caps, as at a boot) with the fakes'
/// channel-map behaviour set, and a core that probed at its start
fn maps_rig(test: &str, env: &[(&str, &str)]) -> Option<Rig> {
    let fakes = [Fake { name: "yfake_a", ppm: 0.0, fifo: 0 }, Fake { name: "yfake_b", ppm: 0.0, fifo: 0 }];
    let mut rig = Rig::new(test, &fakes, &["--pcm", "hdmi=yfake_a", "--pcm", "surround71=yfake_b"]).rt()?;
    rig.reap_core();
    rig.kill_holder();
    rig.start_holder_env(env);
    rig.start_core();
    let t0 = std::time::Instant::now();
    while !rig.read("core.log").contains("advertising") && t0.elapsed() < std::time::Duration::from_secs(5) {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    Some(rig)
}

fn metas(rig: &Rig) -> (String, String) {
    let m = |n: &str| std::fs::read_to_string(rig.run.join(format!("{n}.meta"))).unwrap_or_default();
    (m("yfake_a"), m("yfake_b"))
}

/// On the box the AML card's SPDIF-B PCM (`hdmi`) has no channel map control;
/// only TDM-B (`surround71`) offers maps. The core asked the 2-channel map the
/// card offers (TDM-B's) of SPDIF-B at every stereo open, and every one was
/// refused (ENXIO). A map is asked only of a PCM that offers one for its
/// channel count: none of the PCM that offers none, the 6-channel one still
/// set on the PCM that offers it
#[test]
fn a_map_is_asked_only_of_a_pcm_that_offers_one() {
    let Some(mut rig) = maps_rig("maps_own_pcm", &[("YFAKE_NO_CHMAPS", "yfake_a")]) else { return };
    let core = rig.read("core.log");
    assert!(core.lines().filter(|l| l.contains("the card offers")).last().is_some_and(|l| !l.contains(" 0 channel maps")), "{core}");
    for ch in ["2", "6"] {
        let (out, _) = rig.client(&format!("c{ch}"), &["--device", "yse", "--mode", "pcm", "--channels", ch, "--seconds", "0.5"]);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }
    rig.stop();
    let (a, b) = metas(&rig);
    let holder = rig.read("holder.log");
    assert!(a.lines().any(|l| l.starts_with("open ") && l.contains(" ch 2 ")), "the stereo stream on yfake_a: {a}");
    assert!(!a.contains("refused-chmap") && !holder.contains("set_chmap ["), "a map asked of the PCM that offers none:\n{a}\n{holder}");
    assert!(b.lines().any(|l| l.starts_with("chmap ") && l.ends_with(" channels 6")), "the 6-channel map set where it is offered: {b}");
}

/// On the box after a boot the AML card had no channel map control on TDM-B
/// until that PCM's first prepare: the probe found 0 maps, the first 5.1 film
/// played with no map set (the HDMI layout at its default, 2.0), and the maps
/// appeared only after that open. A probe that finds none configures the PCM
/// once and asks again: the maps are advertised from the start, and the first
/// 6-channel player gets its map set
#[test]
fn maps_a_pcm_creates_at_its_first_prepare_are_probed_before_the_first_open() {
    let Some(mut rig) = maps_rig("maps_after_hw", &[("YFAKE_CHMAPS_AFTER_HW", "yfake_a,yfake_b")]) else { return };
    let core = rig.read("core.log");
    let first = core.lines().filter(|l| l.contains("the card offers")).last().unwrap_or_default().to_string();
    assert!(!first.is_empty() && !first.contains(" 0 channel maps"), "the maps at the core's start: {core}");
    let (out, _) = rig.client("c6", &["--device", "yse", "--mode", "pcm", "--channels", "6", "--seconds", "0.5"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    rig.stop();
    let (a, b) = metas(&rig);
    assert!(!a.contains("refused-chmap") && !b.contains("refused-chmap"), "{a}\n{b}");
    assert!(b.lines().any(|l| l.starts_with("chmap ") && l.ends_with(" channels 6")), "the first 6-channel open had its map set: {b}");
}

/// On the box any restart of yse-core under a live holder (the trim switch
/// restarts it) never told systemd it was ready: the session advertised
/// already, so the core skipped its probe and the READY=1 that follows it,
/// and systemd killed it every 10 s. A core started on a session that
/// advertises is ready at once
#[test]
fn a_core_restarted_under_a_live_holder_tells_systemd_it_is_ready() {
    use std::os::unix::net::UnixDatagram;
    let Some(mut rig) = Rig::new("ready_restart", &fakes(), CORE).rt() else { return };
    // abstract: the rig's directory is too long a path for a socket
    use std::os::linux::net::SocketAddrExt;
    let name = format!("yse-ready-test-{}", std::process::id());
    let sock = UnixDatagram::bind_addr(&std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes()).unwrap()).unwrap();
    let path = format!("@{name}");
    sock.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
    rig.reap_core();
    let err = std::process::Stdio::from(std::fs::File::create(rig.dir.join("core2.log")).unwrap());
    rig.start_core_with(&[("NOTIFY_SOCKET", path.as_str())], err);
    let mut buf = [0u8; 64];
    let n = sock.recv(&mut buf).expect("no READY=1 from the restarted core");
    let msg = String::from_utf8_lossy(&buf[..n]).to_string();
    eprintln!("the restarted core told systemd: {msg:?}");
    assert!(msg.contains("READY=1"), "{msg}");
}

/// On the box a yse-core stop (SIGTERM) ended "code=killed, status=9/KILL,
/// Failed with result 'signal'" within 2 ms of the core's own "exit
/// (SIGTERM)": the holder took the closed connection for a core gone and
/// killed it while it was exiting. A core that stops by itself exits cleanly,
/// and the holder keeps the output going (its streams taken once it is gone)
#[test]
fn a_core_stopped_by_sigterm_exits_cleanly() {
    let Some(mut rig) = Rig::new("core_term", &fakes(), CORE).rt() else { return };
    let mut c = rig.client_spawn("c", &["--device", "yse", "--mode", "pcm", "--seconds", "3"]);
    std::thread::sleep(std::time::Duration::from_millis(1200));
    let st = rig.term_core().expect("a core");
    eprintln!("the core ended: {st:?}");
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(st.signal(), None, "killed by a signal: {st:?}");
    assert!(st.success(), "{st:?}");
    // the player goes on: the holder takes the stream
    assert!(c.wait().unwrap().success(), "{}", rig.read("c.stderr"));
    let holder = rig.read("holder.log");
    rig.stop();
    assert!(holder.contains("core gone (disconnected)"), "{holder}");
}
