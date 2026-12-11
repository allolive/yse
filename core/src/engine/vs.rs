// SPDX-License-Identifier: GPL-2.0-or-later
//! The renderer route (Virtual Sound) of a player stream.
//!
//! Each tick the route is reconciled with what is wanted: a player stream
//! goes to the renderer while one is attached that renders its format (PCM
//! always, a bitstream when the renderer decodes its codec), and to a
//! backend otherwise. The renderer's own output (role RENDER) always goes to
//! a backend.
//!
//! Switching keeps the timeline: a content frame is heard at the same
//! instant whichever route plays it, so the player's delay does not jump and
//! nothing in the player corrects. What plays during the switch's gap (the
//! receiver relocks on the new format, accepted) is skipped, never shifted:
//! - to the renderer: the old backend is write-closed and plays out what it
//!   holds; the renderer is given content from the frame its declared
//!   latency places right after the old backend's last frame (the frames in
//!   between are dropped through the pump, as a landing drop);
//! - to a backend: the backend is given content from the render ring's
//!   history from the frame the renderer would have played when the backend
//!   starts, on a unit start; nothing is lost or played twice.

use std::sync::atomic::Ordering;

use super::*;
use crate::render::{self, RenderOut};

/// `core_tl`: the core asks for a stream's timeline (on the renderer route), and the holder
/// says it has let it go. The holder acknowledges at its next publish of the stream, on its one
/// tick thread, so no publish of its own is in flight then; the core publishes from that
/// acknowledgement on, never from a time guessed (Y10: 5 ms, which a holder preempted mid-write
/// for longer under load outlasted, the two writers' sequences interleaved)
pub(super) const CORE_TL_ASKED: u32 = 1;
pub(super) const CORE_TL_OWNED: u32 = 2;
/// the renderer's own output off the engine this long (its backend reopened
/// meanwhile) before its clock is taken for one the trim does not reach
const RENDER_OUT_AWAY_NS: u64 = 2_000_000_000;

/// The timed start's latches on a renderer route's hold: SPOT (the carrier ahead of the first
/// frame, counted from the promise the hold tells) moves its promise later by its insertion; on
/// a timed start's own hold (`Hold::spot`, the core's cut first) the player's GEN, FLUSH and
/// LAND before its first frame keep it too. A GEN or FLUSH cuts: the promise goes to the client
/// frame it leaves next. A SPOT or LAND cuts nothing: the promise moves by its insertion, for
/// the same client frame. Taken from the pump's end for them too, the frame was the one the
/// hold's paced drops had reached (the frames told played since the promise), and the time
/// since the promise was counted twice: frames that would be heard were dropped (review F3).
/// The landing puts that frame on the promise. The ms it moved, when it was kept
fn spot_on_hold(ro: &mut RenderOut, pump: &crate::pump::Pump, inp: &impl crate::pump::Input) -> Option<f64> {
    let h = ro.hold.as_mut()?;
    if h.applied == pump.latch_applied {
        return None;
    }
    let mut q = h.applied.wrapping_add(1);
    let mut spot = 0i64;
    let mut cut = false;
    while (pump.latch_applied.wrapping_sub(q) as i32) >= 0 {
        let l = inp.latch(q);
        match l.kind {
            latch::SPOT => spot += l.insert,
            latch::GEN | latch::FLUSH if h.spot => cut = true,
            latch::LAND if h.spot => spot += l.insert,
            _ => return None,
        }
        q = q.wrapping_add(1);
    }
    let ns = spot.max(0) as f64 * ro.npf;
    h.t0 = (h.t0 as f64 + ns) as u64;
    h.applied = pump.latch_applied;
    if cut {
        h.c_sw = pump.c_e;
    }
    Some(ns / 1e6)
}

impl Engine {
    /// a player stream the attached renderer renders
    pub(super) fn wants_render(&self, s: usize) -> bool {
        let (Some(r), Some(c)) = (self.renderer.as_ref(), self.streams.get(&s)) else { return false };
        let f = c.format();
        // a lost renderer (its socket gone without a BYE: it died) renders nothing: the stream
        // plays direct until a renderer is back, never silence while its content can play
        c.role == role::PLAYER && !r.lost && r.renders(f.iec, f.codec)
    }

    /// the pump's codec for a format (the plugin's codec, else the PCM layout's)
    fn codec_of(f: &StreamFormat) -> u32 {
        if f.iec { f.codec } else if f.channels > 2 { codec::MULTI_CHANNEL_LPCM } else { codec::STEREO_PCM }
    }

    /// the stream's render ring, made off the tick (`RingMaker`): None until it is there (the
    /// callers, `start_render` and `to_render`, come again each tick), or when it failed
    pub(super) fn new_render(&mut self, s: usize) -> Option<RenderOut> {
        let r = self.renderer.as_ref()?;
        let c = self.streams.get(&s)?;
        let mut f = c.format();
        f.codec = Self::codec_of(&f);
        let fb = rd!(c.st, frame_bytes) as usize;
        let ask = render::RingAsk { slot: s as u32, id: c.id, fmt: f, fb, lead_ns: r.lead_ns, declared_ns: r.declared_ns, proto: r.proto, tick_ns: self.cfg.tick_ns };
        let ro = match self.rings.take(ask)? {
            Ok(ro) => ro,
            Err(e) => {
                log!("stream {s}: render ring: {e}");
                return None;
            }
        };
        let r = self.renderer.as_ref()?;
        let c = self.streams.get(&s)?;
        if r.lost {
            // its renderer is lost: the ring runs on silent, and goes to it when it is back
            let mut ro = ro;
            ro.orphan = true;
            return Some(ro);
        }
        // the offset the stream's content carries onto the route (a landing on a backend: none;
        // the next landing or a SET's re-land moves it): its first record
        let mut ro = ro;
        if let (Some(p), Some(d)) = (c.pump.as_ref(), super::reland::delta_used(&c.landing)) {
            let h = super::reland::plugin_hide(p, &c.input()) + p.hide_shift;
            ro.write_reland(0, 0, super::reland::vs_in_force(d, h, ro.rate), crate::shm::reland::START);
        }
        // the page's words on it before the renderer has it: its first read of them is the page's
        crate::engine::say_page(&ro, self.last_page);
        if !r.send_stream(s as u32, c.id, ro.raw_fd()) {
            log!("stream {s}: the renderer did not take its ring");
            return None;
        }
        Some(ro)
    }

    /// the holder handed a stream over for the renderer route
    pub(super) fn start_render(&mut self, s: usize, _now: u64) {
        let Some(mut ro) = self.new_render(s) else { return };
        let c = self.streams.get_mut(&s).unwrap();
        let f = c.format();
        let fb = rd!(c.st, frame_bytes) as usize;
        let mut p = Pump::new(fb, f.iec, f.format, f.channels as usize, f.rate, Self::codec_of(&f));
        // where the holder left it (it published a routeless timeline while it owned it)
        let tl = crate::timeline::Snapshot::read(unsafe { &*c.st }).unwrap_or_default();
        p.rd = unsafe { (*c.st).rpos.load(Ordering::Acquire) };
        p.c_e = tl.c_e;
        p.generation = tl.generation;
        p.latch_done = unsafe { (*c.st).latch_done.load(Ordering::Acquire) };
        p.latch_applied = tl.latch_applied;
        // the live re-lands' shift in force where the holder left it
        p.hide_shift = tl.hide_shift;
        let inp = c.input();
        let mut sum = 0i64;
        let mut q = p.latch_applied.wrapping_add(1);
        while (p.latch_done.wrapping_sub(q) as i32) >= 0 {
            sum += inp.latch(q).insert;
            q = q.wrapping_add(1);
        }
        ro.commit(p.c_e, p.generation, p.latch_applied, None, p.hide_shift);
        p.pending_fill = Some((p.latch_done, Latch { kind: latch::GEN, generation: p.generation, wpos: p.rd, hide: 0, insert: sum, ..Default::default() }));
        // landed from its first frame (the floor and any insertion go in as a GEN latch's): its
        // residual and the audio's displacement count from here, the renderer's clock drift
        // corrected from the start. Its settled δ is the picture's against the player's clock,
        // the display pipeline's whatever route the audio takes, and is learned as on a backend:
        // not in a player session that switched route (the switch's landing, Kodi moving its
        // clock for it), not after a clock step. Never learned here, δ_prev stayed 0
        // on the box with Virtual Sound On (11-30 overnight: 844 landings at 0, "settled at
        // delta -3.934 ms" each time, every start 4.9 to 10.8 ms off until the trim walked it)
        c.stops_at_land = self.clock_stops;
        c.landing.landed_learning(&self.delta, self.last_page.map(|p| p.display_mode).unwrap_or(Landing::MODE_UNKNOWN), !self.route_switched);
        let _ = sum;
        self.render_by_trim = None;
        c.pump = Some(p);
        let declared_ms = ro.declared as f64 * ro.npf / 1e6;
        c.rout = Some(ro);
        c.claim_asked = false;
        c.cut_seen_ns = 0;
        c.last_applied = tl.latch_applied;
        self.slot(s).core_tl.store(CORE_TL_ASKED, Ordering::Release);
        // the latency it counts until the renderer's mapping says when it plays
        log!("stream {s}: on the renderer route (its declared latency {declared_ms:.1} ms)");
    }

    /// a stream on a backend goes to the renderer, mid-stream
    #[allow(clippy::wrong_self_convention)] // a move of the stream, not a conversion
    pub(super) fn to_render(&mut self, s: usize, _now: u64) {
        self.route_switched = true;
        let cur = self.slot(s).backend.load(Ordering::Acquire) as usize;
        // the old backend's tail, read at one instant the promise counts from
        let t_read = now_raw_ns();
        let ahead_old = {
            let c = &self.streams[&s];
            match crate::timeline::Snapshot::read(unsafe { &*c.st }) {
                Some(t) => (t.e as f64 - t.x_at(t_read)).max(0.0),
                None => 0.0,
            }
        };
        let Some(mut ro) = self.new_render(s) else { return };
        let c = self.streams.get_mut(&s).unwrap();
        let pump = c.pump.as_mut().unwrap();
        // the frame after the old backend's last was told for when its tail has
        // played (t0), and the player keeps being told that (publish_held). The
        // renderer is fed silence until its output says when it plays (Hold):
        // then the content starts with the frame told for that instant, what
        // was told for the gap dropped (the told delay stays
        // exact; the receiver relocks at a Virtual Sound switch, the gap falls
        // in the relock). Content on the declared latency instead would be
        // heard by that latency's error until the landing
        let t0 = t_read + (ahead_old * ro.npf) as u64;
        let made = crate::shm::now_raw_ns();
        ro.hold = Some(render::Hold { t0, c_sw: pump.c_e, applied: pump.latch_applied, woke: false, spot: false, since: made, made, stood: None });
        ro.commit(pump.c_e, pump.generation, pump.latch_applied, None, pump.hide_shift);
        // a landing made on the backend is no ring frame's (its START record says what it landed)
        pump.landed = None;
        if let Some(out) = c.out.take() {
            let be = out.be;
            seq_write(unsafe { &(*be).cseq }, || wr!(be, 1u32, write_closed));
        }
        // the timeline asked for before the stream leaves its backend (Y2): routeless with
        // core_tl still 0, a holder tick took the virtual-clock branch and published its own
        // stale values (x0 = e = c_e = rpos, its old generation), standing until the core's
        if self.slot(s).core_tl.load(Ordering::Acquire) == 0 {
            self.slot(s).core_tl.store(CORE_TL_ASKED, Ordering::Release);
        }
        let _ = self.slot(s).backend.compare_exchange(cur as u32, u32::MAX, Ordering::AcqRel, Ordering::Acquire);
        // the trim goes back to nominal: the renderer route's correction starts over from it
        // (render_correction: the trim if the renderer's output is on a route it reaches, else
        // the renderer's rate), decided again
        self.trim.reset();
        self.render_by_trim = None;
        let c = self.streams.get_mut(&s).unwrap();
        c.rout = Some(ro);
        let rate = rd!(c.st, rate);
        log!("stream {s}: to the renderer (backend {cur} plays out {:.1} ms; silence to the renderer until its latency is measured)", ahead_old * 1e3 / rate as f64);
    }

    /// a stream on the renderer goes to a backend: Ok once it is there, else why not yet
    #[allow(clippy::wrong_self_convention)] // a move of the stream, not a conversion
    pub(super) fn to_backend(&mut self, s: usize) -> Result<(), &'static str> {
        // its HDMI copy (engine/beside.rs): its backend and place taken over, or let go first
        match self.beside_handover(s) {
            Some(done) => return done,
            None if self.beside_blocks(s) => return Err("its HDMI copy still lets go of the PCM"),
            None => {}
        }
        self.route_switched = true;
        // the PCM the stream goes to still carries another stream (the
        // renderer's output, closing): one PCM opens once on the box, so wait
        let Some(class) = self.route_for(&self.streams[&s], None) else { return Err("no route for its format") };
        // The renderer gone (its BYE), its output still on the PCM this stream goes to and in
        // this stream's own format: let go of now, make before break. Waiting for its stream to
        // close left it running with nothing written while the renderer tore down (its
        // fade heard, then its player dropped before its PCM closed), the DMA dry under it:
        // 43 to 53 DEFECTs of 64 frames, 57 to 71 ms of the hardware's silence fill, at every
        // Off and restart on the box (12-01). Let go, what it committed plays, and this stream's
        // content follows it in the same DMA at the instant the renderer route told (`off_land`)
        if self.renderer_gone() {
            let key = (class.pcm.clone(), class.format, class.rate, class.channels, class.codec, class.iec as u32);
            let chmap = self.stream_chmap(self.streams[&s].st, self.streams[&s].role);
            for i in 0..MAX_BACKENDS {
                if !matches!(self.hstate(i), bstate::PREPARED | bstate::RUNNING) || name_str(&rd!(self.be(i), pcm)) != class.pcm {
                    continue;
                }
                let Some(k) = self.carriers(i).filter(|&k| k != s) else { continue };
                let out = self.streams.get(&k).is_some_and(|c| c.role == role::RENDER && c.out.is_some() && !c.left);
                if out && self.class_of(i) == key && (class.iec || (rd!(self.be(i), chmap_n) == chmap.0 && rd!(self.be(i), chmap) == chmap.1)) {
                    self.let_render_out_go(k, false, "the player's stream takes its backend over");
                }
            }
        }
        if (0..MAX_BACKENDS).any(|i| {
            matches!(self.hstate(i), bstate::PREPARED | bstate::RUNNING)
                && name_str(&rd!(self.be(i), pcm)) == class.pcm
                && self.carriers(i).is_some_and(|k| k != s)
        }) {
            return Err("its PCM carries another stream");
        }
        // nor may the closed stream's own pump still write to it: its frames would
        // land after the replay (its context goes with the holder's STREAM_GONE)
        if self.streams.values().any(|o| o.slot != s && o.out.as_ref().is_some_and(|b| name_str(&rd!(b.be, pcm)) == class.pcm)) {
            return Err("another stream's pump still writes its PCM");
        }
        // The renderer's output, closed, is held there as a carrier. In the player's own format
        // (and channel map) it is taken over, make before break: the stream goes on that
        // backend (`place` reuses it, ASSIGN numbering the player's frames on it), its first
        // frame placed where the renderer route told it (`off_land`, from the DMA's end of the
        // renderer's last frame; the carrier's pads past it cut), the PCM never closed: no gap,
        // no relock. In another format it goes first (one PCM opens once on the box), then a
        // fresh backend opens: one gap, the PCM reopened and the receiver relocked
        if self.streams[&s].placing.is_none() {
            let key = (class.pcm.clone(), class.format, class.rate, class.channels, class.codec, class.iec as u32);
            let chmap = self.stream_chmap(self.streams[&s].st, self.streams[&s].role);
            let carrier = |k: usize| matches!(self.hstate(k), bstate::PREPARED | bstate::RUNNING) && name_str(&rd!(self.be(k), pcm)) == class.pcm && self.carriers(k).is_none();
            let same = |k: usize| self.class_of(k) == key && (class.iec || (rd!(self.be(k), chmap_n) == chmap.0 && rd!(self.be(k), chmap) == chmap.1));
            let held: Vec<usize> = (0..MAX_BACKENDS).filter(|&k| carrier(k) && !same(k)).collect();
            if !held.is_empty() {
                for k in held {
                    if !self.busy(k) {
                        self.close_later(k);
                    }
                }
                return Err("a carrier in another format holds its PCM, closing");
            }
        }
        // the renderer's output backend in this format, if one is held (taken over by `place`)
        let kept = (0..MAX_BACKENDS).find(|&k| {
            matches!(self.hstate(k), bstate::PREPARED | bstate::RUNNING) && name_str(&rd!(self.be(k), pcm)) == class.pcm && self.carriers(k).is_none() && self.class_of(k) == (class.pcm.clone(), class.format, class.rate, class.channels, class.codec, class.iec as u32)
        });
        let Some(i) = self.place(s) else { return Err("no backend placed") };
        self.trim_route(i);
        let be = self.be(i);
        let c = self.streams.get_mut(&s).unwrap();
        let fb = rd!(c.st, frame_bytes) as usize;
        let mut out = BeOut::new(self.sess_map.ptr, be, fb);
        let pump = c.pump.as_ref().unwrap();
        crate::pump::Output::commit(&mut out, pump.c_e, pump.generation, pump.latch_applied, None, pump.hide_shift);
        c.out = Some(out);
        let ro = c.rout.as_mut().unwrap();
        ro.off_hold = true;
        ro.takeover = kept == Some(i);
        c.no_mbb = false;
        // a re-land not made yet goes with the route (a backend lands no offset)
        c.reland_want = false;
        log!("stream {s}: to backend {i} from the renderer: fed silence until it runs");
        Ok(())
    }

    /// Off, held: the backend is fed silence until it runs (its pointer has an
    /// instant); then its next frame's play time is read from the pointer and
    /// its FIFO, as the holder's driver point counts it, and the replay starts
    /// from the content frame the renderer would have played then. Meanwhile
    /// the player's timeline is the renderer's, run on from its mapping.
    pub(super) fn off_land(&mut self, s: usize, now: u64) {
        let target_ns = self.cfg.tick_ns + self.cfg.core_late_ns;
        let i = self.slot(s).backend.load(Ordering::Acquire) as usize;
        let tl_owned = self.slot(s).core_tl.load(Ordering::Acquire) == CORE_TL_OWNED;
        let c = self.streams.get_mut(&s).unwrap();
        let st = c.st;
        let rate = rd!(st, rate);
        let iec = rd!(st, iec) != 0;
        let (Some(pump), Some(ro), Some(out)) = (c.pump.as_ref(), c.rout.as_ref(), c.out.as_mut()) else { return };
        let be = out.be;
        let (hw, ns) = hw_pair(be);
        let fill_target = (rd!(be, start_frames) as u64).max((2 * target_ns * rate as u64).div_ceil(1_000_000_000));
        // A carrier taken over whose last core frame (the renderer's) has played already: the
        // renderer's output ended before the Off (idle, or a renderer gone early) and its pads
        // play now. Nothing of the renderer's is left to continue: landed as a fresh backend,
        // from core frames of its own in the DMA (silence up to its start fill, the player told
        // the renderer's timeline), never at a told instant already past (the rig, an idle Off:
        // "its next frame plays in -644.99 ms")
        let stale = ro.takeover && ns != 0 && core_pos(be).is_some_and(|(r, end)| end + (out.core_w - r) <= hw);
        if ns == 0 || i >= MAX_BACKENDS || stale {
            // not running yet: silence up to its start fill, the player told the renderer's timeline
            let f = crate::pump::Output::fill(out);
            if f < fill_target {
                pump.write_silence((fill_target - f) as usize, out);
            }
            crate::pump::Output::commit(out, pump.c_e, pump.generation, pump.latch_applied, None, pump.hide_shift);
            if tl_owned {
                // SAFETY: `st` is the stream's page, mapped by its Ctx (`_map`) for as
                // long as the stream is in `streams`; the core is its timeline's only writer
                unsafe { render::publish_timeline(st, ro, now) };
            }
            return;
        }
        // running: where the next core frame goes in the DMA, read steady
        // against the holder's copying (taken and its DMA end move together)
        let p = out.core_w;
        // the pair under the holder's hw_seq (pub_core_pos): a read between its two stores
        // took a new core_r with an old end, the replay that many frames early (Y3). Bounded as
        // every seqlock read on the tick (a holder killed mid-write): not landed this tick then
        let Some(dma) = core_pos(be).map(|(r, end)| end + (p - r)) else { return };
        let m = unsafe { (*be).fifo_live_mframes.load(Ordering::Acquire) };
        let fifo = if m != 0 { m as f64 / 1000.0 } else { rd!(be, fifo_frames) as f64 };
        let npf = 1e9 / rate as f64;
        // the pointer to a fraction (the holder's line), as the timelines count the driver point:
        // the integer pointer is up to a frame short of it, the frame placed that much late
        let (x_hw, ns) = hw_line(be);
        if ns == 0 {
            return;
        }
        let t_next = ns as f64 + (dma as f64 - x_hw + fifo) * npf;
        let fb = ro.fb;
        // the content frame the player was told plays at t_next: the timeline
        // last published to it (render::publish_timeline), not the renderer's
        // fit read again now (it had moved on by up to a frame: the told
        // delay off by that across the switch, the render-switch flake)
        let told = crate::timeline::Snapshot::read(unsafe { &*st }).filter(|t| t.running && t.generation == ro.generation).map(|t| t.x_at(t_next as u64));
        // paused (a pause hold ended by Off, the clock still stopped): from the
        // first frame not heard, nothing skipped, and the backend's own soft
        // hold holds it until the clock runs
        let paused = ro.vs.map(|p| p.x_stop);
        let k_exact = paused.or(told).or_else(|| ro.heard_at(t_next as u64)).unwrap_or(ro.read_pos() as f64);
        // (paused, the first frame not heard is a whole frame, read to the
        // fit's and the hold lead's rounding: the nearest)
        // (taken over, no gap: the frame told for t_next is the nearest, the renderer's last one
        // heard just before it; ceil skipped one whenever the fit put it a fraction under)
        let takeover = ro.takeover;
        let k_first = if paused.is_some() || takeover { k_exact.round() } else { k_exact.ceil() };
        let mut k = (k_first.max(ro.oldest() as f64)) as u64;
        // the frame k was told for t_next + (k - k_exact) frames: so much silence first
        let lead_in = (k as f64 - k_exact).round() as usize;
        if lead_in > 0 {
            pump.write_silence(lead_in, out);
        }
        // a bitstream starts on a unit: silence up to it, so its frames keep their time
        if let Some(u) = ro.unit_at_or_after(k)
            && u > k
            && u < ro.core_w
        {
            pump.write_silence((u - k) as usize, out);
            k = u;
        }
        // the history from k, unit by unit for a bitstream (the backend knows
        // its burst starts), in pieces through one reused buffer: no
        // megabyte allocated and faulted in on the tick
        let mut replayed = 0u64;
        if ro.unit_at_or_after(k) == Some(k) && k < ro.core_w {
            let piece = (65536 / fb).max(1) as u64;
            let mut b = vec![0u8; piece as usize * fb];
            let mut at = k;
            while at < ro.core_w {
                let end = if iec { ro.unit_at_or_after(at + 1).unwrap_or(ro.core_w).min(ro.core_w) } else { (at + piece).min(ro.core_w) };
                let n = (end - at) as usize;
                if b.len() < n * fb {
                    b.resize(n * fb, 0);
                }
                ro.copy(at, n, &mut b[..n * fb]);
                crate::pump::Output::write(out, &b[..n * fb]);
                at = end;
            }
            replayed = ro.core_w - k;
        }
        crate::pump::Output::commit(out, pump.c_e, pump.generation, pump.latch_applied, None, pump.hide_shift);
        let ro = c.rout.take().unwrap();
        ro.close();
        // its ring unmapped off the tick
        let _ = self.reaper.send(Reaped::Render(ro));
        let c = self.streams.get_mut(&s).unwrap();
        let id = c.id;
        if iec {
            // the holder pads this backend with this session's pause bursts
            let c = &self.streams[&s];
            self.write_pad(i, c.pump.as_ref().unwrap());
            if !self.busy(i) {
                self.post(i, op::SETPAD);
            }
        }
        if let Some(r) = self.renderer.as_ref() {
            r.send_gone(s as u32, id);
        }
        self.slot(s).core_tl.store(0, Ordering::Release);
        log!(
            "stream {s}: to backend {i} from the renderer: its next frame plays in {:.2} ms (FIFO {fifo:.1} frames); content {k} from there (told {k_exact:.3}{}; {replayed} frames of history replayed)",
            (t_next - now as f64) / 1e6,
            if takeover { ", its output's backend taken over" } else { "" }
        );
    }

    /// The renderer's output stream gone with its renderer (killed: its socket gone too; or its
    /// BYE and its close together, the close seen first): a player's stream on its route takes
    /// the output's backend over in this tick, as `to_backend` and `off_land` do at an Off,
    /// without waiting a tick for the holder's ASSIGN. Waiting, the output's DMA ran out first:
    /// 38 to 46 frames of the carrier's silence heard on the rig, the content stepping as much. Its first frame goes right after the output's last
    /// committed one, at the instant the renderer route told
    pub(super) fn fast_takeover(&mut self, i: usize, now: u64) {
        if i >= MAX_BACKENDS || !matches!(self.hstate(i), bstate::RUNNING) || self.carriers(i).is_some() || self.busy(i) {
            return;
        }
        let key = self.class_of(i);
        let mut slots = [usize::MAX; MAX_STREAMS];
        let mut n = 0;
        for (&s, c) in &self.streams {
            if c.rout.is_some() && c.out.is_none() && c.pump.is_some() && c.switching.is_none() && c.placing.is_none() && n < MAX_STREAMS {
                slots[n] = s;
                n += 1;
            }
        }
        for &s in &slots[..n] {
            let Some(class) = self.route_for(&self.streams[&s], None) else { continue };
            let chmap = self.stream_chmap(self.streams[&s].st, self.streams[&s].role);
            let be = self.be(i);
            if (class.pcm.clone(), class.format, class.rate, class.channels, class.codec, class.iec as u32) != key
                || !(class.iec || (rd!(be, chmap_n) == chmap.0 && rd!(be, chmap) == chmap.1))
                || self.carriers(i).is_some()
            {
                continue;
            }
            // no ASSIGN: the holder's answer to one marks what its DMA holds as the stream's end
            // (appl_core_end), the carrier's pads written since the output went with it, and
            // they played before this stream's first frame (36 frames on the rig, 1 run in 3).
            // Its frames follow the output's last core frame, the pads past it cut
            self.set_stream_slot(i, s);
            wr!(be, u32::MAX, prev_backend);
            self.slot(s).backend.store(i as u32, Ordering::Release);
            self.route_switched = true;
            self.trim_route(i);
            let c = self.streams.get_mut(&s).unwrap();
            let fb = rd!(c.st, frame_bytes) as usize;
            let mut out = BeOut::new(self.sess_map.ptr, be, fb);
            let pump = c.pump.as_ref().unwrap();
            crate::pump::Output::commit(&mut out, pump.c_e, pump.generation, pump.latch_applied, None, pump.hide_shift);
            c.out = Some(out);
            let ro = c.rout.as_mut().unwrap();
            ro.off_hold = true;
            ro.takeover = true;
            c.no_mbb = false;
            c.reland_want = false;
            log!("stream {s}: to backend {i} from the renderer, gone with its output: taken over at once");
            self.off_land(s, now);
            break;
        }
    }

    /// the renderer's messages, acted on; the deepenings asked returned
    pub(super) fn renderer_events(&mut self) -> Vec<(usize, u32, u64)> {
        let mut deepens = Vec::new();
        let Some(r) = self.renderer.as_mut() else { return deepens };
        // attach and detach act through each stream's reconciliation
        for ev in r.poll() {
            match ev {
                crate::render::Event::Lost => {
                    for c in self.streams.values_mut() {
                        if let Some(ro) = c.rout.as_mut() {
                            ro.orphan = true;
                        }
                    }
                }
                crate::render::Event::Returned => self.render_returned(),
                crate::render::Event::Attached => self.render_outs_back(),
                crate::render::Event::Deepen { slot, id, frames } => deepens.push((slot as usize, id, frames)),
                // the user's lip-sync change: each stream on the renderer route re-lands
                // (engine/reland.rs); a stream elsewhere lands the offset at its next landing
                crate::render::Event::Offset { from, to } => {
                    for (s, c) in self.streams.iter_mut() {
                        if c.rout.is_some() && c.role == role::PLAYER {
                            c.reland_want = true;
                            log!("stream {s}: the Virtual Sound offset {:.3} ms -> {:.3} ms: a live re-land asked", from as f64 / 1e6, to as f64 / 1e6);
                        }
                    }
                }
                _ => {}
            }
        }
        deepens
    }

    /// The renderer's output dropped (its PCM closed) with its renderer's BYE sent: let go, not
    /// cut. A drop cuts what the DMA holds past the driver point, as hardware's does; after a
    /// BYE that is the renderer's last output, which the player's stream continues in the same
    /// DMA (the takeover) or which plays out whole (another format). The BYE and the close come
    /// together (a renderer says BYE and closes its output at once): its message read again
    /// here, a BYE the tick's first read missed was seen after the close, the drop applied and
    /// 38 to 46 frames of the renderer's last output cut, the content skipping as much (the rig,
    /// 4 runs in 5). True when it let go
    pub(super) fn render_out_drops(&mut self, k: usize) -> bool {
        let Some(c) = self.streams.get(&k) else { return false };
        let (Some(p), Some(_)) = (c.pump.as_ref(), c.out.as_ref()) else { return false };
        let inp = c.input();
        let mut q = p.latch_done.wrapping_add(1);
        let mut drop = false;
        while (inp.latch_seq().wrapping_sub(q) as i32) >= 0 {
            drop |= inp.latch(q).kind == latch::DROP;
            q = q.wrapping_add(1);
        }
        if !drop {
            return false;
        }
        if !self.renderer_gone() {
            let d = self.renderer_events();
            self.late_deepens.extend(d);
        }
        if !self.renderer_gone() {
            return false;
        }
        let i = self.slot(k).backend.load(Ordering::Acquire) as usize;
        let cls = if i < MAX_BACKENDS { Some(self.class_of(i)) } else { None };
        let taken = self.streams.values().filter(|p| p.rout.is_some()).any(|p| self.route_for(p, None).is_some_and(|r| Some((r.pcm, r.format, r.rate, r.channels, r.codec, r.iec as u32)) == cls));
        self.let_render_out_go(k, !taken, "its output closed after its BYE: let go, not cut");
        true
    }

    /// the renderer said BYE, or its socket went: nothing renders the player's streams now
    pub(super) fn renderer_gone(&self) -> bool {
        self.renderer.as_ref().is_none_or(|r| !r.attached || r.lost)
    }

    /// The renderer's own output `k` lets go of its backend: what it committed plays, what it
    /// writes after is read and not played (`service_left`). `close`: the backend is
    /// write-closed too, so it plays out what it holds and closes (another format follows: the
    /// gap); else it is held, a carrier the player's stream takes over in the same DMA.
    ///
    /// Soft-held (the pause hold ended with its renderer gone, `vs_gone`): what the hold took
    /// back never plays, so it is cut and the backend's hold released here, as at its close
    /// (`STREAM_GONE`). Let go with the hold standing, the backend stayed held for a stream no
    /// longer on it: the player's stream that took it over posted its own hold onto the one in
    /// force (the holder took no DMA tail back for it), and the release at the restart played
    /// what the renderer's output had held, then the player's stream from its first frame not
    /// heard: 383 to 432 frames twice (the rig, whenever the BYE is read before the close)
    pub(super) fn let_render_out_go(&mut self, k: usize, close: bool, why: &str) {
        let sock = self.sock.as_raw_fd();
        let Some(c) = self.streams.get_mut(&k) else { return };
        let Some(mut out) = c.out.take() else { return };
        c.left = true;
        c.vs_soft = false;
        if c.soft.take().is_some()
            && let Some(p) = c.pump.as_ref()
        {
            let w = out.written();
            crate::pump::Output::commit(&mut out, p.c_e, p.generation, p.latch_applied, Some(w), p.hide_shift);
            post_hold(out.be, false, now_raw_ns(), 0);
            kick(sock);
            log!("stream {k}: let go soft-held: what was held is cut");
        }
        let be = out.be;
        let i = self.slot(k).backend.load(Ordering::Acquire);
        if close {
            seq_write(unsafe { &(*be).cseq }, || wr!(be, 1u32, write_closed));
        }
        let _ = self.slot(k).backend.compare_exchange(i, u32::MAX, Ordering::AcqRel, Ordering::Acquire);
        log!("stream {k}: the renderer's output lets go of backend {i}, its renderer gone: {why}");
    }

    /// A renderer's output whose renderer has gone, still on its backend: at its end it lets go.
    /// The end is its ring empty with the pipeline down to a tick's target (it would run dry
    /// by the holder's next copies): the backend is write-closed then and plays out what it
    /// holds. Nothing it wrote is cut (its fade-out plays whole), and nothing runs dry under it
    /// while its renderer tears down. Not while a player's stream on the renderer route can take
    /// its backend over in its own format (`to_backend`: let go at once, make before break).
    /// True when it let go this tick
    pub(super) fn render_out_ends(&mut self, k: usize) -> bool {
        if !self.renderer_gone() {
            return false;
        }
        let i = self.slot(k).backend.load(Ordering::Acquire) as usize;
        let Some(c) = self.streams.get(&k) else { return false };
        let (Some(out), Some(pump)) = (c.out.as_ref(), c.pump.as_ref()) else { return false };
        if i >= MAX_BACKENDS || c.input().wpos() != pump.rd {
            return false;
        }
        let rate = rd!(c.st, rate);
        if crate::pump::Output::fill(out) > Self::target_frames(&self.cfg, rate) {
            return false;
        }
        // a player's stream that takes this backend over in its format lets it go itself
        let cls = self.class_of(i);
        let taken = self.streams.values().filter(|p| p.rout.is_some()).any(|p| self.route_for(p, None).is_some_and(|r| (r.pcm, r.format, r.rate, r.channels, r.codec, r.iec as u32) == cls));
        if taken {
            return false;
        }
        self.let_render_out_go(k, true, "its last frame written, its backend plays out and closes");
        true
    }

    /// a renderer's output let go of its backend: what it writes is taken and not played, so
    /// its writes and its drain go on (its delay told from what is taken: none held)
    pub(super) fn service_left(&mut self, k: usize) {
        let Some(c) = self.streams.get(&k) else { return };
        let inp = c.input();
        let w = inp.wpos();
        unsafe {
            (*c.st).rpos.store(w, Ordering::Release);
            (*c.st).latch_done.store(inp.latch_seq(), Ordering::Release);
        }
        let notified = unsafe { (*c.st).notified.load(Ordering::Relaxed) };
        if notified != w {
            unsafe { (*c.st).notified.store(w, Ordering::Relaxed) };
            let one = 1u64;
            unsafe { libc::write(c.evfd.as_raw_fd(), &one as *const u64 as *const libc::c_void, 8) };
        }
    }

    /// a renderer attached again: an output of its that was let go is placed again
    pub(super) fn render_outs_back(&mut self) {
        for c in self.streams.values_mut().filter(|c| c.left) {
            c.left = false;
            c.pump = None;
        }
    }

    /// a renderer back after it was lost: each stream on the renderer route
    /// goes to it, reading on from what is released now
    pub(super) fn render_returned(&mut self) {
        let Some(r) = self.renderer.as_ref() else { return };
        for (s, c) in self.streams.iter_mut() {
            let Some(ro) = c.rout.as_mut() else { continue };
            ro.hand_to_returned();
            if !r.send_stream(*s as u32, c.id, ro.raw_fd()) {
                log!("stream {s}: the returned renderer did not take its ring");
            }
        }
    }

    /// The renderer route's correction, decided each tick: the renderer's
    /// output on an AML route the clock trim reaches is the clock the trim
    /// moves (in hardware, the content bit-exact); otherwise the renderer
    /// is asked for a rate and resamples. Changed: the other one starts over
    /// from nominal (the kernel's trim written back to 0)
    fn render_correction(&mut self, now: u64) -> bool {
        // the renderer's output away for a moment (its backend reopened): as it was, for
        // RENDER_OUT_AWAY_NS; a renderer whose output never comes through the engine (a USB
        // DAC) is the renderer's rate from the start
        let reach = match self.render_out_reach() {
            Some(r) => {
                self.render_out_away = None;
                Some(r)
            }
            None if self.render_by_trim == Some(true) => {
                let since = *self.render_out_away.get_or_insert(now);
                (now.saturating_sub(since) < RENDER_OUT_AWAY_NS).then_some(true)
            }
            None => None,
        };
        let by_trim = reach.unwrap_or(false) && self.trim.kernel();
        if self.render_by_trim != Some(by_trim) {
            let was = self.render_by_trim.replace(by_trim);
            if by_trim {
                // its reach as the trim knows it (the renderer's output may have been placed before)
                self.trim.route(true);
            } else if was == Some(true) {
                self.trim.reset();
            }
            for c in self.streams.values_mut() {
                if let Some(ro) = c.rout.as_mut() {
                    ro.speed.reset();
                    ro.ask_rate(0.0);
                }
            }
            log!(
                "renderer route: its output's clock drift {}",
                if by_trim { "goes to the clock trim (its output on a route the trim reaches)" } else { "goes to the renderer's rate (its output on a clock the trim does not reach)" }
            );
        }
        // a kernel trim stood down (it refused its writes): the renderer's rate meanwhile
        by_trim && self.trim.active()
    }

    /// one tick of a stream on the renderer route
    pub(super) fn service_render(&mut self, s: usize, now: u64) {
        let by_trim = self.render_correction(now);
        let page = self.last_page;
        // no renderer to take a cut (detached, or lost): the core takes it
        let renderer_gone = self.renderer.as_ref().is_none_or(|r| !r.attached || r.lost);
        // a renderer that keeps its latency across a cut, PCM or bitstream (`RenderOut::commit`)
        let keeps = self.renderer.as_ref().is_some_and(|r| r.keeps) && !renderer_gone;
        if let Some(ro) = self.streams.get_mut(&s).and_then(|c| c.rout.as_mut()) {
            ro.keeps = keeps;
        }
        if renderer_gone
            && let Some(ro) = self.streams.get_mut(&s).and_then(|c| c.rout.as_mut())
            && ro.cut_pending
        {
            ro.cut_here();
            log!("stream {s}: a cut on the renderer route with no renderer to take it: taken here, the landing goes on");
        }
        // nor a latency to measure: a hold waiting for one would hold the
        // player's stream for ever (its ring full, the player stalled); the
        // content goes on into the ring, at the release clock
        if renderer_gone
            && let Some(ro) = self.streams.get_mut(&s).and_then(|c| c.rout.as_mut())
            && ro.hold.is_some()
        {
            ro.hold = None;
            log!("stream {s}: a hold for the renderer's latency with no renderer: ended, the content goes on");
        }
        // the safety net: a cut the renderer leaves untaken longer than any
        // read takes is a defect (said as one); taken here. Said with the cuts asked
        // of its ring last (`cutlog`) and of the renderer's output backend: on the box
        // (12-05) it came twice beside a landing of the renderer's output that waited
        // as long for its backend's cut
        if let Some(c) = self.streams.get_mut(&s)
            && let (Some(ro), Some(p)) = (c.rout.as_mut(), c.pump.as_ref())
        {
            if p.pending_fill.is_some() && ro.cut_pending {
                if c.fill_wait_ns == 0 {
                    c.fill_wait_ns = now;
                } else if now - c.fill_wait_ns > super::FILL_WAIT_DEFECT_NS {
                    log!(
                        "DEFECT stream {s}: the renderer left a cut untaken {:.0} ms: taken here, the landing goes on; the cuts asked of its ring last: {}",
                        (now - c.fill_wait_ns) as f64 / 1e6,
                        crate::cutlog::said(ro.hdr_addr(), crate::shm::now_raw_ns())
                    );
                    ro.cut_here();
                    c.fill_wait_ns = 0;
                }
            } else {
                c.fill_wait_ns = 0;
            }
        }
        let vs_offset = self.renderer.as_ref().map_or(0, |r| r.vs_offset_ns);
        let renderer_proto = self.renderer.as_ref().map_or(PROTO, |r| r.proto);
        let target_ns = self.cfg.tick_ns + self.cfg.core_late_ns;
        let c = self.streams.get_mut(&s).unwrap();
        let rate = rd!(c.st, rate);
        let mode = page.map(|p| p.display_mode).unwrap_or(Landing::MODE_UNKNOWN);
        let switched = self.route_switched;
        let clock_stop = self.clock_stop;
        let clock_stopped = clock_stop.is_some();
        let clock_stops = self.clock_stops;
        let hide = Landing::target_frames(&self.delta, mode, vs_offset, rate);
        unsafe { (*c.st).hide_next.store(hide, Ordering::Release) };
        let inp = c.input();
        let st = c.st;
        let period = rd!(st, period_frames) as u64;
        let target = (target_ns * rate as u64).div_ceil(1_000_000_000);
        wr!(st, crate::shm::promise_frames(self.cfg.holder_tick_ns, rate), promise_keep);
        if c.rout.as_ref().is_some_and(|r| r.off_hold) {
            return self.off_land(s, now);
        }
        // HDMI alongside (engine/beside.rs): the player's frames copied before the pump takes them
        self.beside_tee(s);
        let tl_owned = self.slot(s).core_tl.load(Ordering::Acquire) == CORE_TL_OWNED;
        // the run dry under the renderer's output told up to now, before its mapping is read
        self.render_out_gaps();
        let c = self.streams.get_mut(&s).unwrap();
        let (Some(pump), Some(ro)) = (c.pump.as_mut(), c.rout.as_mut()) else { return };
        ro.read_mapping(now);
        // a latch applied (a seek, a new generation) while held: the promise
        // the hold keeps is gone, the renderer route goes on as after a seek
        if let Some(ms) = spot_on_hold(ro, pump, &inp) {
            log!("stream {s}: the timed start's first frame {ms:.2} ms later on the hold's promise");
        }
        if ro.hold.is_some_and(|h| h.applied != pump.latch_applied) {
            ro.end_hold_for_latch();
            log!("stream {s}: a latch while the renderer's latency was measured: no landing, on as after a seek");
        }
        // the release's wait for the clock (`Stood`) is the pause hold's or the latency hold's
        // from when one holds the ring
        if ro.stood.is_some() && (ro.vs.is_some() || ro.hold.is_some()) {
            ro.stood = None;
            log!("stream {s}: no longer held until the player's clock runs: {}", if ro.vs.is_some() { "the pause hold holds it" } else { "held until the renderer's latency is measured" });
        }
        // The player's stream paused while held: the told line stands (`Hold::stood`), as a
        // device's pointer does, and goes on at the resume, its promise later by the time it
        // stood. No pause hold is taken while a latency hold holds the ring (engine/vshold.rs
        // `vs_players`): before, the line ran on through the pause and the frames told for it
        // were taken as played, dropped at the resume (review F4). (At the player's pause, not
        // its clock's stop: Kodi's sink writes on for as long as its pause takes to land, 140 ms
        // in the rig's player; the line standing from the clock's stop, nothing taken, held its
        // write until the hold's bound, the pause never landing)
        if let Some(h) = ro.hold.as_mut() {
            let paused = inp.state() == state::PAUSED;
            match h.stood {
                None if paused && (!h.spot || pump.spot_answered) => {
                    h.stood = Some(now);
                    log!("stream {s}: the player paused, held for the renderer's latency: the told line stands");
                }
                Some(at) if !paused => {
                    h.t0 += now - at;
                    h.stood = None;
                    log!("stream {s}: the player resumed after {:.1} ms, held for the renderer's latency: the told line goes on, its promise that much later", (now - at) as f64 / 1e6);
                }
                _ => {}
            }
        }
        // (a timed start's hold lands once it was answered and the player's first frame is
        // there: until then its promise is the instant answered, silence fed meanwhile)
        // (a renderer keeping its latency across the cut: its hold, fed silence at the release
        // clock while Kodi caches, lands once the player's first frame is there)
        // (none while the player is paused: the frame told for when the content would be heard
        // is not known until it resumes, `Hold::stood`)
        if let Some(h) = ro.hold
            && h.stood.is_none()
            && (if h.spot { pump.spot_answered && inp.wpos() > h.c_sw } else { !ro.keeps || inp.wpos() > h.c_sw })
            && let Some(off) = ro.landing_off().filter(|_| !ro.cut_blocks())
        {
            // measured: ring frame k is heard at off + k npf, so the next one
            // written must be the client frame told for that instant: the
            // frames told for the gap are dropped (or, a renderer heard before
            // the old backend's tail ended, silence for the difference)
            let k = ro.core_w as f64;
            let heard = off + k * ro.npf;
            let j = h.c_sw as f64 + (heard - h.t0 as f64) / ro.npf;
            // from rd: a drop still pending (a seek's H) is in c_sw already
            pump.skip_to = None;
            pump.c_e = pump.rd;
            let n = j.round() as i64 - pump.rd as i64;
            if n != 0 {
                pump.apply_insert(-n, ro);
            }
            // the timeline counts the dropped frames from this tick on
            ro.commit(pump.c_e, pump.generation, pump.latch_applied, None, pump.hide_shift);
            ro.hold = None;
            (pump.precut, pump.spot_answered) = (false, false);
            // landed on its promise: the audio's displacement counts from here
            ro.reanchor();
            self.trim.reanchor();
            log!(
                "stream {s}: on the renderer, its latency measured: content from client frame {}, {} frames {}; held {:.0} ms",
                j.round(),
                n.abs(),
                if n >= 0 { "told for the gap dropped" } else { "of silence first" },
                now.saturating_sub(h.since) as f64 / 1e6
            );
        }
        if let Some(mut p) = ro.vs {
            // the pause hold (engine/vshold.rs): nothing is released, the
            // player's frames are taken at the real-time pace and kept in the
            // ring (its pointer moves until its own pause lands), less the
            // silence dropped at that pace
            let t = match p.paced.step(now, rate, period, target, &mut c.keep_fill, pump, &inp, ro) {
                crate::pump::Paced::Take(t) | crate::pump::Paced::Over(t) => t,
                crate::pump::Paced::Overflowed(t) => {
                    log!(
                        "stream {s}: PAUSE HOLD OVERFLOW (renderer route): the clock stopped {:.0} ms ago and no pause came; the player's content does not fit the ring: the hold ends and it plays from the hold point (nothing dropped)",
                        now.saturating_sub(p.t_stop) as f64 / 1e6
                    );
                    t
                }
            };
            ro.vs = Some(p);
            // a deepening's frames taken from the player's ring at once (`vs_deepen`)
            let owed = ro.extra_owed() + target;
            pump.step(&inp, ro, t.max(owed));
            // a deepening's frames from a player whose own pause landed first (its pointer
            // still): read all the same, they were written before it (`vs_deepen_take` took the
            // ask on that). The step above reads nothing from a paused player, and the grant
            // never came: on the box, asked 100 ms after the clock's stop, 2639 of 4288 frames
            // released at once and the rest never, the hold ending 90 s later withdrawn
            if ro.extra_owed() > 0 && inp.state() == state::PAUSED {
                let owed = ro.extra_owed();
                pump.step_paused(&inp, ro, owed);
            }
            // a deepening (`vs_deepen`): released as the player's content is in the ring
            ro.release_extra();
        } else if let Some(why) = ro.unmeasured(now) {
            // the renderer stopped saying when it plays: the content goes on unmeasured, at the
            // release clock, told from the latency it has (`told_at`); the player's write is
            // never held on a measurement that does not come (`HOLD_MAP_GAP_NS`)
            let held = now.saturating_sub(ro.hold.map_or(now, |h| h.since));
            ro.hold = None;
            (pump.precut, pump.spot_answered) = (false, false);
            log!("DEFECT stream {s}: the renderer's latency not measured, held {:.0} ms: the content goes on unmeasured ({why})", held as f64 / 1e6);
            pump.step(&inp, ro, target);
        } else if ro.hold.is_some() {
            // held: latches still apply, no content goes; silence keeps the
            // renderer's output running so its latency can be measured
            if let Some(why) = ro.hold_report(now) {
                log!("stream {s}: the renderer's latency still not measured: {why}");
            }
            // The player is told its frames play from t0 on (publish_held): client frame c_sw at
            // t0, one more each frame's time. Those told played by now are taken at that pace,
            // dropped as the landing would drop them (it puts the content on the frame told for
            // the instant its first frame is heard, never earlier than now): the player's
            // pointer moves as the timeline it is told says, as a device's does, and its write
            // waits for nothing the renderer has to say. Taken only at the landing, the player
            // was held for as long as the measurement took: its ring full, its write waiting
            // for room (3.5 s at a Virtual Sound On, 6 s in a hold whose renderer said nothing,
            // the box soak15 12-11: Kodi's AddPackets timing out, its flushes failing at 2 s).
            // A timed start's hold before its answer tells a promise only (its player's clock
            // stands, its first frame placed by the answer): nothing taken before then
            // (the line standing with the player's clock, `Hold::stood`: told up to its stop)
            if let Some(h) = ro.hold
                && let told_at = h.stood.unwrap_or(now)
                && (!h.spot || pump.spot_answered)
                && told_at > h.t0
                && matches!(inp.state(), state::RUNNING | state::DRAINING)
                && !render::fault_hold_unbounded()
            {
                let told = h.c_sw + ((told_at - h.t0) as f64 / ro.npf) as u64;
                let taken = pump.skip_to.unwrap_or(pump.rd).max(pump.rd);
                if told > taken {
                    pump.drop_more(told - taken);
                }
            }
            pump.spot_placed_by_hold = true;
            pump.step(&inp, ro, 0);
            pump.spot_placed_by_hold = false;
            // a SPOT the step applied moves the promise in the same tick (its insertion no
            // longer pending, the told delay does not dip)
            if let Some(ms) = spot_on_hold(ro, pump, &inp) {
                log!("stream {s}: the timed start's first frame {ms:.2} ms later on the hold's promise");
            }
            let f = crate::pump::Output::fill(ro);
            if f < target {
                pump.write_silence((target - f) as usize, ro);
            }
            // Once every frame the player wrote is told played (it wrote no more meanwhile),
            // woken once: its plugin says the underrun the timeline says, as hardware's would
            if let Some(h) = ro.hold.as_mut()
                && !h.woke
                && h.c_sw as f64 + (h.stood.unwrap_or(now) as f64 - h.t0 as f64) / ro.npf >= inp.wpos() as f64
            {
                h.woke = true;
                let one = 1u64;
                unsafe { libc::write(c.evfd.as_raw_fd(), &one as *const u64 as *const libc::c_void, 8) };
            }
        } else {
            // a deepening's frames and the release's lead still owed, past the target
            let owed = ro.extra_owed() + ro.lead_owed() + target;
            let mut t = c.keep_fill.target(target, pump.stats.cuts).max(owed);
            // the release waits for the player's clock (`Stood`): its frames taken at the
            // real-time pace and kept, as in the pause hold, the plugin's pointer moving as a
            // device's does
            if let Some((t_stop, _, _)) = clock_stop
                && !ro.release_running()
            {
                let mut h = match ro.stood {
                    Some(h) => h,
                    None => {
                        log!(
                            "stream {s}: held until the player's clock runs (stopped {:.1} ms ago; its release not started: {} frames in the ring, {} in its own): its frames taken at the real-time pace, nothing released",
                            now.saturating_sub(t_stop) as f64 / 1e6,
                            crate::pump::Output::fill(ro),
                            inp.wpos().saturating_sub(pump.rd)
                        );
                        render::Stood { t_stop, paced: crate::pump::PacedHold::new(now, pump.stats.cuts) }
                    }
                };
                match h.paced.step(now, rate, period, t, &mut c.keep_fill, pump, &inp, ro) {
                    crate::pump::Paced::Take(p) | crate::pump::Paced::Over(p) => t = p,
                    crate::pump::Paced::Overflowed(p) => {
                        log!(
                            "stream {s}: HELD UNTIL THE CLOCK RUNS, OVERFLOW (renderer route): the clock stopped {:.0} ms ago; the player's content does not fit the ring: released from the hold point (nothing dropped)",
                            now.saturating_sub(h.t_stop) as f64 / 1e6
                        );
                        t = p;
                    }
                }
                ro.stood = Some(h);
            }
            pump.step(&inp, ro, t);
        }
        // a landing the pump applied: its record, before a frame from its mark is released
        if let Some((mark, count, vs)) = super::reland::note_landed(pump, ro, &inp, self.delta.get(mode)) {
            log!("stream {s}: landed at ring frame {mark} ({count} frames in the programme), the content fed early by {:.3} ms from there", vs as f64 / 1e6);
        }
        // the user's lip-sync change, live (engine/reland.rs)
        if c.reland_want {
            match super::reland::live(pump, ro, &inp, super::reland::delta_used(&c.landing), vs_offset, renderer_proto) {
                super::reland::Live::Done { dh, mark, fade, h_was, h_now } => {
                    c.reland_want = false;
                    // the trim's drift is measured from what its displacement moved by: a
                    // derivative across the cut is never taken (the mapping does not move with the
                    // content; a renderer's that did would restart the fit, FIT_JUMP_NS)
                    self.trim.reanchor();
                    ro.speed.reanchor_drift();
                    log!(
                        "stream {s}: re-landed live for the Virtual Sound offset {:.3} ms: H {h_was} -> {h_now}, {} {} frames at ring frame {mark} after a {fade}-frame fade; the told delay unmoved (hide_shift {})",
                        vs_offset as f64 / 1e6,
                        if dh >= 0 { "silence of" } else { "the player's next" },
                        dh.abs(),
                        pump.hide_shift
                    );
                    if dh < 0 {
                        log!("stream {s}: (the {} frames dropped are taken as the player writes them)", -dh);
                    }
                }
                super::reland::Live::Wait(_) => {}
                super::reland::Live::None(why) => {
                    c.reland_want = false;
                    log!("stream {s}: no live re-land: {why}");
                }
            }
        }
        // The release clock starts at the first content after a cut, never while the player's
        // clock stands: a seek in the pause hold cut it there, and the cut's H and floor (the
        // only content then, the player paused) were released at once, the renderer playing
        // them and then starving until the restart, 300 ms of silence routed into what it
        // took for the programme, and the H that belonged before the first frame played out
        // in the pause (the rig, cap_seek_paused with δ_prev 12 ms). It starts at the restart
        // (a timed start's hold runs it at once: the renderer reads the hold's silence so its
        // latency is measured before the answer, and the landing puts the first frame on the
        // instant answered whatever silence played before it)
        if ro.vs.is_none() && (ro.release_running() || !clock_stopped || ro.hold.is_some_and(|h| h.spot) || ro.stood.is_some_and(|h| h.paced.overflow)) {
            if let Some(h) = ro.stood.take() {
                log!(
                    "stream {s}: {}: released, {:.1} ms after the clock's stop ({} frames in the ring, {} of silence dropped)",
                    if h.paced.overflow { "its content past the ring" } else { "the player's clock runs" },
                    now.saturating_sub(h.t_stop) as f64 / 1e6,
                    crate::pump::Output::fill(ro),
                    h.paced.dropped
                );
            }
            // `rel` moves at the next tick, a tick and the worst lateness measured away at worst
            ro.set_release_ahead(target_ns);
            ro.release(now);
            crate::engine::release_trace(now, ro.released(), ro.core_w, ro.read_pos());
        }
        unsafe {
            (*st).rpos.store(pump.rd, Ordering::Release);
            (*st).latch_done.store(pump.latch_done, Ordering::Release);
        }
        if let Some(p) = page {
            // The residual of the picture and the audio's displacement measured from the
            // renderer's mapping (its output's clock drift in it): to the clock trim when it
            // moves the renderer's output clock, else to the renderer's rate. The displacement
            // counts from the generation's settling: the renderer's own output is exact by then
            // (its first told delays are a promise, its floor going in: on the rig 0.45 ms of
            // mapping moved while nothing heard did)
            if !matches!(c.landing.phase, crate::landing::Phase::Settled { .. }) {
                ro.reanchor();
                self.trim.reanchor();
            }
            let d = ro.displacement_ns();
            // (what the renderer applies less the repay's part: the law's own, from which it
            // reads the output clock's drift)
            ro.speed.set_applied(ro.law_applied());
            if by_trim {
                c.landing.sample_measured(&mut self.delta, now, &p, self.trim.as_mut(), d);
            } else {
                c.landing.sample_measured(&mut self.delta, now, &p, &mut ro.speed, d);
                // One owner of the renderer's ask a tick: the HDMI copy's once it leads (a
                // bitstream on a clock no trim reaches, engine/beside.rs `hdmi_leads`, later in
                // this tick). The law asked its own here before it, and the renderer took either
                // (the rig with the player's page: -100 ppm between the copy's +205, a dozen
                // times in 30 s). The law still measures: it is told what is applied, whoever
                // asked it, so its clock stays the output's for when it asks again
                if c.beside.as_ref().is_some_and(|b| b.asks_rate()) {
                    ro.rate_asked_elsewhere(now);
                } else {
                    let law = ro.speed.ask;
                    let extra = ro.owed_ask(now, law);
                    ro.ask_rate(law + extra);
                }
            }
        }
        // a GEN or FLUSH latch's second half: once the renderer took the cut,
        // real frames make up the floor (2 ms) if its latency does not
        if pump.pending_fill.is_some() && !ro.cut_blocks() {
            let ahead = match ro.heard_at(now) {
                Some(x) => (ro.core_w as f64 - x).max(0.0),
                None => ro.core_w as f64 - ro.told_at(now).0,
            };
            let need = (FLOOR_MARGIN_NS as f64 * rate as f64 / 1e9 - ahead).ceil().max(0.0) as u64;
            let w0 = ro.core_w;
            let seek = pump.pending_fill.is_some_and(|(_, l)| l.kind == latch::FLUSH);
            pump.finish_fill(need, ro);
            if let Some((mark, _, vs)) = super::reland::note_landed(pump, ro, &inp, self.delta.get(mode)) {
                log!("stream {s}: landed at ring frame {mark}, the content fed early by {:.3} ms from there", vs as f64 / 1e6);
            }
            // The renderer starts over from the cut (its output dropped and
            // started again): when it plays is not known until its mapping
            // settles again. The player is told its next frame plays where
            // the estimate puts it now (the floor's ahead, its fill and the H
            // inserted), a promise; the renderer is fed silence and the
            // content lands on the promise once measured, as at On, so every
            // delay told after the seek is when that frame is heard
            // (a renderer that keeps its latency across the cut: its fit stands, and the hold
            // feeds it silence at the release clock until the content is there, so it never runs
            // dry and starts over while Kodi caches; it lands at once on the fit kept)
            // (Kodi's flush is a prepare, a GEN: for such a renderer its cut is the seek's too)
            let kept = ro.keeps && ro.settled_off.is_some();
            // A hold whose latch this one replaced is gone here, in the tick that applied it, as
            // the tick after says (its promise was for the frames this cut dropped): the seek's
            // own hold takes its place. Left to the next tick, the seek had none: the release
            // ran on over the empty ring past the cut, the renderer read all of it and the clock
            // stopped as for a stream run dry, and the next cut found no clock to keep: the
            // next timed start started the renderer over (the box, soak14 12-10: a seek 2 ms
            // after a timed start's answer, before its first frame)
            if ro.hold.is_some_and(|h| h.applied != pump.latch_applied) {
                ro.end_hold_for_latch();
                log!("stream {s}: a latch while the renderer's latency was measured: no landing, on as after a seek");
            }
            if (seek || kept) && !renderer_gone && ro.hold.is_none() && (ro.settled_off.is_none() || pump.precut || kept) && pump.pending_fill.is_none() {
                let t0 = now + ((ahead + (ro.core_w - w0) as f64) * ro.npf) as u64;
                // (in place of a hold this cut's latch ended: its record of the mapping goes on)
                let since = ro.hold_since(now);
                ro.hold = Some(render::Hold { t0, c_sw: pump.c_e, applied: pump.latch_applied, woke: false, spot: pump.precut, since, made: now, stood: None });
                if kept && pump.precut {
                    log!("stream {s}: on the renderer, a timed start: the renderer keeps its latency, fed silence until the first frame, on the instant answered");
                } else if kept {
                    log!("stream {s}: on the renderer, a seek: the renderer keeps its latency, fed silence until the content is there");
                } else if pump.precut {
                    log!("stream {s}: on the renderer, a timed start: held until the renderer's latency is measured again, then on the instant answered");
                } else {
                    log!("stream {s}: on the renderer, a seek: held on its promise until the renderer's latency is measured again");
                }
            }
        }
        // a cut done with no hold made: the hold a latch ended has nothing to hand its record on to
        if pump.pending_fill.is_none() {
            ro.hold_carry = None;
        }
        // (the HDMI copy leading, engine/beside.rs `hdmi_leads`: it publishes the timeline from its
        // own clock in this tick, outside the pause hold and the latency hold; never one of the
        // renderer's first, which a player's delay read between the two would take)
        let leads = c.beside.as_ref().is_some_and(|b| b.leads()) && ro.vs.is_none() && ro.hold.is_none();
        if tl_owned && !leads {
            // SAFETY: `st` is the stream's page, mapped by its Ctx (`_map`) for as
            // long as the stream is in `streams`; the core is its timeline's only writer
            unsafe { render::publish_timeline(st, ro, now) };
        }
        if tl_owned {
            let g = unsafe { (*st).generation.load(Ordering::Acquire) };
            if unsafe { (*st).ack_gen.load(Ordering::Acquire) } != g && pump.generation == g && pump.pending_fill.is_none() && ro.generation == g {
                unsafe { (*st).ack_gen.store(g, Ordering::Release) };
            }
        }
        if pump.latch_applied != c.last_applied {
            c.last_applied = pump.latch_applied;
            let l = inp.latch(pump.latch_applied);
            // (a SPOT is the timed start's carrier ahead of the first frame: no landing)
            if l.kind != latch::DROP && l.kind != latch::SPOT {
                // as on a backend (`service`): a generation without a flush in the same display
                // mode is a pause, resume or trick play, whose δ is that speed change's (never
                // learned); the plugin keeps H at such a LAND
                let same_mode = match c.landing.phase {
                    crate::landing::Phase::Landed { mode: m, .. } | crate::landing::Phase::Settled { mode: m, .. } => m == mode,
                    crate::landing::Phase::Idle => false,
                };
                // (a LAND with no clock stop since the landing is the clock starting: learned)
                let speed_change = l.kind == latch::LAND && same_mode && clock_stops != c.stops_at_land;
                if l.kind == latch::LAND && same_mode {
                    c.landing.landed_keeping(&self.delta, mode, !switched && !speed_change);
                } else {
                    c.stops_at_land = clock_stops;
                    c.landing.landed_learning(&self.delta, mode, !switched);
                }
                ro.reanchor();
                self.trim.reanchor();
            }
        }
        let r = pump.rd;
        let notified = unsafe { (*st).notified.load(Ordering::Relaxed) };
        if r.wrapping_sub(notified) >= period / 2 || r < notified {
            unsafe { (*st).notified.store(r, Ordering::Relaxed) };
            let one = 1u64;
            unsafe { libc::write(c.evfd.as_raw_fd(), &one as *const u64 as *const libc::c_void, 8) };
        }
        pump.pad_dirty = false;
        // HDMI alongside: fed to its instant from the timeline just published
        self.beside_feed(s, now);
    }

    /// a stream claimed for the renderer whose renderer left before it started:
    /// a backend, as the holder would have left it (its routeless timeline)
    pub(super) fn place_claimed(&mut self, s: usize) -> bool {
        let Some(i) = self.place(s) else { return false };
        let be = self.be(i);
        let c = &self.streams[&s];
        let tl = crate::timeline::Snapshot::read(unsafe { &*c.st }).unwrap_or_default();
        seq_write(unsafe { &(*be).cseq }, || {
            wr!(be, tl.c_e, c_e);
            wr!(be, tl.generation, c_gen);
            wr!(be, tl.latch_applied, latch_applied);
        });
        true
    }

    /// the route wanted against the route taken, for an owned stream
    pub(super) fn reconcile(&mut self, s: usize, now: u64) {
        let r = self.reconcile_in(s, now);
        // an Off the stream has not followed: why, said once it waited a second
        self.off_refused(s, now, r.err());
    }

    /// A stream on the renderer route that Virtual Sound Off wants direct and is still there
    /// after a second (`refused`: why, this tick): said once as a DEFECT with the step that held
    /// it, as the player's stall bound fires a second later (on the box 12-10, 6 of 64 Offs left
    /// the stream on the renderer route with no renderer, nothing read, the plugin's EPIPE
    /// every 2.25 s)
    fn off_refused(&mut self, s: usize, now: u64, refused: Option<&'static str>) {
        let gone = self.renderer_gone();
        let Some(c) = self.streams.get_mut(&s) else { return };
        let Some(why) = refused else {
            (c.off_since, c.off_said) = (0, false);
            return;
        };
        if c.off_since == 0 {
            c.off_since = now;
        } else if !c.off_said && now - c.off_since > super::IDLE_SAY_NS {
            c.off_said = true;
            log!(
                "DEFECT stream {s}: Virtual Sound Off not followed for {:.0} ms: {why} (the renderer gone {gone})",
                (now - c.off_since) as f64 / 1e6
            );
        }
    }

    /// Ok: the route is the one wanted, or a step towards it was taken; Err: an Off wanted and
    /// not followed this tick, and why
    fn reconcile_in(&mut self, s: usize, now: u64) -> Result<(), &'static str> {
        let want = self.wants_render(s);
        let c = &self.streams[&s];
        let off = !want && c.rout.is_some();
        let wait = |why| if off { Err(why) } else { Ok(()) };
        let Some(p) = c.pump.as_ref() else { return wait("no pump yet") };
        // a placement or a route change posted to the holder finishes first
        if c.switching.is_some() || (c.placing.is_some() && c.rout.is_none()) {
            return wait("a placement or a route change posted to the holder finishes first");
        }
        // under the pause hold the stream stays where it is until the clock
        // runs again (Off then replays from the timeline moved by the hold),
        // unless the hold ended with its renderer gone: then Off replays from
        // the first frame not heard (`vs_gone`)
        if c.rout.as_ref().is_some_and(|r| r.vs.is_some()) && (want || self.vs.as_ref().is_some_and(|h| h.players.iter().any(|p| p.0 == s))) {
            return wait("under the pause hold until the clock runs again");
        }
        if p.pending_fill.is_some() {
            return wait("a landing in progress finishes on its route");
        }
        // On, make before break (engine/mbb.rs): the player stays direct meanwhile
        if c.pre.is_some() {
            if !want {
                self.cancel_pre(s, "the renderer went before its output carried the stream");
            }
            return Ok(());
        }
        if want && c.rout.is_none() && c.out.is_some() {
            // On while the backend holds the stream at the clock's stop: the held frames are
            // that backend's to place (as a route change waits, `switch_route`); the stream goes
            // once the clock runs again. Write-closed while held, the backend never played out
            // (only this stream's tick releases its hold): it stayed open, carrying nothing, for
            // all of Virtual Sound On, its PCM taken from HDMI alongside and the Off's move
            // waiting on it (the box 12-10, 03:35:44 to 03:37:27)
            if c.soft.is_some() {
                return Ok(());
            }
            if self.mbb_eligible(s) && !c.no_mbb {
                self.start_pre(s, now);
            } else {
                self.to_render(s, now);
            }
            Ok(())
        } else if off {
            self.to_backend(s)
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pump::mem::MemIn;
    use crate::route::StreamFormat;

    fn held(spot: bool) -> (RenderOut, crate::pump::Pump, MemIn) {
        let f = StreamFormat { format: fmt::S16_LE, rate: 48000, channels: 2, iec: false, codec: codec::STEREO_PCM };
        let mut ro = RenderOut::new(&f, 4, 0, 1, 10_000_000, 80_000_000, PROTO, 1_000_000).unwrap();
        let pump = crate::pump::Pump::new(4, false, fmt::S16_LE, 2, 48000, codec::STEREO_PCM);
        ro.hold = Some(render::Hold { t0: 1_000_000_000, c_sw: 0, applied: 0, woke: false, spot, since: 0, made: 0, stood: None });
        (ro, pump, MemIn::new(4))
    }

    /// An answered timed start's hold whose paced drops began (500 frames told played since its
    /// promise: the pump's end at 500): the player's LAND, or a SPOT, moves the promise by its
    /// insertion and keeps the client frame it is for; a GEN or FLUSH, a cut, moves the client
    /// frame to where the pump goes on. Before (review F3), the LAND took the pump's end too:
    /// the 500 frames already told played counted again from the same promise
    #[test]
    fn a_land_in_a_paced_timed_start_hold_keeps_its_client_frame() {
        for (kind, insert, c_sw, t0) in [(latch::LAND, 0i64, 0u64, 1_000_000_000u64), (latch::SPOT, 48, 0, 1_001_000_000), (latch::GEN, 0, 500, 1_000_000_000), (latch::FLUSH, 0, 500, 1_000_000_000)] {
            let (mut ro, mut pump, mut inp) = held(true);
            pump.drop_more(500);
            inp.add_latch(kind, 0, 0, 0, insert);
            pump.latch_applied = 1;
            assert!(spot_on_hold(&mut ro, &pump, &inp).is_some(), "kind {kind}: kept");
            let h = ro.hold.unwrap();
            assert_eq!((h.c_sw, h.t0, h.applied), (c_sw, t0, 1), "kind {kind}");
        }
    }
}
