// SPDX-License-Identifier: GPL-2.0-or-later
//! The renderer route's pause hold (Virtual Sound).
//!
//! The player's clock stops (the page's speed-0 publish) while a stream it
//! renders plays. On the direct route the stream itself is soft-held; on the
//! renderer route the sound comes out of the renderer's own output (role
//! RENDER), so that is what is held, exactly like a direct stream: the DMA
//! tail past the driver point goes back into the core ring, the carrier
//! plays, the sound stops within a tick of the stop. At the same instant:
//! - the ring releases nothing more of the player's content (`RenderOut::pause`);
//! - the renderer is told PAUSE: it freezes (renders nothing new, reads
//!   nothing, its filter histories, reverb tails and interpolation kept as
//!   they are, its output PCM paused), so no silence goes through it and no
//!   reverb tail is lost; its head tracking goes on;
//! - the player is told its delay on the stopped clock, from the content
//!   frame that was at the renderer's driver point at the stop.
//!
//! At the clock's restart the renderer's held output is placed by the holder
//! as a direct stream's is (its first held frame at the restart's driver
//! point plus what was heard after the stop), the renderer goes on from its
//! frozen state (RESUME), and the ring's release clock and mapping move by
//! the time the clock stood (`RenderOut::unpause`): the renderer is fed as it
//! was before the stop, relative to what it plays, so its output follows its
//! held frames contiguously and the content keeps its place on the clock.
//!
//! The renderer's input made deeper in the hold (YSE_RMSG_DEEPEN: the renderer's
//! capture-paced player turned linked for a second listener, which holds
//! more input): N more frames of the player's content are released to it
//! ahead of what it plays (`RenderOut::deepen`), taken only once the player
//! has written all N past the release (at once if it has, else as it writes
//! in the hold; refused once it writes no more), and granted once all are
//! released. Kodi restarts its clock itself as well as through the timed
//! start (a source run dry, a sync wait, an un-pause not answered in time:
//! patches-yacer 29_15), so the frames must be in the renderer's hand before
//! any restart. The timed start then places the release, the held output and
//! the clock's restart N later than it would have; the player's own restart
//! plays as it comes, the N frames already held. Every content frame is heard
//! where the clock says; the told delay follows from the mapping, N longer
//! once the player filled its ring again. A deepening the hold's end finds
//! not yet granted is withdrawn (its release taken back: the renderer reads
//! nothing in the hold before a grant), so no grant comes after a restart.
//!
//! A cut on the player's stream (a seek, a close) or the session's end ends
//! the hold as a cut: what the renderer's output held never plays, and the
//! renderer route's own re-measurement after a seek takes over (holding the
//! renderer's output there would keep it from running, which that needs).
//! The timed start's un-pause replays the renderer's output history (its
//! RENDER stream's core frames since its last cut): exactly what was heard
//! before the stop, then the held frames, then the renderer from its frozen
//! state.

use super::*;

pub(crate) struct VsHold {
    pub t_stop: u64,
    /// player streams on the renderer route held: (slot, attach id)
    pub players: Vec<(usize, u32)>,
    /// the renderer's own output streams soft-held: (slot, attach id)
    pub outs: Vec<(usize, u32)>,
    /// the renderer's output frame (its client frame) that was at the driver
    /// point at the stop, from its timeline before the hold: where the
    /// release placed it is read back once it took effect (`VsGate`)
    k_stop: Option<KStop>,
    /// frames of the renderer's output heard past its driver point at the
    /// stop (the holder's hold lead: what played before its tail was taken
    /// back), as last read: in ns
    lead_ns: f64,
    /// the holder's pad before the first held frame past that lead (hold_pad), ns: told to the
    /// players while stopped; none once a timed start asked the release ahead (`vs_timed_start`)
    pad_ns: f64,
    timed: bool,
}

/// A release waiting to take effect: the renderer's mappings are read again
/// once the holder has placed its held output and published the output's
/// timeline after that (`RenderOut::open_mapping`)
pub(crate) struct VsGate {
    players: Vec<(usize, u32)>,
    outs: Vec<(usize, u32)>,
    t_stop: u64,
    k_stop: Option<KStop>,
    /// the shift the ring's timing was moved by at the release
    shift: f64,
    /// when every output's release was seen acted on
    acted: u64,
    since: u64,
}

/// The release taken effect (`VsGate`), its place measured again at every tick until the
/// stop's frame plays (`vs_place_tick`). The gate reads where that frame lies on the output's
/// timeline as soon as the release is placed: a timed start's lead-in (500 ms) ahead of the
/// driver point. Run on that far, the holder's line moves with any error in its rate, and the
/// told delay with it, until the frame plays; read again as the frame comes nearer, the line
/// runs on over less and less. A Virtual Sound Off in the lead-in places the player's next
/// frame from the told delay at that tick (vs.rs `off_land`), on the line of that tick too
pub(crate) struct VsPlace {
    players: Vec<(usize, u32)>,
    out: (usize, u32),
    /// the output's cuts at the release: a cut since makes its client frames no place of the stop's
    cuts: u64,
    t_stop: u64,
    k_stop: KStop,
    /// ns after the stop the stop's frame plays at, as the ring's timing has it now
    at: f64,
    /// ns after the stop the release asked it to play at: what `at` is past it is owed
    /// (`RenderOut::placed_again`)
    asked: f64,
}

/// The output frame at the driver point at the stop (`k`), and a point of the line its
/// timeline had then: frame `x0` of the output stream at `t0` (the holder's line, its integer
/// frame at an instant moved back by the fraction); the output's generation then, which `k`
/// counts in
#[derive(Clone, Copy)]
pub(crate) struct KStop {
    k: f64,
    x0: i64,
    t0: u64,
    generation: u32,
}

/// the holder's pointer fit's samples (holder FIT_N, one a tick): its line's slope is read
/// over this many of its ticks
const HOLDER_FIT_TICKS: u64 = 200;

/// The instant (ns after `t_stop`) the stop's output frame plays at, on the output stream's
/// timeline as its holder last published it: its line run on to the frame. The line's own rate
/// is the slope of the holder's fit through the pointer's last HOLDER_FIT_TICKS samples, and
/// the pointer's integer steps beat with the holder's tick: on the rig that slope ran from
/// -20 to +24 ppm of the fake's clock within one lead-in, the stop's frame placed up to 0.6
/// frame off over its 24400 frames. Through the line's point at the stop and its point now, the
/// rate is read over all the time between them (each point to a fraction of a frame, as the
/// line is), which is better once that time is longer than the fit's span. A rate further off
/// the nominal than the holder takes for a clock (1e-3: a stall or a jump between the two
/// points) is none.
///
/// None once the output's client frames count in another generation than at the stop (the
/// renderer prepared it again: an xrun's recovery, a drop): what it held went with it, so the
/// stop's frame never plays, and `c_e` counts from the new generation's start. Read as a place,
/// `k` against it put the stop's frame past all the output ever had: each frame of the holder's
/// silence fill under the empty output moved it a frame later, the ring's timing with it
/// (`vs_place_tick`), and the release clock waited on it at every tick, so the renderer was fed
/// nothing for good (the rig under load 12-06: +801.65 ms, the player's stream never read again)
fn placed(st: *mut Stream, k: KStop, t_stop: u64, holder_tick_ns: u64) -> Option<f64> {
    let t = crate::timeline::Snapshot::read(unsafe { &*st }).filter(|t| t.running && t.ns_per_frame > 0.0 && t.generation == k.generation)?;
    let rate = rd!(st, rate) as f64;
    let span = t.t0_ns.saturating_sub(k.t0);
    let npf = if span > HOLDER_FIT_TICKS * holder_tick_ns && t.x0 > k.x0 {
        let npf = span as f64 / (t.x0 - k.x0) as f64;
        if (npf * rate / 1e9 - 1.0).abs() < 1e-3 { npf } else { t.ns_per_frame }
    } else {
        t.ns_per_frame
    };
    let p = t.e as f64 - (t.c_e as f64 - k.k);
    Some(t.t0_ns as f64 + (p - t.x0 as f64) * npf - t_stop as f64)
}

/// the output's generation now, when it is not the stop's (`placed`: the renderer prepared it
/// again since)
fn started_over(st: *mut Stream, k: KStop) -> Option<u32> {
    crate::timeline::Snapshot::read(unsafe { &*st }).map(|t| t.generation).filter(|&g| g != k.generation)
}

/// a gate not open after this is opened anyway, said (a holder that does
/// not act on a release, its stream gone): the renderer's own mappings then
const GATE_NS: u64 = 200_000_000;

/// how a pause hold ends
#[derive(Clone, Copy, Debug)]
enum End {
    /// the renderer's held output plays again from `t` (the release's place,
    /// a lead-in of `replay` frames of output `rel` first played there)
    Release { why: &'static str, t: u64, replay: Option<(usize, u64)>, land: u64 },
    /// what was held never plays
    Cut { why: &'static str },
    /// the renderer, or its output, went while held (Virtual Sound Off): the
    /// players stay paused at the first frame not heard, for the route to a
    /// backend to replay from there while the clock still stands
    Gone { why: &'static str },
}

impl Engine {
    /// once a tick, before the streams' service
    pub(super) fn vs_hold(&mut self, now: u64) {
        if self.vs_place.is_some() {
            self.vs_place_tick(now);
        }
        if self.vs_gate.is_some() {
            self.vs_gate_tick(now);
        }
        if self.vs.is_some() {
            self.vs_tick(now);
        } else {
            self.vs_begin(now);
        }
    }

    /// the player streams a stop holds on the renderer route: playing, landed
    /// on a running renderer whose latency is measured (a switch or a seek
    /// still measuring it is the route's own hold, which needs the output running)
    fn vs_players(&self, t_stop: u64) -> Vec<(usize, u32)> {
        let mut v: Vec<(usize, u32)> = self
            .streams
            .iter()
            .filter(|(_, c)| {
                let (Some(p), Some(ro)) = (c.pump.as_ref(), c.rout.as_ref()) else { return false };
                let ps = c.input().state();
                c.role == role::PLAYER
                    && t_stop >= c.born_ns
                    && p.rd > 0
                    && p.pending_fill.is_none()
                    && c.switching.is_none()
                    && ro.hold.is_none()
                    && !ro.off_hold
                    && !ro.cut_pending
                    && !ro.orphan
                    && ro.vs.is_none()
                    && !ro.map_blocked
                    && ro.fit.is_some_and(|f| f.running)
                    && ro.settled_off.is_some()
                    && (ps == state::RUNNING || ps == state::PAUSED)
            })
            .map(|(s, c)| (*s, c.id))
            .collect();
        v.sort_unstable();
        v
    }

    /// the renderer's own output streams that play now (each one held)
    fn vs_outs(&self) -> Vec<(usize, u32)> {
        let mut v: Vec<(usize, u32)> = self
            .streams
            .iter()
            .filter(|(s, c)| {
                let i = self.slot(**s).backend.load(Ordering::Acquire) as usize;
                c.role == role::RENDER
                    && c.pump.as_ref().is_some_and(|p| p.rd > 0 && p.pending_fill.is_none())
                    && c.out.is_some()
                    && c.soft.is_none()
                    && c.switching.is_none()
                    && i < MAX_BACKENDS
                    && self.hstate(i) == bstate::RUNNING
            })
            .map(|(s, c)| (*s, c.id))
            .collect();
        v.sort_unstable();
        v
    }

    fn vs_begin(&mut self, now: u64) {
        let Some((t_stop, _, _)) = self.clock_stop else { return };
        if t_stop == self.vs_stop || self.vs_gate.is_some() {
            return;
        }
        // one decision per stop
        self.vs_stop = t_stop;
        let Some(r) = self.renderer.as_ref() else { return };
        if !r.attached || r.lost {
            return;
        }
        let players = self.vs_players(t_stop);
        if players.is_empty() {
            return;
        }
        // a stop before the last release's frame played: this hold tells from the stop
        self.vs_place = None;
        if !r.pauses {
            log!("the clock stopped: the renderer does not pause (no YSE_RFLAG_PAUSES): no pause hold on the renderer route");
            return;
        }
        // The renderer's output on its own device (not the engine's: S/PDIF, the box's
        // headphones): the renderer holds it itself, pausing its device at the PAUSE and going
        // on at the RESUME's instant (as long after it as it paused after the stop). Before, no
        // hold was taken there: the renderer played out what it held and started over at the
        // resume with its lead, the sound late on the clock by it (the box 12-07: the clock
        // stepped +134.7 ms TrueHD, +52.6 ms E-AC-3 after the un-pause)
        let outs = self.vs_outs();
        if outs.is_empty() {
            log!("the clock stopped: the renderer's output is on its own device: the renderer holds it");
        }
        let release_ns = self.cfg.tick_ns + self.cfg.core_late_ns + self.cfg.holder_tick_ns + self.cfg.holder_late_ns;
        // the output frame at the driver point at the stop: its timeline, running,
        // before the hold (published up to a holder tick after the stop: its line
        // taken back to it, which `x_at` does not do)
        let k_stop = outs
            .first()
            .and_then(|o| self.streams.get(&o.0))
            .and_then(|c| crate::timeline::Snapshot::read(unsafe { &*c.st }))
            .filter(|t| t.running && t.ns_per_frame > 0.0)
            .map(|t| KStop { k: t.c_e as f64 - (t.e as f64 - (t.x0 as f64 + (t_stop as f64 - t.t0_ns as f64) / t.ns_per_frame)), x0: t.x0, t0: t.t0_ns, generation: t.generation });
        for &(s, _) in &outs {
            let c = self.streams.get_mut(&s).unwrap();
            let rate = rd!(c.st, rate);
            let (Some(pump), Some(out)) = (c.pump.as_ref(), c.out.as_ref()) else { continue };
            c.soft = Some(Soft { t_stop, paced: crate::pump::PacedHold::new(now, pump.stats.cuts) });
            c.soft_stop = t_stop;
            c.vs_soft = true;
            post_hold(out.be, true, t_stop, (release_ns * rate as u64).div_ceil(1_000_000_000) as u32);
        }
        kick(self.sock.as_raw_fd());
        for &(s, id) in &players {
            let c = self.streams.get_mut(&s).unwrap();
            // what the player had written past what the renderer was released at the stop:
            // its own ring's (not pumped yet) and the render ring's (pumped, not released)
            let (rd, w) = (c.pump.as_ref().unwrap().rd, c.input().wpos());
            if let Some(ro) = c.rout.as_ref() {
                let rate = rd!(c.st, rate).max(1) as f64;
                let (own, render) = (w.saturating_sub(rd), ro.core_w.saturating_sub(ro.released()));
                log!(
                    "stream {s}: at the clock's stop, written past the renderer's release: {:.1} ms ({own} frames in its ring, {render} in the render ring)",
                    (own + render) as f64 * 1e3 / rate
                );
            }
            let cuts = c.pump.as_ref().unwrap().stats.cuts;
            c.rout.as_mut().unwrap().pause(t_stop, now, cuts);
            if let Some(r) = self.renderer.as_ref()
                && !r.send_pause(s as u32, id, t_stop)
            {
                log!("stream {s}: the renderer did not take its PAUSE");
            }
        }
        log!(
            "renderer route: held at the clock's stop, {:.1} ms after it: player stream(s) {:?}, the renderer's output {:?}",
            now.saturating_sub(t_stop) as f64 / 1e6,
            players.iter().map(|p| p.0).collect::<Vec<_>>(),
            outs.iter().map(|p| p.0).collect::<Vec<_>>()
        );
        self.vs = Some(VsHold { t_stop, players, outs, k_stop, lead_ns: 0.0, pad_ns: 0.0, timed: false });
    }

    fn vs_tick(&mut self, now: u64) {
        // the renderer's output heard past the stop, while it is there to read
        let lead = self.vs.as_ref().unwrap().outs.iter().find_map(|&(s, id)| {
            let c = self.streams.get(&s).filter(|c| c.id == id && c.vs_soft)?;
            let be = c.out.as_ref()?.be;
            let rate = rd!(c.st, rate) as f64;
            unsafe {
                ((*be).hold_done.load(Ordering::Acquire) == (*be).hold_seq.load(Ordering::Acquire))
                    .then(|| ((*be).hold_lead.load(Ordering::Acquire) as f64 / 1000.0 * 1e9 / rate, (*be).hold_pad.load(Ordering::Acquire) as f64 / 1000.0 * 1e9 / rate))
            }
        });
        if let Some((l, pad)) = lead {
            let h = self.vs.as_mut().unwrap();
            let pad = if h.timed { 0.0 } else { pad };
            (h.lead_ns, h.pad_ns) = (l, pad);
            // told to each player while stopped: its frames that much later after the restart
            for &(s, id) in &h.players {
                if let Some(p) = self.streams.get_mut(&s).filter(|c| c.id == id).and_then(|c| c.rout.as_mut()).and_then(|ro| ro.vs.as_mut()) {
                    p.pad_ns = pad;
                }
            }
        }
        let h = self.vs.as_ref().unwrap();
        let t_stop = h.t_stop;
        let session_end = self.last_page.is_some_and(|p| !p.session_active);
        let mut end = None;
        for &(s, id) in &h.players {
            let held = self.streams.get(&s).filter(|c| c.id == id).and_then(|c| Some((c, c.pump.as_ref()?, c.rout.as_ref()?.vs?)));
            match held {
                None => end = Some(End::Cut { why: "the player's stream went" }),
                Some((_, p, v)) if p.stats.cuts != v.paced.since_cuts => end = Some(End::Cut { why: "a cut on the player's stream (a seek)" }),
                Some((_, _, v)) if v.paced.overflow && end.is_none() => end = Some(End::Release { why: "the player's content overflowed the ring", t: now, replay: None, land: now }),
                Some((c, _, _)) if c.input().state() == state::DRAINING && end.is_none() => end = Some(End::Release { why: "the player drains", t: now, replay: None, land: now }),
                _ => {}
            }
            if matches!(end, Some(End::Cut { .. })) {
                break;
            }
        }
        if session_end {
            end = Some(End::Cut { why: "the session ended" });
        }
        // Virtual Sound Off while held: the renderer detached, or its output
        // closed (its held output cut with it). The players go to a backend,
        // from the first frame not heard, the clock still stopped
        let renderer_gone = self.renderer.as_ref().is_none_or(|r| !r.attached);
        let out_gone = h.outs.iter().any(|&(s, id)| self.streams.get(&s).is_none_or(|c| c.id != id));
        if end.is_none() && (renderer_gone || out_gone) && h.players.iter().all(|&(s, _)| !self.wants_render(s)) {
            end = Some(End::Gone { why: if renderer_gone { "the renderer detached" } else { "the renderer's output closed" } });
        }
        if end.is_none() {
            if self.clock_stop.is_none_or(|(t, _, _)| t != t_stop) {
                let t = if self.clock_stop.is_none() { self.clock_restart_ns.max(t_stop) } else { now };
                let late = super::fault_late_restart_ns();
                if late > 0 {
                    std::thread::sleep(std::time::Duration::from_nanos(late));
                }
                end = Some(End::Release { why: "the clock restarted", t, replay: None, land: t });
            } else if h.outs.iter().any(|&(s, id)| self.streams.get(&s).is_some_and(|c| c.id == id && c.soft.is_none())) {
                // the renderer's output overflowed its own hold (it wrote on): it plays, so its input goes on
                end = Some(End::Release { why: "the renderer's output hold ended", t: now, replay: None, land: now });
            } else if let Some((seq, crate::shm::start::UNPAUSE)) = self.start_req {
                end = self.vs_timed_start(seq, now);
            }
        }
        if let Some(e) = end {
            self.vs_end(e, now);
        }
    }

    /// The renderer's DEEPEN under the hold: `n` frames more of player stream
    /// `s`'s content released ahead of what the renderer plays. Taken for a
    /// stream this hold holds once the player has written all `n` past the
    /// release (at once if it has; else as it writes, until it writes no
    /// more: then refused), so they are all in the renderer's hand before any
    /// restart, the player's own (Kodi restarts its clock itself after a
    /// source that ran dry, a sync wait, an un-pause the engine did not
    /// answer in time) as well as a timed start. Refused at once (said why)
    /// otherwise. The grant is said once all of it is released
    /// (`vs_deepen_tick`).
    pub(super) fn vs_deepen(&mut self, s: usize, id: u32, n: u64) {
        let held = self.vs.as_ref().is_some_and(|h| h.players.contains(&(s, id)));
        let refuse = |me: &Self, why: &str| {
            log!("stream {s}: the renderer asked {n} frames deeper: refused ({why})");
            if let Some(r) = me.renderer.as_ref() {
                r.send_deepen(s as u32, id, 0, 0);
            }
        };
        let Some(c) = self.streams.get_mut(&s).filter(|c| c.id == id) else { return refuse(self, "no such stream") };
        let Some(ro) = c.rout.as_mut().filter(|ro| held && ro.vs.is_some()) else { return refuse(self, "outside the pause hold") };
        let p = ro.vs.unwrap();
        let why = if n == 0 {
            Some("nothing asked")
        } else if p.deepen_ask > 0 || p.deepen > 0 {
            Some("one a hold")
        } else if n + ro.core_w.saturating_sub(ro.released()) > ro.ring_frames / 2 {
            Some("more than the render ring keeps")
        } else {
            None
        };
        if let Some(why) = why {
            return refuse(self, why);
        }
        ro.vs.as_mut().unwrap().deepen_ask = n;
        self.vs_deepen_take(s);
    }

    /// A DEEPEN asked of stream `s` taken if the player has written all of it
    /// past the release; refused if it writes no more (its own pause landed,
    /// it drains). Waits otherwise
    fn vs_deepen_take(&mut self, s: usize) {
        let Some(c) = self.streams.get_mut(&s) else { return };
        let id = c.id;
        let rate = rd!(c.st, rate).max(1) as f64;
        let (rd, w, ps) = (c.pump.as_ref().map_or(0, |p| p.rd), c.input().wpos(), c.input().state());
        let Some(ro) = c.rout.as_mut() else { return };
        let Some(n) = ro.vs.map(|p| p.deepen_ask).filter(|&n| n > 0) else { return };
        let written = w.saturating_sub(rd) + ro.core_w.saturating_sub(ro.released());
        if written >= n {
            ro.vs.as_mut().unwrap().deepen_ask = 0;
            ro.deepen(n);
            log!(
                "stream {s}: the renderer's input {n} frames ({:.1} ms) deeper in the pause hold: all of it written past the release ({written} frames), {} released now, the rest taken from the player's ring at once",
                n as f64 * 1e3 / rate,
                n - ro.extra_owed()
            );
        } else if ps != state::RUNNING {
            ro.vs.as_mut().unwrap().deepen_ask = 0;
            log!("stream {s}: the renderer asked {n} frames ({:.1} ms) deeper in the pause hold: refused (the player wrote {written} past the release and writes no more)", n as f64 * 1e3 / rate);
            if let Some(r) = self.renderer.as_ref() {
                r.send_deepen(s as u32, id, 0, 0);
            }
        }
    }

    /// Once a tick, after the streams' service, under the hold: a DEEPEN
    /// waiting taken or refused (`vs_deepen_take`), and a deepening all
    /// released said to the renderer, its grant standing from then on.
    /// --test-deepen-untold (tests): never said in the hold, as a grant that
    /// would have come after the restart (the hold's end withdraws it)
    pub(super) fn vs_deepen_tick(&mut self) {
        let Some(h) = self.vs.as_ref() else { return };
        let players = h.players.clone();
        let untold = self.cfg.test_deepen_untold;
        for (s, id) in players {
            self.vs_deepen_take(s);
            let Some(ro) = self.streams.get_mut(&s).filter(|c| c.id == id).and_then(|c| c.rout.as_mut()) else { continue };
            let Some(p) = ro.vs.filter(|p| p.deepen > 0 && !p.deepen_told) else { continue };
            if ro.extra_owed() > 0 || untold {
                continue;
            }
            ro.vs.as_mut().unwrap().deepen_told = true;
            ro.deepen_stands();
            let to = ro.extra_to();
            log!("stream {s}: the renderer's deepening of {} frames released (to {to}): granted", p.deepen);
            if let Some(r) = self.renderer.as_ref() {
                r.send_deepen(s as u32, id, p.deepen, to);
            }
        }
    }

    /// The hold ends: a DEEPEN still waiting is refused, a deepening not said
    /// to the renderer yet withdrawn (`RenderOut::withdraw`: nothing of it was
    /// read), so a grant never comes after the restart, and nothing moves for
    /// it; one said stands
    fn vs_deepen_end(&mut self, h: &VsHold) {
        for &(s, id) in &h.players {
            let Some(ro) = self.streams.get_mut(&s).filter(|c| c.id == id).and_then(|c| c.rout.as_mut()) else { continue };
            let Some(p) = ro.vs else { continue };
            let refused = if p.deepen_ask > 0 {
                log!("stream {s}: the hold ended with the renderer's DEEPEN waiting: refused");
                true
            } else if p.deepen > 0 && !p.deepen_told {
                if ro.withdraw() {
                    log!("stream {s}: the hold ended before the renderer was told its deepening of {} frames: withdrawn", p.deepen);
                    true
                } else {
                    log!("DEFECT stream {s}: the renderer read its deepening before it was granted: it stands");
                    false
                }
            } else {
                false
            };
            if let Some(p) = ro.vs.as_mut() {
                (p.deepen_ask, p.deepen_told) = (0, true);
            }
            ro.deepen_stands();
            if refused && let Some(r) = self.renderer.as_ref() {
                r.send_deepen(s as u32, id, 0, 0);
            }
        }
    }

    /// ns the timed start places the restart later for the renderer's
    /// deepenings in this hold: the largest of its players'
    fn vs_deepen_ns(&self) -> u64 {
        let Some(h) = self.vs.as_ref() else { return 0 };
        h.players
            .iter()
            .filter_map(|&(s, id)| {
                let c = self.streams.get(&s).filter(|c| c.id == id)?;
                let d = c.rout.as_ref()?.vs.filter(|p| p.deepen_told)?.deepen;
                Some((d as u128 * 1_000_000_000).div_ceil(rd!(c.st, rate).max(1) as u128) as u64)
            })
            .max()
            .unwrap_or(0)
    }

    /// The timed start's un-pause on the renderer route: the renderer's
    /// output goes on from its first held frame (the sound the stop held,
    /// nothing played again), the renderer from its frozen state after it;
    /// the player's clock reads its stop when that frame plays (at_ns, the
    /// release). None until the holder has acted on the hold.
    fn vs_timed_start(&mut self, seq: u32, now: u64) -> Option<End> {
        // (tests: the tick preempted after it read `now`)
        let late = super::fault_late_restart_ns();
        if late > 0 {
            std::thread::sleep(std::time::Duration::from_nanos(late));
        }
        let h = self.vs.as_ref().unwrap();
        let outs: Vec<usize> = h.outs.iter().filter(|&&(s, id)| self.streams.get(&s).is_some_and(|c| c.id == id && c.vs_soft)).map(|p| p.0).collect();
        // (none held on the engine: the renderer's output on its own device, which goes on at
        // the instant answered)
        if outs.is_empty() && !h.outs.is_empty() {
            return None;
        }
        for &s in &outs {
            let be = self.streams[&s].out.as_ref()?.be;
            if unsafe { (*be).hold_done.load(Ordering::Acquire) != (*be).hold_seq.load(Ordering::Acquire) } {
                return None;
            }
        }
        let release_ns = self.cfg.tick_ns + self.cfg.core_late_ns + self.cfg.holder_tick_ns + self.cfg.holder_late_ns;
        // the renderer's deepening: everything N later, the renderer fed meanwhile
        let deeper = self.vs_deepen_ns();
        // the release later by less than a refresh so the clock's stop lands
        // on the display's grid, as the direct route's (engine.rs, the soft
        // hold's timed start): Kodi puts its clock's stop on at_ns and the
        // display draws on its grid. Off it, the picture moved by at_ns's
        // phase against the clock at every pause (on the box, batch 2: 510 ms
        // after an un-pause asked at the same phase each time, 9.5 ms past
        // 12 refreshes of 23.976 Hz; delta_drv -9, -18, -28, -38 ms after
        // four pauses, the audio on the clock)
        let mut t_p = now + release_ns + deeper;
        if let (Some(g), Some(p)) = self.grid() {
            t_p += Self::to_grid(t_p, g, p);
        }
        // asked ahead by the release budget: the holder places the held frames with no pad
        // (hold_pad is for a restart it acts on after it came): told so from here
        let players = self.vs.as_ref().unwrap().players.clone();
        for (s, id) in players {
            if let Some(p) = self.streams.get_mut(&s).filter(|c| c.id == id).and_then(|c| c.rout.as_mut()).and_then(|ro| ro.vs.as_mut()) {
                p.pad_ns = 0.0;
            }
        }
        if let Some(h) = self.vs.as_mut() {
            (h.pad_ns, h.timed) = (0.0, true);
        }
        self.start_answer = Some(crate::shm::StartAnswer { leadin: 0, at_ns: t_p as i64, leadin_ms: 0, ..self.start_blank(seq) });
        log!(
            "renderer route: timed start {seq}: un-pause, nothing replayed: the held output from the release in {:.1} ms, where the clock reads its stop{}",
            (t_p - now) as f64 / 1e6,
            std::fmt::from_fn(|f| if deeper > 0 { write!(f, " (the renderer's deepening: {:.3} ms later)", deeper as f64 / 1e6) } else { Ok(()) })
        );
        Some(End::Release { why: "the timed start", t: t_p, replay: None, land: t_p })
    }

    fn vs_end(&mut self, e: End, now: u64) {
        let Some(h) = self.vs.take() else { return };
        self.vs_deepen_end(&h);
        let (cut, why, t, replay, land) = match e {
            End::Cut { why } => (true, why, now, None, now),
            End::Release { why, t, replay, land } => (false, why, t, replay, land),
            End::Gone { why } => return self.vs_gone(h, why, now),
        };
        for &(s, id) in &h.outs {
            let Some(c) = self.streams.get_mut(&s).filter(|c| c.id == id && c.vs_soft) else { continue };
            c.vs_soft = false;
            if c.soft.take().is_none() {
                continue;
            }
            let w = c.input().wpos();
            let (Some(pump), Some(out)) = (c.pump.as_mut(), c.out.as_mut()) else { continue };
            if cut {
                // what the renderer rendered of content that no longer plays:
                // held in the core ring and the DMA, and what it wrote before
                // it froze that the core has not taken (its output's own ring:
                // dropped as it is taken, before anything it writes from now on).
                // The drop is set before the cut's commit, which then publishes its
                // c_e: the told delay stops counting the dropped frames at once.
                // Committed before it, nothing published them taken (the skip ends
                // with no commit when nothing follows them): a renderer paced by its
                // output (the renderer) whose delay stood over its threshold wrote
                // nothing, the core took nothing, for good
                if w > pump.rd {
                    pump.apply_insert(-((w - pump.rd) as i64), out);
                }
                out.commit(pump.c_e, pump.generation, pump.latch_applied, Some(out.written()), pump.hide_shift);
                pump.stats.cuts += 1;
            }
            match replay {
                Some((r, n)) if r == s => post_hold_replay(out.be, false, t, 0, n),
                // every other output of the renderer goes on where the lead-in's ends
                Some(_) => post_hold(out.be, false, land, 0),
                None => post_hold(out.be, false, t, 0),
            }
        }
        kick(self.sock.as_raw_fd());
        let shift = land as f64 - h.t_stop as f64;
        for &(s, id) in &h.players {
            let Some(c) = self.streams.get_mut(&s).filter(|c| c.id == id) else { continue };
            let Some(ro) = c.rout.as_mut() else { continue };
            if ro.vs.is_none() {
                continue;
            }
            ro.unpause(shift);
            if cut {
                // the cut's own handling (its acknowledgement, the route's re-measurement) reads it
                ro.map_blocked = false;
            } else {
                ro.resume_sent(land as i64);
            }
            if let Some(r) = self.renderer.as_ref() {
                r.send_resume(s as u32, id, land, shift as i64, cut);
            }
        }
        if !cut {
            self.vs_gate = Some(VsGate { players: h.players.clone(), outs: h.outs.clone(), t_stop: h.t_stop, k_stop: h.k_stop, shift, acted: 0, since: now });
        }
        log!(
            "renderer route: {} ({why}), {:.1} ms after the stop; the held output plays again in {:.1} ms",
            if cut { "the pause hold cut" } else { "released" },
            now.saturating_sub(h.t_stop) as f64 / 1e6,
            (land as f64 - now as f64) / 1e6
        );
    }
}

impl Engine {
    /// The hold ends with its renderer gone (`End::Gone`): what the renderer's
    /// output held was cut with it (never heard), and what the player wrote
    /// after the first frame not heard is still in the ring. Each player stays
    /// paused there: the stop's frame moved on by what was heard past it, so
    /// the route to a backend replays from it (vs.rs `off_land`) and the
    /// backend's own soft hold holds it while the clock stands
    fn vs_gone(&mut self, h: VsHold, why: &'static str, now: u64) {
        for &(s, id) in &h.outs {
            if let Some(c) = self.streams.get_mut(&s).filter(|c| c.id == id) {
                c.vs_soft = false;
            }
        }
        for &(s, id) in &h.players {
            let Some(c) = self.streams.get_mut(&s).filter(|c| c.id == id) else { continue };
            let p_rate = rd!(c.st, rate) as f64;
            let Some(ro) = c.rout.as_mut() else { continue };
            if let Some(p) = ro.vs.as_mut() {
                // the renderer's output heard past the stop, in the player's frames
                p.x_stop += h.lead_ns * p_rate / 1e9;
            }
        }
        log!(
            "renderer route: the pause hold ends ({why}), {:.1} ms after the stop; its output was heard {:.2} ms past the stop: the player goes on from there",
            now.saturating_sub(h.t_stop) as f64 / 1e6,
            h.lead_ns / 1e6
        );
    }

    /// the release waiting to take effect (VsGate)
    fn vs_gate_tick(&mut self, now: u64) {
        let tick = self.cfg.holder_tick_ns;
        let g = self.vs_gate.as_mut().unwrap();
        let mut done = true;
        let mut published = true;
        for &(s, id) in &g.outs {
            let Some(c) = self.streams.get(&s).filter(|c| c.id == id) else { continue };
            let Some(out) = c.out.as_ref() else { continue };
            let be = out.be;
            if unsafe { (*be).hold_done.load(Ordering::Acquire) != (*be).hold_seq.load(Ordering::Acquire) } {
                done = false;
            } else if g.acted != 0 {
                published &= crate::timeline::Snapshot::read(unsafe { &*c.st }).is_some_and(|t| t.pub_ns > g.acted && t.running);
            }
        }
        if done && g.acted == 0 {
            g.acted = now_raw_ns();
            return;
        }
        let late = now.saturating_sub(g.since) > GATE_NS;
        if !(done && published) && !late {
            return;
        }
        if late {
            log!("renderer route: the pause hold's release not seen placed in {} ms: the renderer's mappings read again", GATE_NS / 1_000_000);
        }
        let g = self.vs_gate.take().unwrap();
        // Where the release placed the renderer's output: the frame that was at
        // the driver point at the stop now plays at t, the frames from it to
        // the end of its timeline contiguous (held, then the renderer's after
        // them). A release that came late (the restart seen late, a stalled
        // player's publish) was placed later than asked: the ring's timing
        // moves by the difference, so the renderer is fed as before the stop
        // relative to what it plays, and the told delay follows it at once
        let out = g.outs.first().and_then(|&(s, id)| self.streams.get(&s).filter(|c| c.id == id).map(|c| (s, id, c)));
        if let Some((k, gen_now)) = g.k_stop.zip(out.as_ref()).and_then(|(k, (_, _, c))| Some((k, started_over(c.st, k)?))) {
            log!(
                "renderer route: the renderer's output started over before the release was placed (its generation {gen_now}, {} at the stop): what it held went with it, the ring's timing stays where the release asked",
                k.generation
            );
        }
        let measured = g.k_stop.zip(out.as_ref()).and_then(|(k, (_, _, c))| placed(c.st, k, g.t_stop, tick));
        let corr = if late { None } else { measured.map(|m| m - g.shift) };
        if let Some(c) = corr
            && c.abs() > 100_000.0
        {
            log!("renderer route: the release took effect {:+.2} ms from where it was asked: the ring's timing moves with it{}", c / 1e6, if c > 0.0 { ", owed back at 500 ppm" } else { "" });
        }
        // measured again until the stop's frame plays (`VsPlace`)
        let place = (!late)
            .then_some(())
            .and(g.k_stop.zip(measured).zip(out.map(|(s, id, c)| (s, id, c.pump.as_ref().map_or(0, |p| p.stats.cuts)))))
            .map(|((k_stop, at), (s, id, cuts))| VsPlace { players: g.players.clone(), out: (s, id), cuts, t_stop: g.t_stop, k_stop, at, asked: g.shift });
        self.vs_place = place;
        for (s, id) in g.players {
            if let Some(ro) = self.streams.get_mut(&s).filter(|c| c.id == id).and_then(|c| c.rout.as_mut()) {
                // (a renderer's output on its own device: the renderer says it, `take_resumed`)
                if let Some(c) = corr {
                    ro.release_placed(c, now, "the release placed where its stop frame was measured to play");
                }
                ro.open_mapping();
            }
        }
    }

    /// the release's place measured again (`VsPlace`): the ring's timing moves by what the
    /// measure moved since, so the told delay follows it; done once the stop's frame plays
    fn vs_place_tick(&mut self, now: u64) {
        let tick = self.cfg.holder_tick_ns;
        let r = self.vs_place.as_ref().unwrap();
        let (s, id) = r.out;
        let measured = self
            .streams
            .get(&s)
            .filter(|c| c.id == id && c.pump.as_ref().is_some_and(|p| p.stats.cuts == r.cuts))
            .and_then(|c| placed(c.st, r.k_stop, r.t_stop, tick));
        let Some(m) = measured else {
            if let Some(g) = self.streams.get(&s).filter(|c| c.id == id).and_then(|c| started_over(c.st, r.k_stop)) {
                log!("renderer route: the renderer's output started over before the stop's frame played (its generation {g}, {} at the stop): its place is measured no more", r.k_stop.generation);
            }
            self.vs_place = None;
            return;
        };
        let (players, done, was, late) = (r.players.clone(), r.t_stop as f64 + m <= now as f64, r.at - r.asked, m - r.asked);
        for (s, id) in players {
            if let Some(ro) = self.streams.get_mut(&s).filter(|c| c.id == id).and_then(|c| c.rout.as_mut()).filter(|ro| ro.vs.is_none()) {
                ro.placed_again(was, late, now, "the release placed again where its stop frame plays");
            }
        }
        let r = self.vs_place.as_mut().unwrap();
        r.at = m;
        if done {
            self.vs_place = None;
        }
    }
}
