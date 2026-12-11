// SPDX-License-Identifier: GPL-2.0-or-later
//! Virtual Sound On, make before break, in the player stream's own format.
//!
//! The renderer's output and the player's direct stream share one PCM (the card's HDMI opens
//! once), so they cannot both play. Before this, On write-closed the player's backend at the
//! renderer's HELLO and the content skipped the time until the renderer's latency was measured
//! and its output carried the content: 47 to 56 ms of the renderer's own silence on the rig,
//! the content told for that time dropped. Now:
//!
//! - **pre** (the player stays direct): the player's stream plays on its backend as before. Its
//!   render ring goes to the renderer, fed silence until the renderer's mapping says when a ring
//!   frame is heard; then from the content frame the direct timeline tells for that instant
//!   (a second reader of the player's ring, `Pre::tee`, the player's own pump untouched);
//! - **shadow**: the renderer's output stream, in that same format, is not put on a backend. Its
//!   frames are taken into a buffer at the direct backend's own clock, as a backend would take
//!   them, and its timeline is told from that clock: frame n of it plays when the direct
//!   backend's DMA frame n + m0 is heard. So its delay, and the mapping the renderer makes from
//!   it, are what they will be on the backend;
//! - **splice**: once the renderer's output carries the content (the direct content is at the
//!   landing's first frame), at the direct backend's write end, DMA frame P: the renderer's
//!   output from its frame P - m0 goes into the same
//!   DMA, the renderer's output stream is that backend's from then, the player's stream goes to
//!   the renderer route. No gap, no pad, no level ramp, no content step: P is placed on the
//!   pointer's line and corrected by the landing's own rounding (`Pre::land_err`).
//!
//! Anything else (another format, a bitstream, a latch on the player while it waits) keeps or
//! falls back to the switch as before.

use std::sync::atomic::Ordering;

use super::*;
use crate::render::RenderOut;

/// the renderer's ring while the player stays direct
pub(super) struct Pre {
    pub(super) ro: RenderOut,
    /// the second reader of the player's ring, from the landing's first content frame on
    tee: Option<Pump>,
    /// that first content frame
    j0: u64,
    /// The landing's rounding: the ring carries client frame j where the direct timeline told
    /// j - `land_err` (a fraction of a frame) for the instant the renderer's mapping puts that
    /// ring frame at. The renderer's output carries the content that much late against the
    /// direct backend's clock, which places the splice (`splice`)
    land_err: f64,
    since: u64,
    said: bool,
}

/// the renderer's output taken at the direct backend's clock, not on a backend
pub(super) struct Shadow {
    /// the player stream in `pre` whose backend gives the clock, and that backend
    player: usize,
    be: *mut Backend,
    /// the backend's DMA frame heard less this stream's shadow frame heard, at any instant
    m0: f64,
    buf: Vec<u8>,
    cap: u64,
    fb: usize,
    /// frames written (the shadow's frame numbering), the virtual play position now
    w: u64,
    x: f64,
    npf: f64,
    c_e: u64,
    generation: u32,
    applied: u32,
    cut: Option<u64>,
}

impl crate::pump::Output for Shadow {
    fn fill(&self) -> u64 {
        (self.w as f64 - self.x).max(0.0) as u64
    }
    fn room(&self) -> u64 {
        let kept = self.w - (self.x.floor().max(0.0) as u64).min(self.w);
        self.cap.saturating_sub(kept + 1)
    }
    fn written(&self) -> u64 {
        self.w
    }
    fn write(&mut self, b: &[u8]) {
        // run dry (its play position past what was written): the next frame goes at the play
        // position, as the holder moves a backend's appl up to its pointer after an underrun
        if (self.w as f64) < self.x {
            self.w = self.x.ceil() as u64;
        }
        let n = (b.len() / self.fb) as u64;
        for k in 0..n {
            let at = ((self.w + k) % self.cap) as usize * self.fb;
            self.buf[at..at + self.fb].copy_from_slice(&b[k as usize * self.fb..(k as usize + 1) * self.fb]);
        }
        self.w += n;
    }
    fn commit(&mut self, c_e: u64, generation: u32, applied: u32, cut_from: Option<u64>, _hide_shift: i64) {
        self.c_e = c_e;
        self.generation = generation;
        self.applied = applied;
        if cut_from.is_some() {
            self.cut = cut_from;
        }
    }
}

impl Shadow {
    fn copy(&self, from: u64, n: u64, dst: &mut [u8]) {
        for k in 0..n {
            let at = ((from + k) % self.cap) as usize * self.fb;
            dst[k as usize * self.fb..(k as usize + 1) * self.fb].copy_from_slice(&self.buf[at..at + self.fb]);
        }
    }
    /// the oldest frame still kept
    fn oldest(&self) -> u64 {
        self.w.saturating_sub(self.cap - 1)
    }
}

/// the backend's DMA frame heard at `t` (its pointer run on at its rate, less its FIFO), None
/// while it does not run. The clock the renderer's output is taken at until the splice:
/// the hardware's, whatever the player writes (an idle player's timeline stands)
fn dma_heard(be: *mut Backend, t: u64) -> Option<f64> {
    let (hw, ns) = hw_line(be);
    if ns == 0 {
        return None;
    }
    let rate = rd!(be, rate) as f64;
    let m = unsafe { (*be).fifo_live_mframes.load(Ordering::Acquire) };
    let fifo = if m != 0 { m as f64 / 1000.0 } else { rd!(be, fifo_frames) as f64 };
    Some(hw + (t as f64 - ns as f64) * rate / 1e9 - fifo)
}

/// the client frame a stream on a backend has at its driver point at `t`, now or ahead: its
/// timeline run on at its rate. Not `x_at`, which holds at the last frame in the DMA (a delay
/// told between two publishes never runs past what is written): a landing tens of ms ahead
/// read there was the DMA's end, 26 ms early on the rig
fn client_at(st: *mut Stream, t: u64) -> Option<f64> {
    let tl = crate::timeline::Snapshot::read(unsafe { &*st })?;
    let g = unsafe { (*st).generation.load(Ordering::Acquire) };
    if tl.generation != g || !tl.running || tl.ns_per_frame <= 0.0 {
        return None;
    }
    let x = tl.x0 as f64 + (t as f64 - tl.t0_ns as f64) / tl.ns_per_frame;
    Some(tl.c_e as f64 - (tl.e as f64 - x))
}

/// YSE_CORE_FAULT=shadow-phase:F (tests): the renderer's output taken at the direct backend's
/// clock with its frames F of a frame (0 to 1) past the DMA's frames (`Shadow::m0`'s fraction),
/// as any phase the shadow's start can take; the landing's fraction follows it (the rig: to
/// within 0.2 of a frame), so the splice's rounding is aimed at
fn fault_shadow_phase() -> Option<f64> {
    static F: std::sync::OnceLock<Option<f64>> = std::sync::OnceLock::new();
    *F.get_or_init(|| crate::engine::core_fault().and_then(|v| v.strip_prefix("shadow-phase:").and_then(|f| f.parse().ok())))
}

impl Engine {
    /// a player stream on a backend that can go to the renderer make before break (its On):
    /// PCM, nothing pending, playing
    pub(super) fn mbb_eligible(&self, s: usize) -> bool {
        let Some(c) = self.streams.get(&s) else { return false };
        let (Some(p), Some(_)) = (c.pump.as_ref(), c.out.as_ref()) else { return false };
        let inp = c.input();
        !p.iec && c.soft.is_none() && c.switching.is_none() && c.placing.is_none() && p.pending_fill.is_none() && inp.latch_seq() == p.latch_done && inp.state() == state::RUNNING
    }

    /// On: the player stays direct, its render ring goes to the renderer (`pre`)
    pub(super) fn start_pre(&mut self, s: usize, now: u64) {
        let Some(mut ro) = self.new_render(s) else { return };
        let c = self.streams.get_mut(&s).unwrap();
        let p = c.pump.as_ref().unwrap();
        ro.commit(p.c_e, p.generation, p.latch_applied, None, p.hide_shift);
        c.pre = Some(Pre { ro, tee: None, j0: 0, land_err: 0.0, since: now, said: false });
        log!("stream {s}: to the renderer, make before break: it plays direct until the renderer's output carries it");
    }

    /// the renderer's ring given up while the player stayed direct (Off before the splice, or a
    /// fallback to the switch as before)
    pub(super) fn cancel_pre(&mut self, s: usize, why: &str) {
        let Some(c) = self.streams.get_mut(&s) else { return };
        let Some(pre) = c.pre.take() else { return };
        let id = c.id;
        pre.ro.close();
        if let Some(r) = self.renderer.as_ref() {
            r.send_gone(s as u32, id);
        }
        let _ = self.reaper.send(Reaped::Render(pre.ro));
        // a renderer's output taken at this stream's clock goes on a backend as before
        for c in self.streams.values_mut().filter(|c| c.shadow.as_ref().is_some_and(|h| h.player == s)) {
            c.shadow = None;
            c.pump = None;
            // SAFETY: the session is mapped for the engine's life
            unsafe { (*self.sess).streams[c.slot].core_tl.store(0, Ordering::Release) };
        }
        log!("stream {s}: make before break given up ({why})");
    }

    /// the player in `pre` whose backend a renderer's output `r` can be taken at: its class and
    /// channel map the backend's. Some(Err) for a player in `pre` it cannot be (another format)
    pub(super) fn shadow_for(&self, r: usize) -> Option<Result<usize, usize>> {
        let rc = self.streams.get(&r)?;
        let (&p, c) = self.streams.iter().find(|(_, c)| c.pre.is_some())?;
        let be = c.out.as_ref()?.be;
        let i = self.slot(p).backend.load(Ordering::Acquire) as usize;
        let class = self.route_for(rc, None)?;
        let chmap = self.stream_chmap(rc.st, rc.role);
        let key = (class.pcm.clone(), class.format, class.rate, class.channels, class.codec, class.iec as u32);
        let same = i < MAX_BACKENDS && self.class_of(i) == key && !class.iec && rd!(be, chmap_n) == chmap.0 && rd!(be, chmap) == chmap.1;
        Some(if same { Ok(p) } else { Err(p) })
    }

    /// the renderer's output claimed: taken at the player's clock (`shadow`), its pump started
    /// where the holder left it, as `start_render` starts one on the renderer route
    pub(super) fn start_shadow(&mut self, r: usize, p: usize, now: u64) {
        let Some((st_p, be)) = self.streams.get(&p).and_then(|c| Some((c.st, c.out.as_ref()?.be))) else { return };
        let Some(m_now) = dma_heard(be, now) else { return };
        let rate = rd!(st_p, rate);
        let target = Self::target_frames(&self.cfg, rate);
        let c = self.streams.get_mut(&r).unwrap();
        let f = c.format();
        let fb = rd!(c.st, frame_bytes) as usize;
        let codec_v = if f.channels > 2 { codec::MULTI_CHANNEL_LPCM } else { codec::STEREO_PCM };
        let tl = crate::timeline::Snapshot::read(unsafe { &*c.st }).unwrap_or_default();
        let mut pm = Pump::new(fb, false, f.format, f.channels as usize, f.rate, codec_v);
        pm.rd = unsafe { (*c.st).rpos.load(Ordering::Acquire) };
        pm.c_e = tl.c_e;
        pm.generation = tl.generation;
        pm.latch_done = unsafe { (*c.st).latch_done.load(Ordering::Acquire) };
        pm.latch_applied = tl.latch_applied;
        let inp = c.input();
        let mut sum = 0i64;
        let mut q = pm.latch_applied.wrapping_add(1);
        while (pm.latch_done.wrapping_sub(q) as i32) >= 0 {
            sum += inp.latch(q).insert;
            q = q.wrapping_add(1);
        }
        pm.pending_fill = Some((pm.latch_done, Latch { kind: latch::GEN, generation: pm.generation, wpos: pm.rd, hide: 0, insert: sum, ..Default::default() }));
        // a second of the stream: what the backend's pipeline holds is a few ms, the rest is
        // what the splice may still need behind the play position
        let cap = rate as u64;
        // its frame 0 plays a pipeline's target after now, as a fresh backend's first frame
        let mut x = -(target as f64);
        if let Some(f) = fault_shadow_phase() {
            // (the fault: its frames' phase against the backend's DMA frames, m0's fraction, set)
            let m0 = m_now - x;
            x -= f - (m0 - m0.floor());
        }
        let mut sh = Shadow { player: p, be, m0: m_now - x, buf: vec![0u8; cap as usize * fb], cap, fb, w: 0, x, npf: 1e9 / rate as f64, c_e: pm.c_e, generation: pm.generation, applied: pm.latch_applied, cut: None };
        crate::pump::Output::commit(&mut sh, pm.c_e, pm.generation, pm.latch_applied, None, pm.hide_shift);
        c.pump = Some(pm);
        c.shadow = Some(sh);
        c.claim_asked = false;
        c.last_applied = tl.latch_applied;
        self.slot(r).core_tl.store(super::vs::CORE_TL_ASKED, Ordering::Release);
        log!("stream {r}: the renderer's output taken at stream {p}'s clock until it carries the content (make before break)");
    }

    /// one tick of a renderer's output taken at the direct backend's clock
    pub(super) fn service_shadow(&mut self, r: usize, now: u64) {
        if self.renderer_gone() {
            // its renderer gone before the splice: what it writes is not played
            let c = self.streams.get_mut(&r).unwrap();
            c.shadow = None;
            c.left = true;
            self.slot(r).core_tl.store(0, Ordering::Release);
            return self.service_left(r);
        }
        let be = self.streams[&r].shadow.as_ref().unwrap().be;
        let target_ns = self.cfg.tick_ns + self.cfg.core_late_ns + self.cfg.holder_tick_ns + self.cfg.holder_late_ns;
        let tl_owned = self.slot(r).core_tl.load(Ordering::Acquire) == super::vs::CORE_TL_OWNED;
        let m = dma_heard(be, now);
        let c = self.streams.get_mut(&r).unwrap();
        let rate = rd!(c.st, rate);
        let target = (target_ns * rate as u64).div_ceil(1_000_000_000);
        let inp = c.input();
        let st = c.st;
        let (Some(pm), Some(sh)) = (c.pump.as_mut(), c.shadow.as_mut()) else { return };
        if let Some(m) = m {
            // never back: the pointer read again (a status's rounding) holds it
            sh.x = sh.x.max(m - sh.m0);
        }
        pm.step(&inp, sh, target);
        // a cut (its prepare's generation): what it held before the cut goes, the next frame
        // plays at once, as the holder cuts a backend's DMA
        if let Some(f) = sh.cut.take()
            && (f as f64) > sh.x
        {
            sh.m0 -= f as f64 - sh.x;
            sh.x = f as f64;
        }
        if pm.pending_fill.is_some() {
            let ahead = (sh.w as f64 - sh.x).max(0.0);
            let need = (((FLOOR_MARGIN_NS + target_ns) as f64 * rate as f64 / 1e9) - ahead).ceil().max(0.0) as u64;
            pm.finish_fill(need, sh);
        }
        unsafe {
            (*st).rpos.store(pm.rd, Ordering::Release);
            (*st).latch_done.store(pm.latch_done, Ordering::Release);
        }
        if tl_owned {
            let x = sh.x;
            let fl = x.floor();
            let t0 = now.saturating_sub(((x - fl) * sh.npf) as u64);
            let (w, c_e, g, a, npf) = (sh.w as i64, sh.c_e, sh.generation, sh.applied, sh.npf);
            let pub_ns = crate::shm::now_raw_ns();
            // SAFETY: `st` is the stream's page, mapped for as long as it is in `streams`; the
            // core owns its timeline (core_tl acknowledged)
            unsafe {
                crate::timeline::publish(st, |tl| {
                    std::ptr::write_volatile(&mut (*tl).running, 1);
                    std::ptr::write_volatile(&mut (*tl).generation, g);
                    std::ptr::write_volatile(&mut (*tl).latch_applied, a);
                    std::ptr::write_volatile(&mut (*tl).x0, fl as i64);
                    std::ptr::write_volatile(&mut (*tl).t0_ns, t0);
                    std::ptr::write_volatile(&mut (*tl).ns_per_frame_q32, (npf * 4294967296.0) as u64);
                    std::ptr::write_volatile(&mut (*tl).e, w);
                    std::ptr::write_volatile(&mut (*tl).c_e, c_e);
                    std::ptr::write_volatile(&mut (*tl).e_client, w);
                    std::ptr::write_volatile(&mut (*tl).x_end, i64::MAX);
                    std::ptr::write_volatile(&mut (*tl).pub_ns, pub_ns);
                })
            };
            let g = unsafe { (*st).generation.load(Ordering::Acquire) };
            if unsafe { (*st).ack_gen.load(Ordering::Acquire) } != g && pm.generation == g && pm.pending_fill.is_none() && sh.generation == g {
                unsafe { (*st).ack_gen.store(g, Ordering::Release) };
            }
        }
        let period = rd!(st, period_frames) as u64;
        let rpos = pm.rd;
        let notified = unsafe { (*st).notified.load(Ordering::Relaxed) };
        if rpos.wrapping_sub(notified) >= period / 2 || rpos < notified {
            unsafe { (*st).notified.store(rpos, Ordering::Relaxed) };
            let one = 1u64;
            unsafe { libc::write(c.evfd.as_raw_fd(), &one as *const u64 as *const libc::c_void, 8) };
        }
    }

    /// one tick of a player in `pre`: its render ring fed, landed, and the splice when it can.
    /// True once spliced (the player is on the renderer route from this tick)
    pub(super) fn service_pre(&mut self, s: usize, now: u64) -> bool {
        let target = {
            let c = &self.streams[&s];
            Self::target_frames(&self.cfg, rd!(c.st, rate))
        };
        let c = self.streams.get_mut(&s).unwrap();
        let inp = c.input();
        let st = c.st;
        let Some(main) = c.pump.as_ref() else { return false };
        let (main_c_e, main_rd, main_gen, main_applied, main_done, main_shift) = (main.c_e, main.rd, main.generation, main.latch_applied, main.latch_done, main.hide_shift);
        let quiet = inp.latch_seq() == main_done && main.pending_fill.is_none() && inp.state() == state::RUNNING && c.soft.is_none();
        let pre = c.pre.as_mut().unwrap();
        pre.ro.read_mapping(now);
        if !quiet && pre.tee.take().is_some() {
            log!("stream {s}: a latch while it waited for the renderer: its landing taken again");
        }
        if pre.tee.is_none() {
            // silence until the renderer's mapping says when a ring frame is heard
            let f = crate::pump::Output::fill(&pre.ro);
            if f < target {
                main.write_silence((target - f) as usize, &mut pre.ro);
            }
            pre.ro.commit(main_c_e, main_gen, main_applied, None, main_shift);
            if quiet
                && let Some(off) = pre.ro.landing_off()
                && let Some(j) = client_at(st, (off + pre.ro.core_w as f64 * pre.ro.npf) as u64)
            {
                let told = j;
                let j = j.round().max(0.0) as u64;
                let mut t = Pump::new(main.fb, false, main.format, main.channels, main.rate, main.codec);
                t.rd = j.max(main_rd);
                t.c_e = t.rd;
                t.generation = main_gen;
                t.latch_done = main_done;
                t.latch_applied = main_applied;
                t.hide_shift = main_shift;
                if t.rd > j {
                    // the renderer's latency shorter than the direct pipeline: silence for the
                    // frames the player's own pump has taken already
                    main.write_silence((t.rd - j) as usize, &mut pre.ro);
                }
                pre.j0 = t.rd;
                // (the rounding of j, not of j0: ring frame core_w carries frame j's place
                // whether j or the silence standing for it is there, the frames to j0 after it
                // in their own places)
                pre.land_err = j as f64 - told;
                pre.tee = Some(t);
                pre.ro.reanchor();
                log!("stream {s}: the renderer's latency measured while it plays direct: its ring carries client frame {} on", pre.j0);
            } else if !pre.said && now.saturating_sub(pre.since) > 1_000_000_000 {
                pre.said = true;
                if let Some(why) = pre.ro.hold_report(now) {
                    log!("stream {s}: still direct, the renderer's latency not measured: {why}");
                }
            }
        }
        if let Some(t) = pre.tee.as_mut() {
            t.step(&inp, &mut pre.ro, target);
        }
        pre.ro.release(now);
        let j0 = pre.j0;
        let teed = pre.tee.is_some();
        // an idle player (its sink running, nothing written: nothing unread in its ring) has no
        // content to carry: the splice as soon as the renderer's output runs, its landing the
        // renderer route's own when content comes (its hold, as at a switch)
        let idle = inp.wpos() <= main_rd;
        // the splice: the renderer's output carries the content from j0 on (two frames for the
        // mapping's rounding), taken at this clock, nothing pending on either
        if !quiet || self.clock_stop.is_some() || !(idle || (teed && main_c_e >= j0 + 2)) {
            return false;
        }
        let Some((&r, _)) = self.streams.iter().find(|(_, c)| c.shadow.as_ref().is_some_and(|h| h.player == s)) else { return false };
        self.splice(s, r, now, idle)
    }

    /// the renderer's output into the direct backend's DMA at its write end, the player's
    /// stream to the renderer route (see the module's head)
    fn splice(&mut self, s: usize, r: usize, now: u64, idle: bool) -> bool {
        let rate = rd!(self.streams[&s].st, rate);
        let target = Self::target_frames(&self.cfg, rate);
        let (main_c_e, main_applied) = self.streams[&s].pump.as_ref().map(|p| (p.c_e, p.latch_applied)).unwrap();
        // the DMA frame the direct backend's next core frame goes to: heard when the DMA
        // clock reads it
        let Some(mut dma_p) = self.streams[&s].out.as_ref().and_then(|o| core_pos(o.be).map(|(cr, end)| end + (o.core_w - cr))) else { return false };
        if idle {
            // an idle player's DMA runs on the hardware's fill past its last core frame: the
            // next frame goes where the holder writes next, at its pointer a tick on
            let be = self.streams[&s].out.as_ref().unwrap().be;
            let (hw, ns) = hw_pair(be);
            let ahead = (now.saturating_sub(ns) + self.cfg.holder_tick_ns + self.cfg.holder_late_ns) as u128 * rate as u128 / 1_000_000_000;
            let appl = unsafe { (*be).hw_appl.load(Ordering::Acquire) };
            dma_p = dma_p.max(appl).max(hw + ahead as u64);
        }
        let m_now = self.streams[&r].shadow.as_ref().and_then(|h| dma_heard(h.be, now));
        // (idle: no content landed in the ring, none carried late)
        let land_err = if idle { 0.0 } else { self.streams[&s].pre.as_ref().map_or(0.0, |p| p.land_err) };
        // the renderer's output frame for the direct write end, and what it holds there
        let (n_p, ok) = {
            let rc = self.streams.get_mut(&r).unwrap();
            let inp = rc.input();
            let (Some(pm), Some(sh)) = (rc.pump.as_mut(), rc.shadow.as_mut()) else { return false };
            if pm.pending_fill.is_some() || inp.latch_seq() != pm.latch_done {
                return false;
            }
            // the renderer's output frame heard with the direct DMA frame P is the one that
            // carries content frame `main_c_e` less the landing's rounding: it carries the
            // content `land_err` late. Taken as the clock has it alone, the splice stepped a
            // frame whenever that and the shadow's own fraction passed half a frame between
            // them (the rig: 2 runs in 4 with the integer pointer, "spliced at client frame
            // 74494" with 74494 never heard)
            let n = (dma_p as f64 - sh.m0 - land_err).round();
            if n < sh.oldest() as f64 {
                return false;
            }
            let n = n as u64;
            // what is in the renderer's ring up to a pipeline past it
            let want = (n + target).saturating_sub(sh.x.max(0.0) as u64);
            pm.step(&inp, sh, want);
            (n, sh.w > n)
        };
        if !ok {
            return false;
        }
        let c = self.streams.get_mut(&s).unwrap();
        let Some(mut out) = c.out.take() else { return false };
        let pre = c.pre.take().unwrap();
        let i = self.slot(s).backend.load(Ordering::Acquire);
        // the renderer's output from n_p into the DMA, through one buffer
        let (frames, c_e, g, a) = {
            let rc = &self.streams[&r];
            let sh = rc.shadow.as_ref().unwrap();
            let n = sh.w - n_p;
            let mut b = vec![0u8; n as usize * sh.fb];
            sh.copy(n_p, n, &mut b);
            (b, sh.c_e, sh.generation, sh.applied)
        };
        crate::pump::Output::write(&mut out, &frames);
        // (the renderer's own output's commit: no live re-land moves its content)
        crate::pump::Output::commit(&mut out, c_e, g, a, None, 0);
        // the player's stream: the renderer route, its timeline the core's from now
        self.slot(s).core_tl.store(super::vs::CORE_TL_ASKED, Ordering::Release);
        let _ = self.slot(s).backend.compare_exchange(i, u32::MAX, Ordering::AcqRel, Ordering::Acquire);
        let c = self.streams.get_mut(&s).unwrap();
        let Pre { mut ro, tee, .. } = pre;
        match tee.filter(|_| !idle) {
            Some(tee) => {
                unsafe { (*c.st).rpos.store(tee.rd, Ordering::Release) };
                ro.commit(tee.c_e, tee.generation, tee.latch_applied, None, tee.hide_shift);
                c.pump = Some(tee);
            }
            None => {
                // idle: the player's next frame told for the instant the direct backend's next
                // frame is heard, landed when the renderer's mapping says (`service_render`)
                let ahead = m_now.map_or(0.0, |m| (dma_p as f64 - m).max(0.0));
                let t0 = now + (ahead * 1e9 / rate as f64) as u64;
                ro.hold = Some(crate::render::Hold { t0, c_sw: main_c_e, applied: main_applied, woke: false, spot: false, since: crate::shm::now_raw_ns(), made: crate::shm::now_raw_ns(), stood: None });
                // a landing made on the backend is no ring frame's (the START record says it)
                if let Some(p) = c.pump.as_mut() {
                    p.landed = None;
                }
            }
        }
        ro.reanchor();
        c.rout = Some(ro);
        c.claim_asked = false;
        c.cut_seen_ns = 0;
        // the renderer's output: this backend's stream, its timeline the holder's again
        self.set_stream_slot(i as usize, r);
        let rc = self.streams.get_mut(&r).unwrap();
        rc.shadow = None;
        rc.out = Some(out);
        self.slot(r).backend.store(i, Ordering::Release);
        self.slot(r).core_tl.store(0, Ordering::Release);
        self.route_switched = true;
        self.trim.reset();
        self.render_by_trim = None;
        self.trim_route(i as usize);
        log!("stream {s}: spliced to the renderer at client frame {main_c_e}{}: its output from its frame {n_p} on backend {i}, make before break", if idle { " (idle)" } else { "" });
        true
    }
}
