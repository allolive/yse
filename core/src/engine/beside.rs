// SPDX-License-Identifier: GPL-2.0-or-later
//! HDMI alongside Virtual Sound: a player stream on the renderer route plays on the card's HDMI
//! too, exactly as it plays there with no renderer.
//!
//! The renderer says so (HELLO or SET, `rflag::BESIDE`) when its output is not the HDMI (an
//! analog, S/PDIF or USB output of its own) and its user asked for it. Then:
//!
//! - **the format** is the one the HDMI gets with Virtual Sound off: the player is offered the
//!   card's capabilities and told the renderer decodes nothing (engine/vscaps.rs,
//!   `Renderer::said_codecs`), so it sends what its passthrough and speaker settings say. The
//!   renderer takes that stream; the HDMI gets it unchanged, its channels put back where the
//!   card plays them (`vscaps::card_map_for`);
//! - **the content** is the player's own frames, taken from its ring as it writes them (`tee`),
//!   before anything the renderer route does to them: no landing of the Virtual Sound offset,
//!   no live re-land, no hold silence;
//! - **the delay**: each frame is heard on the HDMI when it is heard there with Virtual Sound
//!   off: at the instant its told delay says plus the picture's δ the stream's landing took (a
//!   backend lands H = δ; the renderer route lands H = δ less the Virtual Sound offset). The
//!   told delay is the player's, from the renderer's mapping: it never moves for the HDMI. The
//!   HDMI's own pipeline (its DMA and FIFO, read from its pointer as `off_land` reads it) places
//!   the frames, so its latency is its own, the renderer's its own;
//! - **the clock**: the HDMI's clock is the card's. Where the clock trim reaches it and the
//!   renderer route does not use it (the renderer's output on a clock of its own), the trim
//!   follows the HDMI's displacement, measured each tick; the renderer keeps its rate;
//! - **joining and leaving**: a join mid-stream fades in over `FADE_NS`, a leave fades out over
//!   as much and closes the backend; Silent writes nothing to the HDMI, never a mute. A seek, a
//!   flush or a new generation cuts the HDMI's tail and lands again, as a backend does;
//!   a pause stops the frames and the next ones go where the clock puts them when it runs again
//!   (nothing played twice, nothing skipped).

use std::sync::atomic::Ordering;

use super::*;

/// the join's and the leave's fade (render::fade_gain's shape), as long as a lip-sync cut's
pub const FADE_NS: u64 = super::reland::FADE_NS;

/// A frame is placed again (silence ahead of it, or the frames whose instant has passed
/// skipped) when the HDMI is this far off its instant: twice the clock trim's deadband, which
/// it holds the HDMI inside where it reaches it. Further off is a step (the holder padding
/// under a late tick, a landing's new δ), never the clock's drift under the trim
pub const RELAND_NS: f64 = 2.0 * crate::trim::DEADBAND_S * 1e9;
const _: () = assert!(RELAND_NS > crate::trim::DEADBAND_S * 1e9);

/// the HDMI copy of a player stream on the renderer route
pub(super) struct Beside {
    /// the backend: posted (OPEN) until `opened`
    be: Option<usize>,
    opened: bool,
    out: Option<BeOut>,
    /// the stream's frame bytes, the HDMI's, a sample's
    fb_in: usize,
    fb_out: usize,
    sb: usize,
    format: i32,
    iec: bool,
    rate: u32,
    /// for each of the HDMI's channels, the stream's that goes there (None: silence)
    from: Vec<Option<usize>>,
    chmap_out: (u32, [u32; MAX_CH]),
    channels_out: u32,
    /// the player's frames [first, end) of generation `gen`, as written (the tee)
    buf: Vec<u8>,
    cap: u64,
    first: u64,
    end: u64,
    generation: u32,
    /// the newest latch the tee has seen
    seen: u32,
    /// a latch whose frames wait for it to be applied: (its first client frame, its seq)
    stop_at: Option<(u64, u32)>,
    /// the client frame written next; None: placed again before the next write
    next: Option<u64>,
    /// the first client frame not written yet: a placement never goes before it (nothing is
    /// played twice); 0 after a cut or a new generation
    unwritten: u64,
    /// a cut owed to the HDMI's tail (a flush, a new generation): asked at the next feed
    cut_owed: bool,
    /// the first landing is a join (faded in); those after it are not
    joined: bool,
    fade_in_left: u64,
    /// leaving: the fade out is written, the backend write-closed and let go
    leaving: bool,
    /// it uses the clock trim
    trims: bool,
    /// the frames written this tick, in the HDMI's format (kept: nothing allocated on the tick)
    scratch: Vec<u8>,
    /// the last displacement said in the log, and when (so a moving one is said, not every tick)
    said: (f64, u64),
}

/// the HDMI's displacement against its instant, ns: positive, the frame is heard later than it
/// should be. `t_next`, when the next frame written is heard (its pointer, its DMA and FIFO);
/// `due`, the instant it should be
pub fn displacement_ns(t_next: f64, due: f64) -> f64 {
    t_next - due
}

/// The instant client frame `w` of the timeline `tl` is heard on the HDMI: what the player was
/// told for it (H and the live re-lands' shift hidden: `h_total`, frames) plus the picture's δ
/// (`delta_ns`) the landing took, as a backend lands it
pub fn due_ns(tl: &crate::timeline::Snapshot, w: u64, h_total: i64, delta_ns: f64) -> f64 {
    tl.t0_ns as f64 + ((tl.e - tl.x0) as f64 + w as f64 - tl.c_e as f64 - h_total as f64) * tl.ns_per_frame + delta_ns
}

/// The client frame due at instant `t` on the HDMI (`due_ns` the other way), fractional
pub fn frame_due_at(tl: &crate::timeline::Snapshot, t: f64, h_total: i64, delta_ns: f64) -> f64 {
    (t - delta_ns - tl.t0_ns as f64) / tl.ns_per_frame - (tl.e - tl.x0) as f64 + tl.c_e as f64 + h_total as f64
}

/// a frame of the stream's in the HDMI's channels (`from`), `sb` bytes a sample
pub fn remap(src: &[u8], dst: &mut [u8], from: &[Option<usize>], sb: usize) {
    for (j, f) in from.iter().enumerate() {
        let d = &mut dst[j * sb..(j + 1) * sb];
        match f {
            Some(i) => d.copy_from_slice(&src[i * sb..(i + 1) * sb]),
            None => d.fill(0),
        }
    }
}

/// the join's gain for its k-th frame of n (rising), the leave's falling (render::fade_gain)
pub fn fade_in_gain(k: u64, n: u64) -> f64 {
    crate::render::fade_gain(n - 1 - k.min(n - 1), n)
}

impl Beside {
    /// the tee's copy of client frame `w` (it is there: first <= w < end)
    fn frame(&self, w: u64) -> &[u8] {
        let at = (w % self.cap) as usize * self.fb_in;
        &self.buf[at..at + self.fb_in]
    }

    /// the frames [w, w + n) in the HDMI's format into `scratch`, the join's fade applied
    fn render(&mut self, w: u64, n: u64, fade_len: u64) {
        let mut b = std::mem::take(&mut self.scratch);
        b.clear();
        b.resize(n as usize * self.fb_out, 0);
        let same = self.iec || self.from.iter().enumerate().all(|(j, f)| *f == Some(j)) && self.fb_in == self.fb_out;
        for k in 0..n {
            let dst = &mut b[k as usize * self.fb_out..(k as usize + 1) * self.fb_out];
            if same {
                dst.copy_from_slice(self.frame(w + k));
            } else {
                remap(self.frame(w + k), dst, &self.from, self.sb);
            }
            if !self.iec && self.fade_in_left > 0 {
                let i = fade_len - self.fade_in_left;
                crate::render::scale_frame(dst, self.format, fade_in_gain(i, fade_len));
                self.fade_in_left -= 1;
            }
        }
        self.scratch = b;
    }

    /// a bitstream's next burst start at or after `w` in the tee, if it has one
    fn burst_at_or_after(&self, w: u64) -> Option<u64> {
        (w.max(self.first)..self.end).find(|&k| crate::iec::sync_at(self.frame(k)))
    }
}

impl Engine {
    /// HDMI is wanted alongside the renderer for stream `s` (on the renderer route alone: not
    /// while it switches or lands an Off)
    pub(super) fn beside_wanted(&self, s: usize) -> bool {
        let Some(c) = self.streams.get(&s) else { return false };
        self.beside() && !self.renderer.as_ref().is_some_and(|r| r.lost) && c.role == role::PLAYER && c.rout.as_ref().is_some_and(|r| !r.off_hold) && c.out.is_none() && c.pump.is_some()
    }

    /// The HDMI copy made (the format it plays in), or None when the card plays none for it
    fn beside_new(&self, s: usize) -> Option<Beside> {
        let c = self.streams.get(&s)?;
        let f = c.format();
        let fb_in = rd!(c.st, frame_bytes) as usize;
        let sb = sample_bytes(f.format)? as usize;
        let card = self.card_caps();
        let (channels_out, from, chmap_out) = if f.iec {
            (f.channels, (0..f.channels as usize).map(Some).collect(), (0, [0; MAX_CH]))
        } else {
            let (n, pos) = self.stream_chmap(c.st, c.role);
            let stream = Chmap { n, pos };
            match card.as_ref().and_then(|k| super::vscaps::card_map_for(&stream, k)).filter(|_| n == f.channels) {
                Some((m, from)) => (m.n, from, (m.n, m.pos)),
                // no maps to place them by (a card that offers none): as written, as with no renderer
                None => (f.channels, (0..f.channels as usize).map(Some).collect(), (n, pos)),
            }
        };
        let fb_out = if f.iec { fb_in } else { channels_out as usize * sb };
        // what the player's ring holds and a second: the frames the HDMI still waits for its
        // instant (the renderer's latency less the HDMI's, under half a second on the box) fit
        // twice. Its pages are the kernel's zero page until the tee writes them, a few a tick
        let cap = rd!(c.st, ring_frames) as u64 + f.rate as u64;
        Some(Beside {
            be: None,
            opened: false,
            out: None,
            fb_in,
            fb_out,
            sb,
            format: f.format,
            iec: f.iec,
            rate: f.rate,
            from,
            chmap_out,
            channels_out,
            buf: vec![0u8; cap as usize * fb_in],
            cap,
            first: 0,
            end: 0,
            generation: 0,
            seen: 0,
            stop_at: None,
            next: None,
            unwritten: 0,
            cut_owed: false,
            joined: false,
            fade_in_left: 0,
            leaving: false,
            trims: false,
            scratch: Vec::new(),
            said: (0.0, 0),
        })
    }

    /// Before the stream's pump takes anything this tick: the HDMI copy begun or let go as
    /// wanted, and the player's frames written since the last tick copied (the tee), with the
    /// latches that cut them
    pub(super) fn beside_tee(&mut self, s: usize) {
        let want = self.beside_wanted(s);
        let has = self.streams.get(&s).is_some_and(|c| c.beside.is_some());
        if want && !has {
            let Some(mut b) = self.beside_new(s) else { return };
            let c = &self.streams[&s];
            let inp = c.input();
            // from the oldest frame the player's ring still holds that the pump has not taken
            // (frames before it are the renderer's already: the join lands on its instant)
            let w = inp.wpos();
            let rp = c.pump.as_ref().map_or(w, |p| p.rd);
            (b.first, b.end, b.seen) = (rp, rp, inp.latch_seq());
            b.generation = c.pump.as_ref().map_or(0, |p| p.generation);
            log!("stream {s}: HDMI alongside Virtual Sound: {} on the card, {} channels{}", if b.iec { "the bitstream" } else { "PCM" }, b.channels_out, if b.from.iter().enumerate().all(|(j, f)| *f == Some(j)) { "" } else { " (the card's channel order)" });
            self.streams.get_mut(&s).unwrap().beside = Some(b);
        } else if !want && has {
            let b = self.streams.get_mut(&s).unwrap().beside.as_mut().unwrap();
            if !b.leaving {
                b.leaving = true;
                log!("stream {s}: HDMI alongside Virtual Sound ends: faded out, its backend closes");
            }
        }
        let Some(c) = self.streams.get_mut(&s) else { return };
        let inp = c.input();
        let st = c.st;
        let Some(b) = c.beside.as_mut() else { return };
        let seq = inp.latch_seq();
        while b.seen != seq {
            let q = b.seen.wrapping_add(1);
            let l = inp.latch(q);
            match l.kind {
                latch::GEN => {
                    // a new generation: client frames start again; what is queued is cut
                    (b.first, b.end, b.generation) = (l.wpos, l.wpos, l.generation);
                    b.next = None;
                    b.unwritten = 0;
                    b.cut_owed = true;
                    b.stop_at = Some((l.wpos, q));
                }
                latch::FLUSH | latch::DROP => {
                    // the player flushed: nothing before its mark plays; the HDMI's tail is cut
                    b.first = b.first.max(l.wpos.min(b.end));
                    if b.end < l.wpos {
                        (b.first, b.end) = (l.wpos, l.wpos);
                    }
                    b.next = None;
                    b.cut_owed = true;
                    b.stop_at = Some((l.wpos, q));
                }
                _ => {
                    // a landing or a timed start: the frames from its mark go where the timeline
                    // with it applied says (a backend inserts or drops there)
                    if b.stop_at.is_none() {
                        b.stop_at = Some((l.wpos, q));
                    }
                }
            }
            b.seen = q;
        }
        let w = inp.wpos();
        let ring = rd!(st, ring_frames) as u64;
        if b.end < w.saturating_sub(ring) {
            // never on a tick that keeps its pace: the player wrote a ring's worth since the last
            log!("DEFECT stream {s}: HDMI alongside missed {} frames the player wrote (a tick late by a ring): placed again", w - ring - b.end);
            (b.first, b.end) = (w - ring, w - ring);
            b.next = None;
        }
        while b.end < w {
            // straight into the tee, up to its wrap at a time
            let at = b.end % b.cap;
            let n = (w - b.end).min(b.cap - at);
            let (from, to) = (at as usize * b.fb_in, (at + n) as usize * b.fb_in);
            inp.read(b.end, n as usize, &mut b.buf[from..to]);
            b.end += n;
            if b.end - b.first > b.cap {
                b.first = b.end - b.cap;
                if b.next.is_some_and(|n| n < b.first) {
                    b.next = None;
                }
            }
        }
    }

    /// After the stream's timeline is published this tick: the HDMI fed to its instant
    pub(super) fn beside_feed(&mut self, s: usize, now: u64) {
        let Some(mut b) = self.streams.get_mut(&s).and_then(|c| c.beside.take()) else { return };
        if b.leaving {
            self.beside_leave(s, b);
            return;
        }
        self.beside_step(s, &mut b, now);
        if let Some(c) = self.streams.get_mut(&s) {
            c.beside = Some(b);
        }
    }

    fn beside_step(&mut self, s: usize, b: &mut Beside, now: u64) {
        // the backend: placed on the card's PCM for the HDMI's format once it is free
        let Some(i) = b.be else {
            let mut f = self.streams[&s].format();
            f.channels = b.channels_out;
            let Ok(class) = route::route(self.cfg.family, &self.cfg.pcms, &f) else { return };
            // the PCM still carries something (a stream's backend playing out after it went to
            // the renderer): one PCM opens once, so later
            if (0..MAX_BACKENDS).any(|k| matches!(self.hstate(k), bstate::PREPARED | bstate::RUNNING) && name_str(&rd!(self.be(k), pcm)) == class.pcm) {
                return;
            }
            let pump = Pump::new(b.fb_out, class.iec, class.format, class.channels as usize, class.rate, class.codec);
            if let Some(k) = self.open_backend(&class, s, b.fb_out, b.chmap_out, None, &pump) {
                b.be = Some(k);
                log!("stream {s}: HDMI alongside: backend {k} opening on {}", class.pcm);
            }
            return;
        };
        if !b.opened {
            match self.answered(i) {
                None => return,
                Some(Err(e)) => {
                    log!("stream {s}: HDMI alongside: backend {i} did not open ({e}): tried again");
                    b.be = None;
                    return;
                }
                Some(Ok(())) => {
                    b.out = Some(BeOut::new(self.sess_map.ptr, self.be(i), b.fb_out));
                    b.opened = true;
                }
            }
        }
        // the clock trim follows the HDMI where it reaches it and the renderer route does not use it
        if !b.trims && self.trim.kernel() && self.render_by_trim == Some(false) {
            b.trims = true;
            let hdmi = self.cfg.pcms.hdmi.as_deref().unwrap_or_default();
            let role = if name_is(&rd!(self.be(i), pcm), hdmi) { Role::Hdmi } else { Role::Surround71 };
            self.trim.route(crate::trim::reaches(self.cfg.family, role));
            log!("stream {s}: HDMI alongside: its clock drift goes to the clock trim");
        }
        // The holder pads a backend no stream of its own plays on (a carrier) up to its start fill
        // whenever its core ring is empty, and the copy's next frames go after the pads: so the
        // core's frames keep the DMA over the start fill until the next tick (the pipeline target
        // past it), and no pad goes in while the HDMI plays
        let Some(mut out) = b.out.take() else { return };
        let target = rd!(out.be, start_frames) as u64 + Self::target_frames(&self.cfg, b.rate);
        self.beside_write(s, b, &mut out, target, now);
        b.out = Some(out);
    }

    fn beside_write(&mut self, s: usize, b: &mut Beside, out: &mut BeOut, target: u64, now: u64) {
        let be = out.be;
        let c = &self.streams[&s];
        let pump = c.pump.as_ref();
        // a cut owed (a flush, a new generation): what the HDMI holds past its driver point goes
        if b.cut_owed {
            b.cut_owed = false;
            let w = out.written();
            crate::pump::Output::commit(out, b.end, b.generation, 0, Some(w), 0);
        }
        if rd!(be, cut_seq) != unsafe { (*be).cut_done.load(Ordering::Acquire) } {
            return; // the holder has not cut yet: where the next frame goes is not known
        }
        let (x_hw, ns) = hw_line(be);
        if ns == 0 {
            // not running yet: silence up to its start fill (a join: nothing played there before)
            let f = crate::pump::Output::fill(out);
            let start = rd!(be, start_frames) as u64;
            if f < start {
                beside_silence(b, out, pump, (start - f) as usize);
                crate::pump::Output::commit(out, b.end, b.generation, 0, None, 0);
            }
            return;
        }
        let Some(next_at) = dma_next(be, out.written()) else { return };
        let m = unsafe { (*be).fifo_live_mframes.load(Ordering::Acquire) };
        let fifo = if m != 0 { m as f64 / 1000.0 } else { rd!(be, fifo_frames) as f64 };
        let npf = 1e9 / b.rate as f64;
        let t_next = ns as f64 + (next_at as f64 - x_hw + fifo) * npf;
        // the player's timeline, with every latch the tee saw before the next frame applied
        let tl = crate::timeline::Snapshot::read(unsafe { &*c.st }).filter(|t| t.running && t.generation == b.generation && t.ns_per_frame > 0.0);
        if let Some((at, q)) = b.stop_at
            && tl.is_some_and(|t| (t.latch_applied.wrapping_sub(q) as i32) >= 0)
        {
            b.stop_at = None;
            if b.next.is_none_or(|n| n >= at) {
                b.next = None;
            }
        }
        // paused, or another generation not applied yet: nothing written, what was plays out
        let Some(tl) = tl else { return };
        let inp = c.input();
        let h_total = if tl.latch_applied == 0 { 0 } else { inp.latch(tl.latch_applied).hide } + tl.hide_shift;
        let delta = super::reland::delta_used(&c.landing).unwrap_or(0.0);
        let fade_len = (b.rate as u64 * FADE_NS).div_ceil(1_000_000_000);
        let before_stop = |n: u64, b: &Beside| b.stop_at.is_none_or(|(at, _)| n < at);
        // where the next frame goes: placed again when it is off its instant by a step (once it
        // is written: the player's frames run out at its end, and the carrier plays on)
        if let Some(n) = b.next
            && before_stop(n, b)
            && n < b.end
        {
            let d = displacement_ns(t_next, due_ns(&tl, n, h_total, delta));
            if d.abs() > RELAND_NS {
                log!("stream {s}: HDMI alongside {:.3} ms off its instant at client frame {n}: placed again", d / 1e6);
                b.next = None;
            } else {
                if b.trims {
                    self.trim.residual_measured(0.0, d, now);
                }
                if now.saturating_sub(b.said.1) >= 10_000_000_000 && (d - b.said.0).abs() > crate::trim::DEADBAND_S * 1e9 {
                    b.said = (d, now);
                    log!("stream {s}: HDMI alongside {:+.3} ms from its instant{}", d / 1e6, if b.trims { "" } else { " (no clock trim reaches it)" });
                }
            }
        }
        if b.next.is_none() {
            let exact = frame_due_at(&tl, t_next, h_total, delta);
            // never a frame before the oldest kept, nor one written already (a resume, or the
            // frames running out at the stream's end, goes on from the first not written, its
            // instant ahead: silence up to it); a frame whose instant passed is not played late
            let mut w = exact.ceil().max(b.first.max(b.unwritten) as f64) as u64;
            if b.iec {
                match b.burst_at_or_after(w) {
                    Some(k) => w = k,
                    None => return, // its next burst not written yet
                }
            }
            if w >= b.end || !before_stop(w, b) {
                return; // its frame not written yet, or a latch before it not applied yet
            }
            let lead = (w as f64 - exact).round().max(0.0) as usize;
            if lead > 0 {
                beside_silence(b, out, pump, lead);
            }
            b.next = Some(w);
            if !b.joined {
                b.joined = true;
                b.fade_in_left = if b.iec { 0 } else { fade_len };
            }
            if b.trims {
                self.trim.reanchor();
            }
            log!("stream {s}: HDMI alongside placed: client frame {w} (due at {exact:.3}), after {lead} frames of silence; its next frame plays in {:.2} ms", (t_next - now as f64) / 1e6);
        }
        let Some(mut n) = b.next else { return };
        let limit = b.stop_at.map_or(b.end, |(at, _)| at.min(b.end));
        let want = target.saturating_sub(crate::pump::Output::fill(out));
        let mut to = (n + want).min(limit);
        if b.iec && to < limit {
            // whole bursts only: up to the burst start at or after the target
            to = b.burst_at_or_after(to).unwrap_or(limit).min(limit);
        }
        while n < to {
            // a bitstream unit by unit (each a burst: the backend's cuts never break one)
            let unit_end = if b.iec { b.burst_at_or_after(n + 1).unwrap_or(to).min(to) } else { to };
            b.render(n, unit_end - n, fade_len);
            crate::pump::Output::write(out, &b.scratch);
            n = unit_end;
        }
        b.next = Some(n);
        b.unwritten = b.unwritten.max(n);
        crate::pump::Output::commit(out, n, b.generation, 0, None, 0);
    }

    /// Leaving: the next frames faded out, the backend write-closed (it plays out what it holds
    /// and the holder closes it); the copy goes
    fn beside_leave(&mut self, s: usize, mut b: Beside) {
        let Some(i) = b.be else { return };
        if !b.opened {
            // an OPEN still posted: closed once answered
            self.close_later(i);
            log!("stream {s}: HDMI alongside let go of backend {i} before it opened");
            return;
        }
        let be = self.be(i);
        b.fade_in_left = 0;
        if let (Some(mut out), Some(n), false) = (b.out.take(), b.next, b.iec) {
            let fade = ((b.rate as u64 * FADE_NS).div_ceil(1_000_000_000)).min(b.end.saturating_sub(n));
            if fade > 0 {
                b.render(n, fade, 0);
                for k in 0..fade {
                    let f = &mut b.scratch[k as usize * b.fb_out..(k as usize + 1) * b.fb_out];
                    crate::render::scale_frame(f, b.format, crate::render::fade_gain(k, fade));
                }
                crate::pump::Output::write(&mut out, &b.scratch);
            }
            crate::pump::Output::commit(&mut out, n + fade, b.generation, 0, None, 0);
        }
        seq_write(unsafe { &(*be).cseq }, || wr!(be, 1u32, write_closed));
        if b.trims {
            self.trim.route(false);
        }
        log!("stream {s}: HDMI alongside let go of backend {i}: it plays out what it holds and closes");
    }

    /// The backend `i` is a stream's HDMI copy (it carries that stream as far as placing goes)
    pub(super) fn beside_on(&self, i: usize) -> Option<usize> {
        self.streams.iter().find(|(_, c)| c.beside.as_ref().is_some_and(|b| b.be == Some(i))).map(|(&s, _)| s)
    }

    /// The stream ended (its STREAM_GONE): its HDMI copy plays out what it holds and closes
    pub(super) fn beside_gone(&mut self, s: usize, b: Beside) {
        match (b.be, b.opened) {
            (Some(i), true) => {
                let be = self.be(i);
                seq_write(unsafe { &(*be).cseq }, || wr!(be, 1u32, write_closed));
                if b.trims {
                    self.trim.route(false);
                }
                log!("stream {s} gone: its HDMI copy on backend {i} plays out and closes");
            }
            (Some(i), false) => self.close_later(i),
            _ => {}
        }
    }

    /// A stream that leaves the renderer route lets its HDMI copy go first (it plays on the same
    /// PCM, which opens once): true while that copy still holds the PCM
    pub(super) fn beside_blocks(&mut self, s: usize) -> bool {
        if let Some(b) = self.streams.get_mut(&s).and_then(|c| c.beside.take()) {
            log!("stream {s}: leaves the renderer route: its HDMI copy goes first");
            self.beside_leave(s, b);
        }
        (0..MAX_BACKENDS).any(|k| {
            matches!(self.hstate(k), bstate::PREPARED | bstate::RUNNING) && self.carriers(k).is_none() && rd!(self.be(k), stream_slot) == s as u32 && rd!(self.be(k), write_closed) != 0
        }) || (0..MAX_BACKENDS).any(|k| self.busy(k) && rd!(self.be(k), stream_slot) == s as u32 && self.reap.contains(&k))
    }
}

/// Where in the DMA the core frame after `written` goes: after everything the DMA holds (pads a
/// carrier got past the last core frame included: they are not cut for a backend no stream plays
/// on) and the core frames not copied yet. None if the holder moved between the reads throughout
fn dma_next(be: *mut Backend, written: u64) -> Option<u64> {
    for _ in 0..8 {
        let (r, end) = core_pos(be)?;
        let appl = unsafe { (*be).hw_appl.load(Ordering::Acquire) };
        if core_pos(be) == Some((r, end)) {
            return Some(end.max(appl) + (written - r));
        }
    }
    None
}

/// `n` frames of silence on the HDMI copy: zeros (PCM), or the stream's pause bursts (a
/// bitstream: the HDMI's frame is the stream's)
fn beside_silence(b: &Beside, out: &mut BeOut, pump: Option<&Pump>, n: usize) {
    match (b.iec, pump) {
        (true, Some(p)) => p.write_silence(n, out),
        _ => crate::pump::Output::write(out, &vec![0u8; n * b.fb_out]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timeline::Snapshot;

    fn tl() -> Snapshot {
        Snapshot { running: true, generation: 1, x0: 1000, t0_ns: 5_000_000_000, ns_per_frame: 1e9 / 48000.0, e: 1480, c_e: 2000, ..Default::default() }
    }

    /// A frame's HDMI instant is the instant the player was told for it, plus δ: H (δ less the
    /// Virtual Sound offset) is not in it, so the offset is not
    #[test]
    fn the_hdmi_instant_is_the_told_one_plus_delta() {
        let t = tl();
        let npf = 1e9 / 48000.0;
        // told: frame 2000 (c_e) is 480 frames past the driver point x0 at t0
        assert!((due_ns(&t, 2000, 0, 0.0) - (5e9 + 480.0 * npf)).abs() < 1e-3);
        // H of 96 frames hidden from the told delay (δ 3 ms, an offset of 1 ms: H = 2 ms):
        // the HDMI hears it at the told instant plus δ, the renderer at plus H
        let h = 96;
        let told = 5e9 + (480.0 - h as f64) * npf;
        assert!((due_ns(&t, 2000, h, 3e6) - (told + 3e6)).abs() < 1e-3);
        // and back
        let w = frame_due_at(&t, due_ns(&t, 2123, h, 3e6), h, 3e6);
        assert!((w - 2123.0).abs() < 1e-9, "{w}");
    }

    /// A live re-land moves H and the timeline's end together (the told delay unmoved): a frame
    /// already in the HDMI's queue keeps its instant
    #[test]
    fn a_live_re_land_moves_no_hdmi_instant() {
        let t = tl();
        let before = due_ns(&t, 1900, 10, 0.0);
        // 48 frames of silence inserted after the ring's newest frame: e and H move by 48
        let mut u = t;
        u.e += 48;
        u.hide_shift += 48;
        assert!((due_ns(&u, 1900, 10 + 48, 0.0) - before).abs() < 1e-3);
        // the player's next 48 frames dropped: c_e moves past them, H back by 48
        let mut v = t;
        v.c_e += 48;
        assert!((due_ns(&v, 1900, 10 - 48, 0.0) - before).abs() < 1e-3);
    }

    #[test]
    fn displacement_is_positive_when_the_hdmi_is_late() {
        assert_eq!(displacement_ns(1_000_500.0, 1_000_000.0), 500.0);
    }

    #[test]
    fn channels_go_where_the_card_plays_them() {
        // 2 bytes a sample; the stream FL FR RL RR FC LFE, the card FL FR LFE FC RL RR
        let src: Vec<u8> = (0..6u8).flat_map(|c| [c, 0x10 + c]).collect();
        let from = [Some(0), Some(1), Some(5), Some(4), Some(2), Some(3)];
        let mut dst = vec![0u8; 12];
        remap(&src, &mut dst, &from, 2);
        assert_eq!(dst, vec![0, 0x10, 1, 0x11, 5, 0x15, 4, 0x14, 2, 0x12, 3, 0x13]);
        // a channel the stream has not: silence
        let mut dst = vec![0xffu8; 4];
        remap(&src, &mut dst, &[Some(1), None], 2);
        assert_eq!(dst, vec![1, 0x11, 0, 0]);
    }

    #[test]
    fn the_join_rises_and_the_leave_falls() {
        let n = 480;
        assert!(fade_in_gain(0, n) < 0.001);
        assert!(fade_in_gain(n - 1, n) > 0.999);
        assert!((1..n).all(|k| fade_in_gain(k, n) >= fade_in_gain(k - 1, n)));
        assert!(crate::render::fade_gain(0, n) > 0.999 && crate::render::fade_gain(n - 1, n) < 0.001);
    }
}
