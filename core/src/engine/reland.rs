// SPDX-License-Identifier: GPL-2.0-or-later
//! The live re-land (proto 5): a SET that changes the Virtual Sound offset while a stream
//! plays on the renderer route moves its content at once, not at the next seek.
//!
//! H = δ − the offset (landing.rs) is landed once per generation and frozen. When the user
//! changes the offset, the H the stream should have is H' = δ_used − the new offset, δ_used
//! the δ its landing took (the residual the trim works on counts from it, so the trim is not
//! moved). dH = H' − the H in force (the plugin's H, the H of its latest latch, and the shift
//! the re-lands made since) goes in right after the newest frame in the render ring:
//! - later (dH > 0): the ring's last `FADE` frames, not yet released, fade to silence
//!   (binaurald's stop ramp, render::fade_gain), then dH frames of silence;
//! - sooner (dH < 0): the same fade, then the player's next |dH| frames are dropped, taken as
//!   the player writes them (the pump's drop, `skip_to`: c_e moves past them at once);
//! - a bitstream: no fade (its bursts are whole), pause bursts or whole bursts dropped.
//!
//! The told delay never moves: the timeline's hide_shift takes dH in the same publish as the
//! end (e) or the client frame (c_e) that moves by it, so the plugin's exact − hide −
//! hide_shift stays where it was. The next GEN or FLUSH cuts what the re-lands moved and lands
//! the whole H with the offset of that moment, the shift back to 0 from its cut (pump.rs): the
//! seek applies the absolute H once. A LAND that keeps H keeps the shift.
//!
//! The ring's record (yse_shm.h `yse_reland`, kind LIVE) says where: the ring frame the cut is
//! at (the first silence frame, or the first frame after the frames dropped), the frames, and
//! the offset now in force; a renderer switches its own delays on that frame. Landings and a
//! ring's start write records too (LANDING, START), so the offset the feed carries is known
//! for every frame.
//!
//! Nothing else inserts or drops: a SET that does not move the offset, a HELLO, a renderer
//! back after it was lost, a stream on a backend, re-land nothing.

use super::*;
use crate::render::RenderOut;

/// the fade before the cut: binaurald's stop ramp (audio.rs FADE_10MS = RATE / 100,
/// continuity.rs GAP_FADE), the user's decision for every lip-sync cut (README.md, "The live re-land")
pub const FADE_NS: u64 = 10_000_000;

/// what a live re-land did this tick
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Live {
    /// made: dH frames (positive: later) at ring frame `mark`, the ring's last `fade` frames faded
    Done { dh: i64, mark: u64, fade: u64, h_was: i64, h_now: i64 },
    /// not this tick (a latch or a landing's second half pending, a hold, the fade's frames
    /// not in the ring yet, the renderer not past a record 16 back): the next tick tries again
    Wait(&'static str),
    /// none to make (a proto-4 renderer, a stream not landed yet: its landing takes the offset)
    None(&'static str),
}

/// the fade's frames at a rate (rate / 100 at the rates the engine takes, as binaurald's)
pub fn fade_frames(rate: u32) -> u64 {
    (rate as u64 * FADE_NS).div_ceil(1_000_000_000)
}

/// H in frames for δ (ns) and the offset (ns) at a rate, as `Landing::target_frames` rounds it
pub fn h_frames(delta_ns: f64, vs_offset_ns: i64, rate: u32) -> i64 {
    ((delta_ns - vs_offset_ns as f64) * rate as f64 / 1e9).round() as i64
}

/// the offset the content is fed early by, from δ and the H in force (frames): to half a frame
pub fn vs_in_force(delta_ns: f64, h: i64, rate: u32) -> i64 {
    (delta_ns - h as f64 * 1e9 / rate as f64).round() as i64
}

/// The H the plugin counts now: its latest latch's (every latch carries the plugin's H after
/// it), with none pending
pub fn plugin_hide(pump: &Pump, inp: &dyn crate::pump::Input) -> i64 {
    if pump.latch_applied == 0 { 0 } else { inp.latch(pump.latch_applied).hide }
}

/// One live re-land of the stream's render ring to `vs_offset_ns`, if it can be made now.
/// `delta_used`: the δ its landing took (None: not landed yet)
pub fn live(pump: &mut Pump, ro: &mut RenderOut, inp: &dyn crate::pump::Input, delta_used: Option<f64>, vs_offset_ns: i64, renderer_proto: u32) -> Live {
    if renderer_proto < PROTO_RELAND {
        return Live::None("a proto-4 renderer: the offset goes in at the next landing, as before");
    }
    let Some(delta) = delta_used else { return Live::None("not landed yet: its landing takes the offset") };
    if pump.pending_fill.is_some() || inp.latch_seq() != pump.latch_done {
        return Live::Wait("a latch pending");
    }
    if ro.vs.is_some() || ro.hold.is_some() || ro.off_hold || ro.cut_pending || ro.orphan {
        return Live::Wait("held");
    }
    let rate = ro.rate;
    let h_was = plugin_hide(pump, inp) + pump.hide_shift;
    let h_now = h_frames(delta, vs_offset_ns, rate);
    let dh = h_now - h_was;
    // (an offset that moves the content by no whole frame cuts nothing: no record, its slot
    // left to a re-land that moves something)
    if dh == 0 {
        return Live::None("the offset moves the content by no whole frame");
    }
    if !ro.reland_slot_free() {
        return Live::Wait("the renderer not past the record 16 back");
    }
    // the tail is the end of a fade already when nothing was written since the last cut
    let faded = pump.iec || ro.faded_at == Some(ro.core_w);
    let mut fade = 0;
    if !faded {
        let want = fade_frames(rate);
        if crate::pump::Output::fill(ro) < want {
            // the player's next frames into the ring, as far as the fade needs past the release
            pump.step(inp, ro, want);
        }
        // (a ring shorter than the fade: its first frames, at a ring's very start)
        fade = want.min(ro.core_w);
        if crate::pump::Output::fill(ro) < fade || pump.pending_fill.is_some() || inp.latch_seq() != pump.latch_done {
            return Live::Wait("the fade's frames not in the ring yet");
        }
    }
    let mark = ro.core_w;
    if fade > 0 {
        ro.fade_tail(fade);
    }
    if dh > 0 {
        // later: a drop still running gives back what it has not taken, the rest is silence
        let mut ins = dh as u64;
        if let Some(to) = pump.skip_to {
            let back = to.saturating_sub(pump.rd).min(ins);
            pump.c_e -= back;
            pump.skip_to = (to - back > pump.rd).then_some(to - back);
            if pump.skip_to.is_none() {
                pump.c_e = pump.rd;
            }
            ins -= back;
        }
        if ins > 0 {
            pump.write_silence(ins as usize, ro);
            pump.stats.inserted_frames += ins;
        }
        ro.faded_at = Some(ro.core_w);
    } else if dh < 0 {
        // sooner: the player's next |dH| frames, taken as it writes them
        let d = (-dh) as u64;
        let to = pump.skip_to.unwrap_or(pump.rd) + d;
        pump.skip_to = Some(to);
        pump.c_e = to;
        ro.faded_at = Some(ro.core_w);
    }
    pump.hide_shift += dh;
    ro.write_reland(mark, dh, vs_offset_ns, crate::shm::reland::LIVE);
    crate::pump::Output::commit(ro, pump.c_e, pump.generation, pump.latch_applied, None, pump.hide_shift);
    Live::Done { dh, mark, fade, h_was, h_now }
}

/// The δ a stream's landing took (None while it has not landed)
pub fn delta_used(l: &crate::landing::Landing) -> Option<f64> {
    match l.phase {
        crate::landing::Phase::Landed { delta_used_ns, .. } | crate::landing::Phase::Settled { delta_used_ns, .. } => Some(delta_used_ns),
        crate::landing::Phase::Idle => None,
    }
}

/// A landing the pump applied (`Pump::landed`) recorded in the ring (kind LANDING), before any
/// frame from its mark is released: from there the content carries the offset its H lands
/// (δ_prev of the display mode, which the landing takes, against the plugin's H and the shift)
pub fn note_landed(pump: &mut Pump, ro: &mut RenderOut, inp: &dyn crate::pump::Input, delta_ns: f64) -> Option<(u64, i64, i64)> {
    let (seq, mark, count) = pump.landed.take()?;
    let h = inp.latch(seq).hide + pump.hide_shift;
    let vs = vs_in_force(delta_ns, h, ro.rate);
    let lost = ro.write_reland(mark, count, vs, crate::shm::reland::LANDING);
    if lost {
        log!("DEFECT a landing's re-land record overwrote one the renderer had not reached (16 records unread)");
    }
    Some((mark, count, vs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pump::mem::MemIn;
    use crate::route::StreamFormat;
    use crate::shm::{codec, fmt};

    /// a stereo S16 ring and a pump whose landing applied H = `h` (a GEN latch), the
    /// player's frames tagged with their index (left) and 1000 (right)
    fn rig(h: i64, frames: u64) -> (Pump, RenderOut, MemIn) {
        let f = StreamFormat { format: fmt::S16_LE, rate: 48000, channels: 2, iec: false, codec: codec::STEREO_PCM };
        let ro = RenderOut::new(&f, 4, 0, 1, 10_000_000, 20_000_000, PROTO, 1_000_000).unwrap();
        let mut inp = MemIn::new(4);
        let mut b = Vec::new();
        for i in 0..frames {
            b.extend_from_slice(&((i % 30000) as i16 + 1).to_le_bytes());
            b.extend_from_slice(&1000i16.to_le_bytes());
        }
        inp.push(&b);
        inp.add_latch(latch::GEN, 1, 0, h, h);
        let p = Pump::new(4, false, fmt::S16_LE, 2, 48000, codec::STEREO_PCM);
        (p, ro, inp)
    }

    fn left(ro: &RenderOut, k: u64) -> i16 {
        let mut b = [0u8; 4];
        ro.copy(k, 1, &mut b);
        i16::from_le_bytes([b[0], b[1]])
    }

    fn right(ro: &RenderOut, k: u64) -> i16 {
        let mut b = [0u8; 4];
        ro.copy(k, 1, &mut b);
        i16::from_le_bytes([b[2], b[3]])
    }

    /// the landing's GEN applied (cut, then its H after the floor) and `n` frames of content
    fn landed(p: &mut Pump, ro: &mut RenderOut, inp: &MemIn, n: u64) {
        p.step(inp, ro, 0);
        // the renderer took the GEN's cut
        ro.cut_here();
        p.finish_fill(0, ro);
        p.step(inp, ro, n);
    }

    /// Later: the record's mark is the first silence frame, dH frames of silence after the
    /// ring's newest frame, the 10 ms before it faded on binaurald's ramp to its last frame
    /// (the last at a gain of fade_gain(n-1, n)), the player's next frame right after the
    /// silence; the told delay's parts move together (e by dH, the shift by dH)
    #[test]
    fn a_later_offset_inserts_silence_at_the_marked_frame_after_the_fade() {
        let (mut p, mut ro, inp) = rig(0, 48000);
        landed(&mut p, &mut ro, &inp, 2000);
        let (w0, rd0, ce0) = (ro.core_w, p.rd, p.c_e);
        assert!(w0 >= 2000 && rd0 == w0 && ce0 == rd0, "{w0} {rd0} {ce0}");
        // the offset 0 -> -20 ms: the sound 960 frames later
        let r = live(&mut p, &mut ro, &inp, Some(0.0), -20_000_000, PROTO);
        let Live::Done { dh, mark, fade, h_was, h_now } = r else { panic!("{r:?}") };
        assert_eq!((dh, mark, fade, h_was, h_now), (960, w0, 480, 0, 960));
        assert_eq!(ro.core_w, w0 + 960);
        assert_eq!(p.hide_shift, 960);
        assert_eq!(ro.hide_shift, 960, "committed with the frames");
        assert_eq!(p.c_e, ce0, "no client frame moves");
        for k in w0..w0 + 960 {
            assert_eq!((left(&ro, k), right(&ro, k)), (0, 0), "silence at {k}");
        }
        // the fade: the frames before the mark on the ramp, the one before the fade untouched
        assert_eq!(left(&ro, w0 - 481), (w0 - 481) as i16 + 1);
        for k in 0..480u64 {
            let at = w0 - 480 + k;
            let want = (1000.0 * crate::render::fade_gain(k, 480)).round() as i16;
            assert_eq!(right(&ro, at), want, "frame {at} of the fade");
        }
        assert!(right(&ro, w0 - 1).abs() <= 1, "the last faded frame is at the ramp's end");
        // the player's next frame follows the silence
        p.step(&inp, &mut ro, 3000);
        assert_eq!(left(&ro, w0 + 960), rd0 as i16 + 1);
        let (seq, rec) = ro.last_reland().unwrap();
        assert_eq!((seq, rec.mark, rec.count, rec.vs_offset_ns, rec.kind), (1, w0, 960, -20_000_000, crate::shm::reland::LIVE));
    }

    /// Sooner: the record's mark is the first frame after the cut, the player's frames from rd
    /// to rd + |dH| never enter the ring, the client frame after the committed end moves past
    /// them at once (so the told delay's exact falls by |dH| with the shift)
    #[test]
    fn a_sooner_offset_drops_the_players_next_frames_at_the_marked_frame() {
        let (mut p, mut ro, inp) = rig(0, 48000);
        landed(&mut p, &mut ro, &inp, 2000);
        let (w0, rd0) = (ro.core_w, p.rd);
        let r = live(&mut p, &mut ro, &inp, Some(0.0), 20_000_000, PROTO);
        let Live::Done { dh, mark, fade, .. } = r else { panic!("{r:?}") };
        assert_eq!((dh, mark, fade), (-960, w0, 480));
        assert_eq!(p.c_e, rd0 + 960, "c_e past the frames dropped at once");
        assert_eq!(p.hide_shift, -960);
        assert_eq!(ro.core_w, w0, "nothing written");
        p.step(&inp, &mut ro, 3000);
        assert_eq!(left(&ro, w0), (rd0 + 960) as i16 + 1, "the first frame after the cut is the player's frame after the ones dropped");
        assert_eq!(left(&ro, w0 - 481), (w0 - 481) as i16 + 1, "before the fade untouched");
    }

    /// A drop larger than the player has written: taken as it writes, the told delay's c_e at
    /// the drop's end from the start; nothing from inside the drop ever enters the ring
    #[test]
    fn a_drop_larger_than_written_is_taken_as_the_player_writes() {
        let (mut p, mut ro, mut inp) = rig(0, 3000);
        landed(&mut p, &mut ro, &inp, 2000);
        let (w0, rd0) = (ro.core_w, p.rd);
        // 500 ms sooner: 24000 frames, the player has 3000 - rd0 written past rd
        let r = live(&mut p, &mut ro, &inp, Some(0.0), 500_000_000, PROTO);
        assert!(matches!(r, Live::Done { dh: -24000, .. }), "{r:?}");
        assert_eq!(p.c_e, rd0 + 24000);
        p.step(&inp, &mut ro, 3000);
        assert_eq!((ro.core_w, p.rd), (w0, 3000), "what is written is taken, none of it played");
        // the player writes on: the rest of the drop, then content
        let mut b = Vec::new();
        for i in 3000..48000u64 {
            b.extend_from_slice(&((i % 30000) as i16 + 1).to_le_bytes());
            b.extend_from_slice(&1000i16.to_le_bytes());
        }
        inp.push(&b);
        p.step(&inp, &mut ro, 3000);
        assert_eq!(p.skip_to, None);
        assert_eq!(left(&ro, w0), ((rd0 + 24000) % 30000) as i16 + 1);
        assert_eq!(p.c_e, p.rd);
    }

    /// A second change while the first's drop runs: a later one gives back what the drop has
    /// not taken before any silence; a sooner one adds to it. No fade again (the tail is the
    /// first fade's end); the shift sums them
    #[test]
    fn changes_while_a_drop_runs_net_out() {
        let (mut p, mut ro, inp) = rig(0, 3000);
        landed(&mut p, &mut ro, &inp, 2000);
        let (w0, rd0) = (ro.core_w, p.rd);
        assert!(matches!(live(&mut p, &mut ro, &inp, Some(0.0), 500_000_000, PROTO), Live::Done { dh: -24000, .. }));
        p.step(&inp, &mut ro, 3000);
        // back to 400 ms: 4800 frames later, all given back from the drop still to run
        let r = live(&mut p, &mut ro, &inp, Some(0.0), 400_000_000, PROTO);
        assert!(matches!(r, Live::Done { dh: 4800, fade: 0, .. }), "{r:?}");
        assert_eq!(ro.core_w, w0, "no silence: the drop gave it back");
        assert_eq!((p.skip_to, p.c_e), (Some(rd0 + 19200), rd0 + 19200));
        assert_eq!(p.hide_shift, -19200);
        let r = live(&mut p, &mut ro, &inp, Some(0.0), 450_000_000, PROTO);
        assert!(matches!(r, Live::Done { dh: -2400, fade: 0, .. }), "{r:?}");
        assert_eq!((p.skip_to, p.c_e, p.hide_shift), (Some(rd0 + 21600), rd0 + 21600, -21600));
        assert_eq!(ro.last_reland().unwrap().0, 3);
    }

    /// The H in force counts the plugin's H and the shift: a change after a change lands the
    /// new offset against both, so two moves add up to the offset's whole move
    #[test]
    fn the_h_in_force_is_the_plugins_and_the_shift() {
        let (mut p, mut ro, inp) = rig(240, 48000); // landed with H 240 (δ 25 ms, offset 20 ms)
        landed(&mut p, &mut ro, &inp, 2000);
        let d = 25_000_000.0;
        assert!(matches!(live(&mut p, &mut ro, &inp, Some(d), 10_000_000, PROTO), Live::Done { dh: 480, h_was: 240, h_now: 720, .. }));
        p.step(&inp, &mut ro, 3000);
        assert!(matches!(live(&mut p, &mut ro, &inp, Some(d), 30_000_000, PROTO), Live::Done { dh: -960, h_was: 720, h_now: -240, .. }));
        assert_eq!(p.hide_shift, -480);
    }

    /// A GEN or FLUSH cut takes the shift back to 0 in the cut's own commit (the latch's H
    /// whole after it, once); a LAND that keeps H keeps it; one that lands H whole folds it
    #[test]
    fn a_cut_zeroes_the_shift_a_keeping_land_keeps_it_a_whole_land_folds_it() {
        let (mut p, mut ro, mut inp) = rig(0, 48000);
        landed(&mut p, &mut ro, &inp, 2000);
        assert!(matches!(live(&mut p, &mut ro, &inp, Some(0.0), -20_000_000, PROTO), Live::Done { dh: 960, .. }));
        p.step(&inp, &mut ro, 3000);
        // a pause and resume: the plugin keeps H (keep 1, insertion 0)
        let w = p.rd;
        inp.add_latch_keep(latch::LAND, 1, w, 0, 0, true);
        p.step(&inp, &mut ro, 3000);
        assert_eq!(p.latch_applied, 2);
        assert_eq!((p.hide_shift, ro.hide_shift), (960, 960), "a LAND that keeps H keeps the shift");
        // a LAND into another display mode: the plugin lands H 480 whole (insertion 480 - 0)
        let w = p.rd;
        let w_ring = ro.core_w;
        let dropped = p.stats.dropped_frames;
        inp.add_latch_keep(latch::LAND, 1, w, 480, 480, false);
        p.step(&inp, &mut ro, 3000);
        assert_eq!(p.latch_applied, 3);
        assert_eq!(p.hide_shift, 0, "folded");
        assert_eq!(p.landed, Some((3, w_ring, 480 - 960)), "the insertion less the shift: H 480 in force, not 1440");
        assert_eq!(p.stats.dropped_frames, dropped + 480, "480 frames dropped from the player's next");
        assert!(p.rd >= w + 480);
        // the shift again, then a FLUSH: 0 from the cut's commit on
        p.landed = None;
        p.step(&inp, &mut ro, 6000);
        assert!(matches!(live(&mut p, &mut ro, &inp, Some(0.0), -30_000_000, PROTO), Live::Done { dh: 960, .. }));
        assert_eq!(p.hide_shift, 960);
        let w = p.rd;
        inp.add_latch(latch::FLUSH, 1, w, 1440, 1440);
        p.step(&inp, &mut ro, 6000);
        assert!(p.pending_fill.is_some());
        assert_eq!((p.hide_shift, ro.hide_shift), (0, 0), "the cut's commit carries 0");
        let w_cut = ro.core_w;
        p.finish_fill(0, &mut ro);
        assert_eq!(p.landed, Some((4, w_cut, 0)));
        assert_eq!(ro.core_w, w_cut + 1440, "the whole H once, nothing of the shift again");
    }

    /// An offset that moves H by no whole frame (here 10 us at 48 kHz) cuts nothing and writes
    /// no record: a LIVE record of 0 frames took one of the 16 slots a renderer must be past
    #[test]
    fn an_offset_of_no_whole_frame_takes_no_record() {
        let (mut p, mut ro, inp) = rig(0, 48000);
        landed(&mut p, &mut ro, &inp, 2000);
        let (w0, seq0) = (ro.core_w, ro.last_reland().map(|r| r.0));
        let r = live(&mut p, &mut ro, &inp, Some(0.0), 10_000, PROTO);
        assert!(matches!(r, Live::None(_)), "{r:?}");
        assert_eq!((ro.core_w, p.hide_shift, ro.last_reland().map(|r| r.0)), (w0, 0, seq0), "nothing cut, no record");
    }

    /// Nothing re-lands for a proto-4 renderer, nor before the stream's landing, and a latch
    /// pending holds it back to the next tick
    #[test]
    fn a_re_land_waits_for_latches_and_needs_a_proto_5_renderer() {
        let (mut p, mut ro, mut inp) = rig(0, 48000);
        assert!(matches!(live(&mut p, &mut ro, &inp, Some(0.0), 20_000_000, 4), Live::None(_)));
        assert!(matches!(live(&mut p, &mut ro, &inp, None, 20_000_000, PROTO), Live::None(_)));
        assert!(matches!(live(&mut p, &mut ro, &inp, Some(0.0), 20_000_000, PROTO), Live::Wait(_)), "the GEN pending");
        landed(&mut p, &mut ro, &inp, 2000);
        inp.add_latch_keep(latch::LAND, 1, p.rd + 100_000, 0, 0, true);
        assert!(matches!(live(&mut p, &mut ro, &inp, Some(0.0), 20_000_000, PROTO), Live::Wait(_)));
        assert_eq!((p.hide_shift, ro.core_w > 0), (0, true));
    }

    /// The fade needs its 10 ms unreleased: more of the player's frames are taken into the
    /// ring for it; a bitstream has none
    #[test]
    fn the_fade_takes_its_frames_into_the_ring_first() {
        let (mut p, mut ro, inp) = rig(0, 48000);
        landed(&mut p, &mut ro, &inp, 100);
        // released up to the ring's end: nothing unreleased to fade
        ro.release_all_for_test();
        let w0 = ro.core_w;
        assert_eq!(ro.released(), w0);
        let r = live(&mut p, &mut ro, &inp, Some(0.0), -20_000_000, PROTO);
        let Live::Done { mark, fade, .. } = r else { panic!("{r:?}") };
        assert_eq!(fade, 480);
        assert!(mark >= w0 + 480 && mark - 480 >= ro.released(), "faded frames unreleased: mark {mark}, released {}", ro.released());
        assert_eq!(fade_frames(44100), 441);
        assert_eq!(fade_frames(192000), 1920);
    }

    /// The fade's gain is binaurald's ramp: 1 - raised_cosine(k + 1, n + 1), strictly falling
    #[test]
    fn the_fade_is_binaurals_stop_ramp() {
        let n = 480;
        let rc = |x: f64, len: f64| 0.5 - 0.5 * (std::f64::consts::PI * x / len).cos();
        for k in 0..n {
            assert!((crate::render::fade_gain(k, n) - (1.0 - rc((k + 1) as f64, (n + 1) as f64))).abs() < 1e-12);
            if k > 0 {
                assert!(crate::render::fade_gain(k, n) < crate::render::fade_gain(k - 1, n));
            }
        }
    }
}
