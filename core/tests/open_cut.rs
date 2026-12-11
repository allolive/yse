// SPDX-License-Identifier: GPL-2.0-or-later
//! No cut the core asks of a backend is left undone by its opens and closes. The box (12-05,
//! 08:00:25 and 15:05:17): the renderer's output opened as Kodi's GUI sound began, its prepare 3
//! to 4 ms before the holder finished the backend's open; the core's "a landing waited 2000 ms
//! for its cut (cut_seq N done N-1, backend state 1, cut seen false)", the renderer's prepare and
//! Kodi's both 2006 ms, ended by the core's 2 s net. The cause (reproduced 12-06): a cut asked
//! as the backend was let go, before the open (`a_cut_asked_as_its_backend_is_let_go_holds_no_later_open`).
//! A backend with no PCM has nothing to cut: a cut asked of it then, or of the DMA its open
//! replaces, is done. The other orders are forced too (YSE_HOLDER_FAULT=open-gate: the open
//! held until the core asks for a cut; close-gate: the close taken only once one is asked).
mod common;
use common::*;

fn fakes() -> Vec<Fake> {
    vec![Fake { name: "yfake_a", ppm: 30.0, fifo: 32 }, Fake { name: "yfake_b", ppm: -20.0, fifo: 16 }]
}
const CORE: &[&str] = &["--pcm", "hdmi=yfake_a", "--pcm", "surround71=yfake_b", "--fifo-frames", "hdmi=32", "--fifo-frames", "surround71=16"];
const PCM: &[&str] = &["--device", "yse", "--mode", "pcm", "--format", "s32", "--channels", "2", "--rate", "48000"];

fn said<'a>(logs: &'a [&'a str]) -> Vec<&'a str> {
    logs.iter().flat_map(|l| l.lines()).filter(|l| l.contains("DEFECT") || l.contains("open gate") || l.contains("waited") || l.contains("prepare took") || l.contains("not done") || l.contains("fault:")).collect()
}

/// The box's case: a renderer attached with its output closed, a player starting on the renderer
/// route, the renderer's output opened for it; its backend's open held until the core asks a cut
#[test]
fn a_cut_asked_while_the_renderers_backend_opens_is_done() {
    let Some(mut rig) = Rig::new_with_holder_env("open_cut_render", &fakes(), CORE, &[("YSE_HOLDER_FAULT", "open-gate")]).rt() else { return };
    let mut stub = rig.stub_spawn("r", &["--lead-ms", "10", "--declared-ms", "20", "--paced", "384", "--block", "512", "--quit-after-ms", "5000", "--from-ring"]);
    std::thread::sleep(std::time::Duration::from_millis(500));
    let (out, _log) = rig.client("c", &[PCM, &["--seconds", "1"]].concat());
    let _ = stub.wait();
    let (core, holder) = (rig.read("core.log"), rig.read("holder.log"));
    rig.stop();
    eprintln!("the renderer's backend's open held for a cut: {:#?}", said(&[&core, &holder]));
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(holder.contains("open gate: cut_seq"), "the open never held: {holder}");
    // the case in question: the player on the renderer route, the renderer's output the open held
    assert!(core.contains("stream 0: on the renderer route"), "the player never reached the renderer: {core}");
    assert!(!core.lines().any(|l| l.starts_with("core:") && (l.contains("waited") || l.contains("untaken"))), "a cut asked while the backend opened left undone: {core}");
}

/// A plain player's first stream, its backend's open held the same way
#[test]
fn a_cut_asked_while_a_players_backend_opens_is_done() {
    let Some(mut rig) = Rig::new_with_holder_env("open_cut_player", &fakes(), CORE, &[("YSE_HOLDER_FAULT", "open-gate")]).rt() else { return };
    let (out, _log) = rig.client("c", &[PCM, &["--seconds", "1"]].concat());
    let (core, holder) = (rig.read("core.log"), rig.read("holder.log"));
    rig.stop();
    eprintln!("a player's backend's open held for a cut: {:#?}", said(&[&core, &holder]));
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(holder.contains("open gate: cut_seq"), "the open never held: {holder}");
    assert!(!core.lines().any(|l| l.starts_with("core:") && (l.contains("waited") || l.contains("untaken"))), "a cut asked while the backend opened left undone: {core}");
}

/// Renderer outputs opened and closed in turn under a player (the box: the daemon's output
/// closed idle, opened again at the next GUI sound): what each reopen of the backend finds
#[test]
fn renderer_outputs_in_turn_leave_no_cut_undone() {
    let Some(mut rig) = Rig::new("open_cut_turns", &fakes(), CORE).rt() else { return };
    for k in 0..6 {
        let mut stub = rig.stub_spawn(&format!("r{k}"), &["--lead-ms", "10", "--declared-ms", "20", "--paced", "384", "--block", "512", "--quit-after-ms", "1500", "--from-ring"]);
        std::thread::sleep(std::time::Duration::from_millis(300));
        let (out, _log) = rig.client(&format!("c{k}"), &[PCM, &["--seconds", "0.5"]].concat());
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let _ = stub.wait();
        std::thread::sleep(std::time::Duration::from_millis(4000));
    }
    let (core, holder) = (rig.read("core.log"), rig.read("holder.log"));
    rig.stop();
    let opens: Vec<&str> = holder.lines().filter(|l| l.contains(" open ") || l.contains("not done")).collect();
    eprintln!("renderer outputs in turn: {opens:#?}\n{:#?}", said(&[&core, &holder]));
    assert!(core.matches("on the renderer route (").count() >= 6, "each player on the renderer route: {core}");
    assert!(!holder.contains("not done"), "{holder}");
    assert!(!core.contains("waited") && !core.contains("untaken"), "{core}");
}

/// The box's cycle with the player page: the renderer attached, a player session (the page says
/// it active, then over at the close, as Kodi's OnStop), the renderer's output closed after it
/// (the box's daemon at its idle close), the backend let go with the session; then the next.
#[test]
fn renderer_output_cycles_with_sessions_leave_no_cut_undone() {
    let Some(mut rig) = Rig::new("open_cut_sessions", &fakes(), CORE).rt() else { return };
    let page = rig.page.to_str().unwrap().to_string();
    for k in 0..8 {
        let mut stub = rig.stub_spawn(&format!("r{k}"), &["--lead-ms", "10", "--declared-ms", "20", "--paced", "384", "--block", "512", "--quit-after-ms", "1500", "--from-ring"]);
        std::thread::sleep(std::time::Duration::from_millis(300));
        let (out, _log) = rig.client(&format!("c{k}"), &[PCM, &["--seconds", "0.5", "--page", &page, "--end-session"]].concat());
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let _ = stub.wait();
        std::thread::sleep(std::time::Duration::from_millis(1500));
    }
    let (core, holder) = (rig.read("core.log"), rig.read("holder.log"));
    rig.stop();
    let opens: Vec<&str> = holder.lines().chain(core.lines()).filter(|l| l.contains(" open ") || l.contains("not done") || l.contains("carrier released")).collect();
    eprintln!("renderer output cycles: {opens:#?}\n{:#?}", said(&[&core, &holder]));
    assert!(core.matches("on the renderer route (").count() >= 8, "each player on the renderer route: {core}");
    assert!(!holder.contains("not done"), "{holder}");
    assert!(!core.contains("waited") && !core.contains("untaken"), "{core}");
}

/// The same cycles, each backend's close taken only once the core asked it a cut it has not done
/// (YSE_HOLDER_FAULT=close-gate): the close in the tick before the backend's service, its cut
/// never done there; then the next open
#[test]
fn a_cut_asked_as_the_backend_closes_holds_no_later_open() {
    let Some(mut rig) = Rig::new_with_holder_env("open_cut_close", &fakes(), CORE, &[("YSE_HOLDER_FAULT", "close-gate")]).rt() else { return };
    let page = rig.page.to_str().unwrap().to_string();
    for k in 0..4 {
        let mut stub = rig.stub_spawn(&format!("r{k}"), &["--lead-ms", "10", "--declared-ms", "20", "--paced", "384", "--block", "512", "--quit-after-ms", "1500", "--from-ring"]);
        std::thread::sleep(std::time::Duration::from_millis(300));
        let (out, _log) = rig.client(&format!("c{k}"), &[PCM, &["--seconds", "0.5", "--page", &page, "--end-session"]].concat());
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let _ = stub.wait();
        std::thread::sleep(std::time::Duration::from_millis(2500));
    }
    let (core, holder) = (rig.read("core.log"), rig.read("holder.log"));
    rig.stop();
    let seen: Vec<&str> = holder.lines().chain(core.lines()).filter(|l| l.contains(" open ") || l.contains("gate") || l.contains("not done") || l.contains("carrier released")).collect();
    eprintln!("closes gated for a cut: {seen:#?}\n{:#?}", said(&[&core, &holder]));
    assert!(core.matches("on the renderer route (").count() >= 4, "each player on the renderer route: {core}");
    assert!(holder.contains("close gate"), "{holder}");
    assert!(!core.contains("waited") && !core.contains("untaken"), "{core}");
}

/// The renderer's output closed with no player session: its close drops (a DROP latch) and the
/// holder lets its stream go at once (its slot no longer used), the core's STREAM_GONE a tick
/// later. A core tick that read its messages just before the holder's drop then applies the
/// DROP (a cut asked of the backend) and, the backend carrying no stream now, posts its CLOSE in
/// the same tick; the holder takes the CLOSE before its service, the cut never taken. The rig
/// (12-06, the full suite loaded): the next open of that backend took the cut as seen, its
/// cut_done one behind for good, and the next renderer output's landing waited 2000 ms beside
/// "the renderer left a cut untaken": the box's two lines (12-05).
///
/// Left to timing the order came in 1 cycle of 4 in 19 runs of 20 and in none in 1 (the rig,
/// 12-07, this test before it was forced). Forced in every cycle: the core holds the stream's
/// DROP while its backend is open and applies it once the holder has closed it
/// (YSE_CORE_FAULT=drop-after-close), the stream kept in the core that long by its STREAM_GONE
/// sent late (YSE_HOLDER_FAULT=late-gone)
#[test]
fn a_cut_asked_as_its_backend_is_let_go_holds_no_later_open() {
    let Some(mut rig) = Rig::new_with_holder_env("open_cut_late_gone", &fakes(), CORE, &[("YSE_HOLDER_FAULT", "late-gone:100")]).rt() else { return };
    rig.reap_core();
    rig.start_core_env(&[("YSE_CORE_FAULT", "drop-after-close")]);
    let page = rig.page.to_str().unwrap().to_string();
    let mut stub = rig.stub_spawn("r", &["--lead-ms", "10", "--declared-ms", "20", "--paced", "384", "--block", "512"]);
    std::thread::sleep(std::time::Duration::from_millis(300));
    for k in 0..4 {
        let (out, _log) = rig.client(&format!("c{k}"), &[PCM, &["--seconds", "0.4", "--page", &page, "--end-session"]].concat());
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    let _ = stub.kill();
    let _ = stub.wait();
    let (core, holder) = (rig.read("core.log"), rig.read("holder.log"));
    rig.stop();
    let seen: Vec<&str> = holder.lines().chain(core.lines()).filter(|l| l.contains(" open ") || l.contains("fault") || l.contains("carrier released") || l.contains("no PCM")).collect();
    eprintln!("renderer outputs let go, each DROP applied after its backend closed: {seen:#?}\n{:#?}", said(&[&core, &holder]));
    assert!(core.contains("on the renderer route ("), "the players never reached the renderer: {core}");
    assert!(!holder.contains("not done"), "{holder}");
    assert!(!core.contains("waited") && !core.contains("untaken"), "{core}");
    // the order in every cycle: each renderer output's DROP a cut asked of its closed backend
    assert_eq!(core.matches("its DROP applied after backend 0 closed").count(), 4, "{core}");
    assert_eq!(holder.matches("asked with no PCM").count(), 4, "{holder}");
}

/// A backend's first view read after its open found torn (YSE_HOLDER_FAULT=torn-open-view: the
/// core inside a commit there, off its CPU for the holder's whole spin; its first commits to the
/// backend come as the open is answered). The read returns the last consistent view, which the
/// open must have set: zeroed at the open, its cut_seq 0 against the cut the open took as seen
/// was a cut taken up (cut_from 0, cut_done set back to 0), and at the next read the slot's
/// last cut taken up again, its cut_from from the slot's earlier life: the backend's core_r put
/// past everything the core had written there, and it never started (the rig, 12-06)
#[test]
fn a_torn_first_view_after_an_open_takes_no_cut() {
    let Some(mut rig) = Rig::new_with_holder_env("open_cut_torn", &fakes(), CORE, &[("YSE_HOLDER_FAULT", "torn-open-view")]).rt() else { return };
    let page = rig.page.to_str().unwrap().to_string();
    let mut stub = rig.stub_spawn("r", &["--lead-ms", "10", "--declared-ms", "20", "--paced", "384", "--block", "512"]);
    std::thread::sleep(std::time::Duration::from_millis(300));
    for k in 0..3 {
        let (out, _log) = rig.client(&format!("c{k}"), &[PCM, &["--seconds", "0.6", "--page", &page, "--end-session"]].concat());
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    let _ = stub.kill();
    let _ = stub.wait();
    let (core, holder) = (rig.read("core.log"), rig.read("holder.log"));
    rig.stop();
    let torn: Vec<&str> = holder.lines().filter(|l| l.contains("first view after the open torn")).collect();
    eprintln!("first views torn: {torn:#?}\n{:#?}", said(&[&core, &holder]));
    // a reopen of a backend that had cuts: the case in question
    assert!(torn.iter().any(|l| !l.contains("cut_seq 0;")), "no reopen after a cut came: {torn:#?}");
    // every open played: unfixed, the second's core_r went to the first life's last cut_from,
    // past everything the core wrote, and that backend never started (the renderer's output
    // of that player silent)
    let opens = holder.lines().filter(|l| l.contains("backend 0 open ")).count();
    let starts = holder.lines().filter(|l| l.contains("backend 0 started at")).count();
    assert_eq!((opens, starts), (3, 3), "{holder}");
    assert!(!holder.contains("not done") && !holder.contains("DEFECT"), "{holder}");
    assert!(!core.contains("waited") && !core.contains("untaken") && !core.contains("DEFECT"), "{core}");
}

/// A cut the holder takes up and never does (YSE_HOLDER_FAULT=drop-cut: the box's two, 12-05):
/// the core's net ends the landing's wait and says the cuts it asked of the backend, the holder
/// says the cut it left undone with its last cut events; the cut in question in both
#[test]
fn a_cut_left_undone_is_said_by_both_sides_with_what_led_to_it() {
    let Some(mut rig) = Rig::new_with_holder_env("open_cut_undone", &fakes(), CORE, &[("YSE_HOLDER_FAULT", "drop-cut:1")]).rt() else { return };
    let (out, _log) = rig.client("c", &[PCM, &["--seconds", "3"]].concat());
    let (core, holder) = (rig.read("core.log"), rig.read("holder.log"));
    rig.stop();
    eprintln!("a cut left undone: {:#?}", said(&[&core, &holder]));
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let dropped: u32 = holder.lines().find_map(|l| l.split("fault: cut ").nth(1)?.split(' ').next()?.parse().ok()).expect("the fault never dropped a cut");
    let waited = core.lines().find(|l| l.contains("a landing waited")).expect("no landing waited for the cut");
    assert!(waited.contains(&format!("cut_seq {dropped} done {}", dropped - 1)) && waited.contains(&format!("seq {dropped} at -")), "{waited}");
    let undone = holder.lines().find(|l| l.contains("a cut asked and not done")).expect("the holder never said it");
    assert!(undone.contains(&format!("cut_seq {dropped}, seen {dropped}, done {}", dropped - 1)), "{undone}");
    // its events, one to a line after it: the cut taken among them
    let events: Vec<&str> = holder.lines().skip_while(|l| !l.contains("a cut asked and not done")).skip(1).take_while(|l| l.contains(": cut event: ")).collect();
    assert!(events.iter().any(|l| l.contains(": cut event: taken -") && l.contains(&format!("seq {dropped} "))), "{events:#?}");
}
