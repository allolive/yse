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

/// YSE_CORE_FAULT=beside-slow-place (the rig): a placement's tick outlasts the holder's next
/// tick between its read of the DMA and its commit (two holder ticks asleep there), as a tick
/// whose work (a resampled first write of the pipeline target) or wakeup runs past the holder's
fn fault_beside_slow_place() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::engine::core_fault() == Some("beside-slow-place"))
}

/// YSE_CORE_FAULT=beside-place-gap (the rig): a placement's commit is followed by two holder
/// ticks asleep before the frames after it are written and committed, as a tick whose work after
/// the placement (a first write read between frames, in a debug build, on a loaded host)
/// outlasts the holder's next tick
fn fault_beside_place_gap() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::engine::core_fault() == Some("beside-place-gap"))
}

/// YSE_CORE_FAULT=beside-chunk-gap (the rig): after a placement, the commit of its first holder
/// tick's frames is followed by three holder ticks asleep before the rest of them are made, as a
/// tick whose read between frames (a debug build, a loaded host) outlasts the holder's next ticks.
/// And the resume's placement is placed again once, on its own instant, when its first frame is
/// `CHUNK_GAP_REPLACE_FRAMES` from the DMA pointer, as a renderer whose timing moved then (a
/// late word of its output going on; in the rig's own pause it comes some 2 to 5 ms after the
/// placement, the frame 20 ms out): the cut leaves the DMA short of the start fill, and the
/// holder finds the re-placement's first tick of frames there and its ring empty
fn fault_beside_chunk_gap() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::engine::core_fault() == Some("beside-chunk-gap"))
}

/// YSE_CORE_FAULT=beside-late-replace (the rig): the resume's placement is placed again once, on
/// its own instant, when its first frame is within a holder tick past the nearest a placement's cut
/// can reach (as a renderer whose word of its output going on comes that late), and the commit of
/// its first holder tick's frames is followed by four holder ticks asleep before the rest, a tick
/// as late as the pipeline's lead allows (core_late_ns)
fn fault_beside_late_replace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::engine::core_fault() == Some("beside-late-replace"))
}

/// (beside-chunk-gap: a placement whose first chunk is not committed yet)
static CHUNK_GAP_OWED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// (beside-chunk-gap: the resume's placement not placed again yet)
static CHUNK_GAP_REPLACE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// (beside-chunk-gap: 12 ms at 48 kHz, the re-placement's DMA then short of the start fill)
const CHUNK_GAP_REPLACE_FRAMES: f64 = 576.0;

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
    /// the marks of the LAND and SPOT latches seen after it, in order: each the stop in turn,
    /// so the frames from each are placed again where the timeline with it applied says
    stops_after: Marks,
    /// the client frame written next; None: placed again before the next write
    next: Option<u64>,
    /// where between `next` and the frame after it the next frame is read (the copy's speed)
    frac: f64,
    /// whole frames the copy's speed asked (`Follow::take_hold`) not walked yet (positive: read
    /// ahead), walked at the speed's limit and landed on exactly (`beside_resampled`)
    hold: f64,
    /// the copy's speed (`resample`): PCM on a clock no trim reaches
    follow: crate::resample::Follow,
    /// the renderer's speed asked while the HDMI leads (a bitstream on a clock no trim reaches)
    vs_follow: crate::resample::Follow,
    /// the holder's pad frames on the backend when last read (`pad_total`): silence it put into
    /// the copy's stream steps the copy's displacement, which is not its clock's drift
    pads_seen: u64,
    /// the holder padded since the last write: the next resampled write's first commit covers
    /// the holder's next wake (`beside_resampled`)
    catch_up: bool,
    /// the player is told from the copy's clock (`hdmi_leads`)
    leads: bool,
    /// the copy stopped (a pause, the player's frames run out): placed again when it goes on
    held: bool,
    /// a handover waits for the read to come to a whole frame (`beside_handover`)
    align: bool,
    /// the first client frame not written yet: a placement never goes before it (nothing is
    /// played twice); 0 after a cut or a new generation. And where between it and the frame
    /// after it the next frame was to be read (the copy's speed, `frac`): a placement going on
    /// from it goes on from there. From the whole frame, the copy read again what it had read
    /// past it before a pause (the rig: 0.5 to 0.9 of a frame, the copy read that far between
    /// its frames)
    unwritten: u64,
    unwritten_frac: f64,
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
    /// the last placement's first frame while the HDMI has not played it: a step of the
    /// timeline seen before then places it again (`beside_write`)
    unheard: Option<Unheard>,
    /// what the renderer's timing moves had moved its line by (`RenderOut::shifted_ns`) when
    /// the copy was placed, or last walked: a move since is a known step of its instant
    shifted: Option<f64>,
}

/// The marks queued behind the copy's stop (`Beside::stops_after`): (a latch's first client
/// frame, its seq), oldest first, held in the copy itself: no heap, so nothing is allocated
/// for it when the copy is made on the tick, and nothing grows as marks queue. Room for every
/// latch record the player's stream holds (LATCHES): a mark leaves once its latch is applied,
/// and a latch the stream no longer holds the record of (more than LATCHES written and not
/// applied: the player's ring of them written over) has no mark to read. Full, which takes
/// that (or a copy held, a pause, through more than LATCHES landings), the newest mark queued
/// is made the one coming: the frames from it are then placed by the check at the newer mark
/// (placed again if its timeline moves them a frame or more). Kept to the latest per kind
/// instead, a SPOT's mark and a LAND's would swap order, and a stop would wait on a mark
/// behind the frames written
#[derive(Clone, Copy, Default)]
struct Marks {
    at: [(u64, u32); LATCHES],
    head: usize,
    len: usize,
}

impl Marks {
    fn push_back(&mut self, m: (u64, u32)) {
        if self.len == LATCHES {
            self.at[(self.head + LATCHES - 1) % LATCHES] = m;
            return;
        }
        self.at[(self.head + self.len) % LATCHES] = m;
        self.len += 1;
    }

    fn pop_front(&mut self) -> Option<(u64, u32)> {
        if self.len == 0 {
            return None;
        }
        let m = self.at[self.head];
        (self.head, self.len) = ((self.head + 1) % LATCHES, self.len - 1);
        Some(m)
    }

    fn clear(&mut self) {
        self.len = 0;
    }
}

/// A placement's first frame not played yet: its slot in the backend's DMA, its client frame,
/// and the fade-in left at the placement (a join's); and what its instant stood on then (`Cause`)
#[derive(Clone, Copy)]
struct Unheard {
    slot: u64,
    w: u64,
    frac: f64,
    fade_in_left: u64,
    on: Cause,
}

/// What a placement's instant stands on: the player's timeline (where its line puts the placed
/// frame, its hide), the landing's delta, and on the renderer route the renderer's line
/// (`RenderOut::line`: its fit's epoch and why it last started over; None: its declared latency)
#[derive(Clone, Copy, PartialEq)]
struct Cause {
    /// the instant the timeline's line tells for the placed frame, ns (hide and delta apart).
    /// Not the line's anchor (x0, t0): every publish moves the anchor along the same line
    line: f64,
    hide: i64,
    delta: f64,
    renderer: Option<crate::render::RLine>,
}

impl Cause {
    /// what client frame `w`'s instant stands on
    fn of(tl: &crate::timeline::Snapshot, w: u64, hide: i64, delta: f64, ro: Option<&crate::render::RenderOut>) -> Cause {
        Cause { line: due_ns(tl, w as f64, 0, 0.0), hide, delta, renderer: ro.map(|r| r.line()) }
    }

    /// the line moved the placed frame: by more than the anchor's own resolution (t0_ns is a
    /// whole nanosecond, so the same line published again tells the frame to within one)
    fn line_moved(&self, was: &Cause) -> bool {
        (self.line - was.line).abs() > 1.0
    }

    /// why the instant moved from `was` to this, said
    fn since(&self, was: &Cause) -> String {
        let mut why = Vec::new();
        match (was.renderer, self.renderer) {
            (Some(a), Some(b)) => {
                match (a.fit, b.fit) {
                    (None, Some(_)) => why.push("the renderer's line from its declared latency to its measured one".to_string()),
                    (Some((e0, _)), Some((e1, c))) if e1 != e0 => why.push(format!("the renderer's fit started over: {c}")),
                    (Some(_), None) => why.push("the renderer's line back on its declared latency".to_string()),
                    _ => {}
                }
                if b.shifts.0 != a.shifts.0 {
                    why.push(format!("the renderer's timing moved: {}", b.shifts.1));
                }
                if why.is_empty() && self.line_moved(was) {
                    why.push("the renderer's fit took its samples".to_string());
                }
            }
            _ if self.line_moved(was) => why.push("the player's timeline".to_string()),
            _ => {}
        }
        if self.hide != was.hide {
            why.push(format!("the hide {:+} frames", self.hide - was.hide));
        }
        if self.delta != was.delta {
            why.push(format!("the landing's delta {:+.1} frames", self.delta - was.delta));
        }
        why.join(", ")
    }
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
pub fn due_ns(tl: &crate::timeline::Snapshot, w: f64, h_total: i64, delta_ns: f64) -> f64 {
    tl.t0_ns as f64 + ((tl.e - tl.x0) as f64 + w - tl.c_e as f64 - h_total as f64) * tl.ns_per_frame + delta_ns
}

/// `due_ns` on the renderer route `ro`, at `now`: the line is told for the player's write point,
/// and a repay under way plays the frames before it faster, so frame `w` is heard later than the
/// line says by what is repaid between it and there (`RenderOut::told_repay_ns`)
fn due_heard(tl: &crate::timeline::Snapshot, w: f64, h_total: i64, delta_ns: f64, ro: Option<&crate::render::RenderOut>, now: u64) -> f64 {
    let k = (tl.e - tl.c_e as i64 - h_total) as f64 + w;
    due_ns(tl, w, h_total, delta_ns) + ro.map_or(0.0, |r| r.told_repay_ns(k, now))
}

/// `due_heard` the other way: the client frame due at `t`
fn frame_heard_at(tl: &crate::timeline::Snapshot, t: f64, h_total: i64, delta_ns: f64, ro: Option<&crate::render::RenderOut>, now: u64) -> f64 {
    let w = frame_due_at(tl, t, h_total, delta_ns);
    // (what is repaid moves by the repay's rate a frame: a frame off it moves the answer by that)
    w - (due_heard(tl, w, h_total, delta_ns, ro, now) - due_ns(tl, w, h_total, delta_ns)) / tl.ns_per_frame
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
    /// The renderer's rate is the copy's to ask (`hdmi_leads`, from its first measure on: the
    /// renderer follows the HDMI's clock for the stream's life), not the renderer route's law's
    /// (engine/vs.rs): one owner of the ask
    pub(super) fn asks_rate(&self) -> bool {
        self.leads
    }

    /// it tells the player from the HDMI's clock (`hdmi_leads`)
    pub(super) fn leads(&self) -> bool {
        self.leads && !self.held && self.next.is_some()
    }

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
        // twice. Made off the tick (`RingMaker::take_buf`, `beside_tee`)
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
            buf: Vec::new(),
            cap,
            first: 0,
            end: 0,
            generation: 0,
            seen: 0,
            stop_at: None,
            stops_after: Marks::default(),
            next: None,
            frac: 0.0,
            hold: 0.0,
            // (held to the nearest whole frame of its instant: `resample` module doc)
            follow: crate::resample::Follow::new(1.0 / f.rate as f64),
            vs_follow: Default::default(),
            pads_seen: 0,
            catch_up: false,
            leads: false,
            held: false,
            align: false,
            unwritten: 0,
            unwritten_frac: 0.0,
            cut_owed: false,
            joined: false,
            fade_in_left: 0,
            leaving: false,
            trims: false,
            scratch: Vec::new(),
            said: (0.0, 0),
            unheard: None,
            shifted: None,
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
            // (a handover under way, `beside_handover`: the copy plays on until the stream takes it)
            if !b.leaving && !b.align {
                b.leaving = true;
                log!("stream {s}: HDMI alongside Virtual Sound ends: faded out, its backend closes");
            }
        }
        let rings = &mut self.rings;
        let Some(c) = self.streams.get_mut(&s) else { return };
        let inp = c.input();
        let (st, id) = (c.st, c.id);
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
                    (b.unwritten, b.unwritten_frac) = (0, 0.0);
                    b.cut_owed = true;
                    b.stop_at = Some((l.wpos, q));
                    b.stops_after.clear();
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
                    b.stops_after.clear();
                }
                _ => {
                    // a landing or a timed start: the frames from its mark go where the timeline
                    // with it applied says (a backend inserts or drops there); one seen while an
                    // earlier mark waits is queued behind it, its frames placed again in turn
                    // (kept to the first, a second LAND's step was walked out by the copy's
                    // speed at 0.2 %)
                    if b.stop_at.is_none() {
                        b.stop_at = Some((l.wpos, q));
                    } else {
                        b.stops_after.push_back((l.wpos, q));
                    }
                }
            }
            b.seen = q;
        }
        let w = inp.wpos();
        let ring = rd!(st, ring_frames) as u64;
        if b.buf.is_empty() {
            // the tee not made yet (off the tick): the player's ring keeps what it wrote
            // meanwhile, taken once it is there; past a ring's worth, the copy starts later.
            // The join waits for it: nothing is placed or written to the HDMI until the ring
            // maker's thread has made the tee (a tick or more after the copy is wanted, as that
            // thread is scheduled), its first frame then placed on its instant as any join's.
            // Before bf5f159 the tee was allocated here on the tick and the join placed in the
            // same tick (that commit's "no behaviour change" left this out)
            match rings.take_buf(s as u32, id, b.cap as usize * b.fb_in) {
                Some(v) => b.buf = v,
                None => {
                    if b.end < w.saturating_sub(ring) {
                        (b.first, b.end) = (w - ring, w - ring);
                    }
                    return;
                }
            }
        }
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
        // past it), and no pad goes in while the HDMI plays. The start fill the lead asks now
        // (grown by a late tick: `relead`, which leaves this backend's to the copy) is the one
        // written to; the holder's is raised to it once the frames are committed over it
        let Some(mut out) = b.out.take() else { return };
        let start = Self::start_frames(&self.cfg, b.rate, rd!(out.be, buffer_frames) as u64);
        let target = rd!(out.be, start_frames).max(start) as u64 + Self::target_frames(&self.cfg, b.rate);
        self.beside_write(s, b, &mut out, target, now);
        if let Some(was) = out.follow_start(start) {
            log!("stream {s}: HDMI alongside: the holder's start fill {was} -> {start} frames, the copy's frames committed over it");
        }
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
        // The holder padded (the core's frames ran out before the DMA: a tick held past the
        // lead, or a placement's own lead): the copy's displacement stepped by that silence. It
        // is followed as any displacement, but the step is not the clock's drift: the drift is
        // measured from here, as at a placement. Measured across it, a 5 ms step read as 0.05
        // of drift over its 100 ms window, filtered over TAU_DRIFT_S to some 200 ppm the clock
        // never had: the speed caught the step up and ran on past the instant, 15 frames late
        // and still 11 four seconds later (the rig, a 15 ms tick after a seek)
        let pads = unsafe { (*be).pad_total.load(Ordering::Acquire) };
        if pads != b.pads_seen {
            b.pads_seen = pads;
            b.catch_up = true;
            b.follow.reanchor();
            if b.trims {
                self.trim.reanchor();
            }
        }
        let m = unsafe { (*be).fifo_live_mframes.load(Ordering::Acquire) };
        let fifo = if m != 0 { m as f64 / 1000.0 } else { rd!(be, fifo_frames) as f64 };
        let npf = 1e9 / b.rate as f64;
        let t_next = ns as f64 + (next_at as f64 - x_hw + fifo) * npf;
        // the player's timeline, with every latch the tee saw before the next frame applied
        let tl = crate::timeline::Snapshot::read(unsafe { &*c.st }).filter(|t| t.running && t.generation == b.generation && t.ns_per_frame > 0.0);
        let applied = b.stop_at.filter(|&(_, q)| tl.is_some_and(|t| (t.latch_applied.wrapping_sub(q) as i32) >= 0)).map(|(at, _)| at);
        // paused, or another generation not applied yet: nothing written, what was plays out; a
        // resume places the next frame again
        let Some(tl) = tl else {
            b.held = true;
            return;
        };
        let inp = c.input();
        let h_total = if tl.latch_applied == 0 { 0 } else { inp.latch(tl.latch_applied).hide } + tl.hide_shift;
        let delta = super::reland::delta_used(&c.landing).unwrap_or(0.0);
        let fade_len = (b.rate as u64 * FADE_NS).div_ceil(1_000_000_000);
        // A latch's mark reached and the latch applied: the copy's frames from the mark go where
        // the timeline with it says. Played on from the frames before it, they are placed again
        // if that moved them by a frame or more (the content then steps, as a backend's frames
        // do there; inside the trim's deadband the copy's speed holds it to the nearest whole
        // frame only, and a renderer resuming early steps them by some 14 frames). A latch that
        // moves them less (a timed start's, a landing of no step) leaves the copy playing on: a
        // placement puts whole frames, so for a part of one it put a frame of silence before the
        // mark or left one out, which the two latches after every resume did in the rig's seek
        // and pause (12-11)
        if let Some(at) = applied {
            // the next mark the stop, past those applied with this one (their frames on from
            // this mark, placed again by the check below)
            b.stop_at = b.stops_after.pop_front();
            while b.stop_at.is_some_and(|(_, q)| (tl.latch_applied.wrapping_sub(q) as i32) >= 0) {
                b.stop_at = b.stops_after.pop_front();
            }
            if let Some(n) = b.next
                && n >= at
                && displacement_ns(t_next, due_heard(&tl, n as f64 + b.frac, h_total, delta, c.rout.as_ref(), now)).abs() >= npf
            {
                b.next = None;
            }
        }
        let before_stop = |n: u64, b: &Beside| b.stop_at.is_none_or(|(at, _)| n < at);
        // a resume (the clock ran again after a pause) or the player's frames back after they ran
        // out: placed again, its next frame on its instant (nothing skipped: the time between
        // was the pause's, or the run dry's, on the HDMI as on the picture)
        if b.held {
            b.held = false;
            if b.next.is_some() {
                log!("stream {s}: HDMI alongside: the clock runs again: placed on its instant");
                if fault_beside_chunk_gap() || fault_beside_late_replace() {
                    CHUNK_GAP_REPLACE.store(true, Ordering::Relaxed);
                }
                b.next = None;
            }
        }
        // the first frame placed again in this tick (its instant moved before it played): what
        // the HDMI holds past its driver point goes with the placement's commit
        let mut again = false;
        if let Some(n) = b.next
            && before_stop(n, b)
            && n < b.end
        {
            // the copy's displacement against its instant: to the clock trim where it reaches the
            // HDMI, else to the copy's own speed (PCM); a bitstream with neither plays on as it
            // does with Virtual Sound off on such a box (nothing corrects it there either)
            // (a bitstream on a clock no trim reaches cannot be read between its frames: the HDMI
            // leads, as it does with Virtual Sound off on such a box. The player is told from the
            // copy's clock, its picture following the HDMI, Kodi dropping or repeating video frames
            // as it does by default, and the renderer is asked to follow that clock, its own
            // delay kept: `hdmi_leads`)
            let d = displacement_ns(t_next, due_heard(&tl, n as f64 + b.frac, h_total, delta, c.rout.as_ref(), now));
            // The timeline stepped after the copy was placed and before its first frame played
            // (a renderer going on later than its release asked: the told delay steps with its
            // first mapping after it, when the copy was placed already, from the timeline before
            // the step): placed again on it. What the HDMI holds past its driver point is cut
            // (silence and frames not heard yet: nothing heard is played again, nothing silenced
            // in what plays) and the first frame goes where the timeline says now. Once it plays,
            // a step is followed by the copy's speed (or the clock trim) as any displacement
            if let Some(u) = b.unheard {
                // (the DMA pointer now; the cut acts at the holder's next tick, as late as it
                // may be, and keeps its margin past the pointer: yse_holder.c cut_dma_to)
                let x_now = x_hw + now.saturating_sub(ns) as f64 / npf;
                let reach = (self.cfg.holder_tick_ns + self.cfg.holder_late_ns + crate::shm::CUT_MARGIN_NS) as f64 / npf;
                // (and the frames after the placement follow its commit within the core's own
                // tick and its lateness: placed nearer than that, the DMA holds less than the
                // holder's low water when they come as late as a tick may, and the holder pads
                // there, every frame after as late. A first frame that near is as good as
                // playing: the step goes to the copy's speed. The rig: placed again 6.7 ms ahead
                // after a resume, its frames two holder ticks after the commit, the copy 2.6 ms
                // late from there and still 97 frames off seconds on)
                let follow = (self.cfg.tick_ns + self.cfg.core_late_ns) as f64 / npf;
                // (a move of the renderer's timing as a whole, as it says, is known, no noise of
                // the reads: placed again under the deadband too, once it moves the first frame
                // by half a frame, the nearest frame a placement puts it to; less, the copy's
                // speed walks it out with the rest, `Follow::known_step`. Its fit taking new
                // samples moves the instant a few us as its output settles: not a move of it)
                let on = Cause::of(&tl, u.w, h_total, delta, c.rout.as_ref());
                let stepped = on.renderer.map(|r| r.shifts.0) != u.on.renderer.map(|r| r.shifts.0);
                let forced_at = if fault_beside_late_replace() { Some(reach + self.cfg.holder_tick_ns as f64 / npf) } else if fault_beside_chunk_gap() { Some(CHUNK_GAP_REPLACE_FRAMES) } else { None };
                if (u.slot as f64) < x_now + reach + follow {
                    b.unheard = None;
                } else if forced_at.is_some_and(|f| (u.slot as f64) < x_now + f) && CHUNK_GAP_REPLACE.swap(false, Ordering::Relaxed) {
                    log!("stream {s}: HDMI alongside: its instant moved {:+.3} ms before its first frame (client frame {}) played (the rig's fault: placed again on its instant): placed again", -d / 1e6, u.w);
                    b.unheard = None;
                    (b.next, b.frac, b.unwritten, b.unwritten_frac, b.fade_in_left) = (None, 0.0, u.w, u.frac, u.fade_in_left);
                    again = true;
                } else if d.abs() > crate::trim::DEADBAND_S * 1e9 || (stepped && d.abs() > npf / 2.0) {
                    let why = on.since(&u.on);
                    log!("stream {s}: HDMI alongside: its instant moved {:+.3} ms before its first frame (client frame {}) played ({why}): placed again", -d / 1e6, u.w);
                    b.unheard = None;
                    (b.next, b.frac, b.unwritten, b.unwritten_frac, b.fade_in_left) = (None, 0.0, u.w, u.frac, u.fade_in_left);
                    again = true;
                }
            }
        }
        if let Some(n) = b.next
            && before_stop(n, b)
            && n < b.end
        {
            let d = displacement_ns(t_next, due_heard(&tl, n as f64 + b.frac, h_total, delta, c.rout.as_ref(), now));
            if b.trims {
                self.trim.residual_measured(0.0, d, now);
            } else if !b.iec {
                // (the told timeline moves at what the renderer applies, the engine's ask: fed
                // forward, so the copy goes with it at once, not once it is a deadband off)
                let ff = c.rout.as_ref().map_or(0.0, |r| r.rate_applied());
                // (and a move of the renderer's timing as a whole, as it says, once the copy is
                // placed: its instant stepped by it, every frame heard that much later. Placed
                // again before its first frame plays where that is a frame's worth; otherwise
                // walked out at the speed's limit, whatever its size, a re-placement padding or
                // skipping programme once it plays. Under the deadband it was left as it was: a
                // renderer going on 0.29 ms early left the copy 14.5 frames off, the rig 12-11)
                let shifted = c.rout.as_ref().map(|r| r.shifted_ns());
                if let (Some(now_s), Some(was)) = (shifted, b.shifted)
                    && now_s != was
                {
                    b.follow.known_step(was - now_s);
                    log!("stream {s}: HDMI alongside: its instant moved {:+.3} ms (the renderer's timing moved: {}): walked out at the speed's limit over {:.0} ms", (now_s - was) / 1e6, c.rout.as_ref().map_or("", |r| r.line().shifts.1), (now_s - was).abs() / crate::resample::MOST / 1e6);
                }
                b.shifted = shifted;
                // (the whole frames asked and not walked yet taken out: the loop sees the copy
                // where it stands once they are)
                b.follow.step(d - b.hold * npf, now, ff);
                b.hold += b.follow.take_hold();
                // (a known step's walk through: the told instant stepped with the renderer's
                // timing and the walk moved the copy by it, or the copy is left off by the step)
                if let Some((size, off)) = b.follow.walk_check() {
                    if crate::resample::walk_missed(size, off, npf) {
                        log!("DEFECT stream {s}: HDMI alongside: a walk of {:+.3} ms (the renderer's timing moved) left the copy {:+.3} ms off its instant: the told instant did not step with it, or the walk was not played", size / 1e6, off / 1e6);
                    } else {
                        log!("stream {s}: HDMI alongside: the walk of {:+.3} ms through, the copy {:+.4} ms from where it stood", size / 1e6, off / 1e6);
                    }
                }
            } else if self.render_by_trim != Some(true)
                && let Some(ro) = c.rout.as_ref()
            {
                hdmi_leads(b, c.st, ro, &tl, n, t_next, h_total, delta, now);
            }
            if now.saturating_sub(b.said.1) >= 10_000_000_000 && (d - b.said.0).abs() > crate::trim::DEADBAND_S * 1e9 {
                b.said = (d, now);
                log!(
                    "stream {s}: HDMI alongside {:+.3} ms from its instant ({})",
                    d / 1e6,
                    if b.trims {
                        "the clock trim follows it".to_string()
                    } else if b.iec {
                        "a bitstream on a clock no trim reaches: as with Virtual Sound off".to_string()
                    } else {
                        format!("read {:+.1} ppm, its clock {:+.1} ppm", b.follow.rate * 1e6, b.follow.drift * 1e6)
                    }
                );
            }
        }
        if b.next.is_none() {
            // The first frame goes at a DMA frame named in the commit (yse_shm.h place_at), the
            // holder padding up to it or taking back its pads past it: told as "after what is
            // written", it moved by each pad the holder added between this read of the DMA and
            // the commit (a tick's work outlasting the holder's next tick: the next tick saw it
            // a tick late, placed it again, and so on for as long as the two ticks kept their
            // phase). It goes no earlier than the frames written (none, placed again: the cut
            // takes them), nor than the holder's next tick can still reach
            let x_now = x_hw + now.saturating_sub(ns) as f64 / npf;
            let reach = (self.cfg.holder_tick_ns + self.cfg.holder_late_ns + crate::shm::CUT_MARGIN_NS) as f64 / npf;
            let earliest = if again { (x_now + reach).ceil() as u64 } else { next_at };
            let t_first = ns as f64 + (earliest as f64 - x_hw + fifo) * npf;
            let exact = frame_heard_at(&tl, t_first, h_total, delta, c.rout.as_ref(), now);
            // never a frame before the oldest kept, nor one written already (a resume, or the
            // frames running out at the stream's end, goes on from the first not written, its
            // instant ahead: silence up to it); a frame whose instant passed is not played late
            // (going on from the first frame not written: from where it was to be read, the
            // fraction the copy's speed left with it)
            let from = if b.unwritten >= b.first { b.unwritten as f64 + b.unwritten_frac } else { b.first as f64 };
            let (mut w, mut frac) = if exact >= from { (exact.ceil() as u64, 0.0) } else { (from.floor() as u64, from - from.floor()) };
            // (placed again with nothing to place yet: the cut goes now, the frames it takes
            // written again when they are placed)
            let cut_now = |out: &mut BeOut| {
                if again {
                    let at = out.written();
                    crate::pump::Output::commit(out, b.end, b.generation, 0, Some(at), 0);
                }
            };
            if b.iec {
                match b.burst_at_or_after(w) {
                    Some(k) => (w, frac) = (k, 0.0),
                    None => return cut_now(out), // its next burst not written yet
                }
            }
            if w >= b.end || !before_stop(w, b) {
                return cut_now(out); // its frame not written yet, or a latch before it not applied yet
            }
            let lead = (w as f64 + frac - exact).round().max(0.0) as u64;
            let at = earliest + lead;
            if fault_beside_slow_place() {
                std::thread::sleep(std::time::Duration::from_nanos(2 * self.cfg.holder_tick_ns));
            }
            out.commit_placed(w, b.generation, again, at);
            if fault_beside_place_gap() {
                std::thread::sleep(std::time::Duration::from_nanos(2 * self.cfg.holder_tick_ns));
            }
            if fault_beside_chunk_gap() {
                CHUNK_GAP_OWED.store(true, Ordering::Relaxed);
            }
            if again && fault_beside_late_replace() {
                CHUNK_GAP_OWED.store(true, Ordering::Relaxed);
            }
            (b.next, b.frac) = (Some(w), frac);
            if !b.joined {
                b.joined = true;
                b.fade_in_left = if b.iec { 0 } else { fade_len };
            }
            if b.trims {
                self.trim.reanchor();
            }
            b.follow.placed();
            b.hold = 0.0;
            // (its first frames go as they are made: no catch-up of pads the placement takes in)
            b.catch_up = false;
            b.shifted = c.rout.as_ref().map(|r| r.shifted_ns());
            b.unheard = Some(Unheard { slot: at, w, frac, fade_in_left: b.fade_in_left, on: Cause::of(&tl, w, h_total, delta, c.rout.as_ref()) });
            log!("stream {s}: HDMI alongside placed: client frame {w} (due at {exact:.3}), after {lead} frames of silence; its next frame plays in {:.2} ms", (t_first - now as f64) / 1e6);
        }
        let Some(n) = b.next else { return };
        let limit = b.stop_at.map_or(b.end, |(at, _)| at.min(b.end));
        let want = target.saturating_sub(crate::pump::Output::fill(out));
        if n >= b.end && want > 0 && crate::pump::Output::fill(out) <= rd!(be, start_frames) as u64 {
            // the player's frames ran out under the copy (its end, or a stall): the holder pads
            // now; when they come again they go on their instant
            b.held = true;
            return;
        }
        if !b.iec && !b.trims && (b.follow.rate != 0.0 || b.frac != 0.0 || b.align || b.hold != 0.0) {
            self.beside_resampled(b, out, n, want, limit, fade_len);
            return;
        }
        let mut n = n;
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
        if n > b.unwritten {
            (b.unwritten, b.unwritten_frac) = (n, 0.0);
        }
        crate::pump::Output::commit(out, n, b.generation, 0, None, 0);
    }

    /// The copy read at its speed (`resample`): `want` frames from client frame `n` and its
    /// fraction, each read between the tee's frames; while it aligns for a handover, the speed
    /// takes the fraction to a whole frame (at most `MOST`), then reads frame for frame
    fn beside_resampled(&mut self, b: &mut Beside, out: &mut BeOut, n: u64, want: u64, limit: u64, fade_len: u64) {
        let rate = b.follow.rate;
        let mut pos = (n, b.frac);
        let mut buf = std::mem::take(&mut b.scratch);
        buf.clear();
        let mut made = 0u64;
        let t = crate::resample::table();
        // (committed a holder tick's frames at a time: a long read, the catch-up after a stall
        // when the target has grown, is the holder's as it is made, not after it. The first
        // commit after the holder padded (`catch_up`) is what the DMA plays until the holder's
        // next wake, a tick and its lateness, as the holder's own low water: the pads left the
        // DMA at the holder's pad level, and its tick after a first commit of one tick's frames,
        // a few us late, found the frames short of that level by those us and padded a frame or
        // two after them, the stall's silence in two (the rig 1 run in 6))
        let chunk = (self.cfg.holder_tick_ns * b.rate as u64).div_ceil(1_000_000_000).max(1);
        let first = if std::mem::take(&mut b.catch_up) { ((self.cfg.holder_tick_ns + self.cfg.holder_late_ns) * b.rate as u64).div_ceil(1_000_000_000).max(chunk) } else { chunk };
        while made < want {
            let (i, f) = pos;
            if i + (crate::resample::HALF as u64) >= limit.min(b.end) {
                break; // the frames past it to read between are not written yet
            }
            let at = buf.len();
            buf.resize(at + b.fb_out, 0);
            for (j, from) in b.from.iter().enumerate() {
                let dst = &mut buf[at + j * b.sb..at + (j + 1) * b.sb];
                let Some(c) = *from else { continue };
                if f == 0.0 {
                    dst.copy_from_slice(&b.frame(i)[c * b.sb..(c + 1) * b.sb]);
                } else {
                    let first = b.first;
                    let v = t.read(i as i64, f, |k| if k < first as i64 { 0.0 } else { crate::resample::sample(&b.frame(k as u64)[c * b.sb..], b.format) });
                    crate::resample::put(dst, b.format, v);
                }
            }
            if b.fade_in_left > 0 {
                let k = fade_len - b.fade_in_left;
                crate::render::scale_frame(&mut buf[at..], b.format, fade_in_gain(k, fade_len));
                b.fade_in_left -= 1;
            }
            made += 1;
            // aligning: the fraction's rest to the next whole frame at the most speed (the
            // drift's speed set aside for those few frames), landing on it exactly
            let mut step = if b.align { if f == 0.0 { 0.0 } else { (1.0 - f).min(crate::resample::MOST) } } else { rate };
            // (the whole frames held: walked at what the speed's limit leaves, each frame's part
            // taken off them, landing where the fraction was: on the frame itself from a whole
            // frame, the stream bit for bit again)
            let landed = b.hold != 0.0 && !b.align && {
                let room = if b.hold > 0.0 { (crate::resample::MOST - step).max(0.0) } else { (-crate::resample::MOST - step).min(0.0) };
                let w = if b.hold > 0.0 { b.hold.min(room) } else { b.hold.max(room) };
                step += w;
                b.hold -= w;
                if b.hold.abs() < 1e-9 {
                    b.hold = 0.0;
                }
                b.hold == 0.0
            };
            let mut p = f + 1.0 + step;
            if (b.align || landed) && (p - p.round()).abs() < 1e-9 {
                p = p.round();
            }
            pos = (i + p.floor() as u64, p - p.floor());
            if made >= first && (made - first).is_multiple_of(chunk) && made < want {
                crate::pump::Output::write(out, &buf);
                buf.clear();
                crate::pump::Output::commit(out, pos.0, b.generation, 0, None, 0);
                if CHUNK_GAP_OWED.swap(false, Ordering::Relaxed) {
                    let ticks = if fault_beside_late_replace() { 4 } else { 3 };
                    std::thread::sleep(std::time::Duration::from_nanos(ticks * self.cfg.holder_tick_ns));
                }
            }
        }
        if !buf.is_empty() {
            crate::pump::Output::write(out, &buf);
        }
        b.scratch = buf;
        (b.next, b.frac) = (Some(pos.0), pos.1);
        if b.align && b.frac == 0.0 {
            b.follow.rate = 0.0;
        }
        if (pos.0, pos.1) > (b.unwritten, b.unwritten_frac) {
            (b.unwritten, b.unwritten_frac) = pos;
        }
        crate::pump::Output::commit(out, pos.0, b.generation, 0, None, 0);
    }

    /// Leaving: the next frames faded out, the backend write-closed (it plays out what it holds
    /// and the holder closes it); the copy goes
    fn beside_leave(&mut self, s: usize, mut b: Beside) {
        self.beside_let_go_of(s, &mut b);
        // (the tee freed off the tick)
        self.rings.drop_buf(std::mem::take(&mut b.buf));
    }

    fn beside_let_go_of(&mut self, s: usize, b: &mut Beside) {
        let Some(i) = b.be else { return };
        if let Some(c) = self.streams.get(&s) {
            self.beside_let_go[i] = Some((s, c.id));
        }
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
    pub(super) fn beside_gone(&mut self, s: usize, mut b: Beside) {
        self.rings.drop_buf(std::mem::take(&mut b.buf));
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

    /// Virtual Sound Off with the HDMI copy playing: the stream goes on the copy's backend, its
    /// next frame right after the copy's last, no close, no reopen. The copy plays each client
    /// frame at the instant told plus δ, which is where a backend plays it with Virtual Sound
    /// off, so nothing moves on the HDMI: the told delay is kept where it was by the H the
    /// direct route then tells with (the copy's place against what was told, carried in the
    /// timeline's hide_shift, as a live re-land carries its step). An Off that replayed the
    /// render ring instead (`off_land`) placed the renderer's frames, which carry its Virtual
    /// Sound offset (its H is δ less the offset): the HDMI's content stepped by the offset.
    ///
    /// None: no copy to hand over (the Off goes as before; a copy that cannot be handed over
    /// lets go first, `beside_blocks`). Some(Err(why)): not this tick (a latch, a cut or a
    /// landing still to apply; the copy read between two frames, brought to a whole one first
    /// at the resampler's most speed). Some(Ok(())): handed over
    pub(super) fn beside_handover(&mut self, s: usize) -> Option<Result<(), &'static str>> {
        let mut b = self.streams.get_mut(&s)?.beside.take()?;
        // the copy kept for a later tick, and why
        let back = |e: &mut Engine, b: Beside, why: &'static str| {
            if let Some(c) = e.streams.get_mut(&s) {
                c.beside = Some(b);
            }
            Some(Err(why))
        };
        let (Some(i), true, Some(n)) = (b.be, b.opened, b.next) else {
            self.beside_leave(s, b);
            return None;
        };
        let be = self.be(i);
        let c = &self.streams[&s];
        let (Some(pump), Some(class)) = (c.pump.as_ref(), self.route_for(c, None)) else {
            self.beside_leave(s, b);
            return None;
        };
        // the direct route's PCM and format must be the copy's (its channels the copy puts back)
        let mut f = c.format();
        f.channels = b.channels_out;
        let same = route::route(self.cfg.family, &self.cfg.pcms, &f).is_ok_and(|k| (k.pcm.as_str(), k.format, k.rate, k.codec, k.iec) == (class.pcm.as_str(), class.format, class.rate, class.codec, class.iec))
            && name_str(&rd!(be, pcm)) == class.pcm;
        if !same || hw_pair(be).1 == 0 {
            self.beside_leave(s, b);
            return None;
        }
        let inp = c.input();
        if b.cut_owed || b.stop_at.is_some() || pump.skip_to.is_some() || pump.pending_fill.is_some() || inp.latch_seq() != pump.latch_done
            || rd!(be, cut_seq) != unsafe { (*be).cut_done.load(Ordering::Acquire) }
        {
            return back(self, b, "its HDMI copy waits for a latch, a cut or a landing to apply");
        }
        // (a join's fade-in finishes on the copy: the direct route writes the stream as it is)
        if b.fade_in_left > 0 {
            return back(self, b, "its HDMI copy finishes its fade-in first");
        }
        if b.frac != 0.0 {
            if !b.align {
                log!("stream {s}: Virtual Sound Off: the HDMI copy brought to a whole frame before the handover");
            }
            b.align = true;
            return back(self, b, "its HDMI copy is brought to a whole frame first");
        }
        // The stream goes on from the later of the pump's next frame and the copy's: the frames
        // the pump took and the copy has not played yet are written to the copy first; the
        // frames the copy played and the pump has not taken (the HDMI's delay over the
        // renderer's plus its offset: the copy reads ahead of the pump) were heard on the HDMI
        // already, and the pump goes on after them. Waiting for the pump to come to the copy
        // waited for good there: the pump keeps the renderer's distance behind it
        let rd = pump.rd.max(n);
        if b.end < rd {
            return back(self, b, "its HDMI copy is not at the frames the pump took");
        }
        let Some(mut out) = b.out.take() else { return back(self, b, "its HDMI copy has no output") };
        // the client frames the pump took and the copy has not played yet: after its last
        let fade_len = (b.rate as u64 * FADE_NS).div_ceil(1_000_000_000);
        let mut at = n;
        while at < rd {
            let end = if b.iec { b.burst_at_or_after(at + 1).unwrap_or(rd).min(rd) } else { rd };
            b.render(at, end - at, fade_len);
            crate::pump::Output::write(&mut out, &b.scratch);
            at = end;
        }
        // where frame rd is heard on the HDMI now, against what the player was told for it
        let tl = crate::timeline::Snapshot::read(unsafe { &*c.st });
        let (x_hw, ns) = hw_line(be);
        let m = unsafe { (*be).fifo_live_mframes.load(Ordering::Acquire) };
        let fifo = if m != 0 { m as f64 / 1000.0 } else { rd!(be, fifo_frames) as f64 };
        let npf = 1e9 / b.rate as f64;
        let plugin_h = super::reland::plugin_hide(pump, &inp);
        let h_now = plugin_h + pump.hide_shift;
        let shift = match (tl, dma_next(be, out.written())) {
            (Some(tl), Some(next_at)) if tl.running && tl.ns_per_frame > 0.0 => {
                let t_rd = ns as f64 + (next_at as f64 - x_hw + fifo) * npf;
                let told = due_ns(&tl, rd as f64, h_now, 0.0);
                ((t_rd - told) / npf).round() as i64 - plugin_h
            }
            // (no running timeline: the copy's own, δ: the HDMI is where told plus δ says)
            _ => (super::reland::delta_used(&c.landing).unwrap_or(0.0) / npf).round() as i64 - plugin_h,
        };
        let identity = b.iec || b.fb_in == b.fb_out && b.from.iter().enumerate().all(|(j, f)| *f == Some(j));
        if !identity {
            out.perm = Some(Box::new(Perm { from: b.from.clone(), fb_in: b.fb_in, sb: b.sb, buf: Vec::new() }));
        }
        let fade_left = b.fade_in_left;
        let trims = b.trims;
        let c = self.streams.get_mut(&s).unwrap();
        let pump = c.pump.as_mut().unwrap();
        let was = pump.hide_shift;
        // (the frames the copy played ahead of the pump: heard, never the pump's to take)
        let ahead = rd - pump.rd;
        (pump.rd, pump.c_e) = (rd, pump.c_e.max(rd));
        pump.hide_shift = shift;
        crate::pump::Output::commit(&mut out, pump.c_e, pump.generation, pump.latch_applied, None, pump.hide_shift);
        c.out = Some(out);
        c.no_mbb = false;
        c.reland_want = false;
        let ro = c.rout.take();
        let id = c.id;
        self.set_stream_slot(i, s);
        wr!(be, u32::MAX, prev_backend);
        self.slot(s).backend.store(i as u32, Ordering::Release);
        self.route_switched = true;
        if !trims {
            self.trim_route(i);
        }
        if let Some(ro) = ro {
            ro.close();
            let _ = self.reaper.send(Reaped::Render(ro));
        }
        if let Some(r) = self.renderer.as_ref() {
            r.send_gone(s as u32, id);
        }
        self.slot(s).core_tl.store(0, Ordering::Release);
        log!(
            "stream {s}: to backend {i} from the renderer: its HDMI copy's backend and place taken over at client frame {rd} ({} frames of the copy's written first, {ahead} it played ahead of the pump{}), hide_shift {was} -> {shift}: the told delay kept",
            rd - n,
            if fade_left > 0 { ", its fade-in finishing" } else { "" }
        );
        self.rings.drop_buf(std::mem::take(&mut b.buf));
        Some(Ok(()))
    }

    /// A stream that leaves the renderer route lets its HDMI copy go first (it plays on the same
    /// PCM, which opens once): true while that copy still holds the PCM
    pub(super) fn beside_blocks(&mut self, s: usize) -> bool {
        if let Some(b) = self.streams.get_mut(&s).and_then(|c| c.beside.take()) {
            log!("stream {s}: leaves the renderer route: its HDMI copy goes first");
            self.beside_leave(s, b);
        }
        // only a backend this stream's own copy let go (by its slot and id: a new stream in
        // the same slot waits for no copy of its predecessor), until that backend is closed or
        // given to another stream (`set_stream_slot` clears it)
        let Some(id) = self.streams.get(&s).map(|c| c.id) else { return false };
        let mut waits = false;
        for k in 0..MAX_BACKENDS {
            if self.beside_let_go[k] != Some((s, id)) {
                continue;
            }
            if matches!(self.hstate(k), bstate::PREPARED | bstate::RUNNING) || self.busy(k) {
                waits = true;
            } else {
                // seen closed
                self.beside_let_go[k] = None;
            }
        }
        waits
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
            // a placement not taken yet: its frames go where it put them
            if let Some((from, at)) = crate::engine::placement(be, r)
                && written >= from
            {
                return Some(at + (written - from));
            }
            return Some(end.max(appl) + (written - r));
        }
    }
    None
}

/// The HDMI leads (a bitstream on a clock no trim reaches): the player's timeline published from
/// the copy's clock, client frame `n` told for `t_next` (where the copy plays it) less δ, as a
/// backend tells it with Virtual Sound off, the H in force hidden as before (`h_total`): ring
/// frame x at the driver point now is the one that keeps that. The renderer hears ring frame x at
/// the told instant plus its H (δ less its offset): its displacement against it, from its
/// mapping, goes to its speed (`vs_follow`, at most 0.2 %, as the copy's), asked of it
/// (`rate_ask_ppb`); binaurald resamples by it
#[allow(clippy::too_many_arguments)]
fn hdmi_leads(b: &mut Beside, st: *mut Stream, ro: &crate::render::RenderOut, tl: &crate::timeline::Snapshot, n: u64, t_next: f64, h_total: i64, delta: f64, now: u64) {
    let npf = if tl.ns_per_frame > 0.0 { tl.ns_per_frame } else { ro.npf };
    let x = ro.core_w as f64 + n as f64 - ro.c_e as f64 - (t_next - delta - now as f64) / npf - h_total as f64;
    if !b.leads {
        b.leads = true;
        b.vs_follow.reanchor();
        // (the renderer resamples whatever it is asked: no deadband to keep it bit for bit, it
        // follows from the first measure)
        b.vs_follow.engaged = true;
        log!("HDMI alongside: a bitstream on a clock no trim reaches: the player told from the HDMI's clock, the renderer asked to follow it");
    }
    // SAFETY: `st` is the stream's page, mapped by its Ctx for as long as the stream is in
    // `streams`; the core is its timeline's only writer while it owns it (it does on this route)
    unsafe { crate::render::publish_at(st, ro, now, x, true) };
    if let Some(heard) = ro.heard_at(now) {
        let d = (x - heard) * npf;
        ro.ask_rate(b.vs_follow.step(d, now, 0.0));
    }
}

/// `n` frames of silence on the HDMI copy: zeros (PCM), or the stream's pause bursts (a
/// bitstream: the HDMI's frame is the stream's)
fn beside_silence(b: &mut Beside, out: &mut BeOut, pump: Option<&Pump>, n: usize) {
    // (through the copy's scratch, grown once: never an allocation per call on the tick)
    let mut buf = std::mem::take(&mut b.scratch);
    buf.clear();
    buf.resize(n * b.fb_out, 0);
    if let (true, Some(p)) = (b.iec, pump) {
        crate::iec::kodi_pause_run(&mut buf, n, b.fb_out, p.pause_rep(), p.chunk.as_deref());
    }
    crate::pump::Output::write(out, &buf);
    b.scratch = buf;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timeline::Snapshot;

    fn tl() -> Snapshot {
        Snapshot { running: true, generation: 1, x0: 1000, t0_ns: 5_000_000_000, ns_per_frame: 1e9 / 48000.0, e: 1480, c_e: 2000, ..Default::default() }
    }

    /// A placement's cause is the line, not its anchor: the same line published again from
    /// another anchor (every publish moves x0 and t0 along it) moved nothing, a line stepped by
    /// a millisecond moved the placed frame. The anchors compared, every republish read as the
    /// timeline moving, whatever had moved the frame
    /// The marks queued behind the stop come back in order, wrapping in place; full (more
    /// latches than the player's stream holds records of), the newest is made the one coming,
    /// the order kept
    #[test]
    fn marks_queue_in_place_and_coalesce_the_newest_when_full() {
        let mut m = Marks::default();
        for k in 0..5u32 {
            m.push_back((k as u64 * 10, k));
        }
        assert_eq!((m.pop_front(), m.pop_front()), (Some((0, 0)), Some((10, 1))));
        for k in 5..(LATCHES as u32 + 6) {
            m.push_back((k as u64 * 10, k));
        }
        assert_eq!(m.len, LATCHES);
        let got: Vec<(u64, u32)> = std::iter::from_fn(|| m.pop_front()).collect();
        let mut want: Vec<(u64, u32)> = (2..(LATCHES as u32 + 1)).map(|k| (k as u64 * 10, k)).collect();
        want.push(((LATCHES as u64 + 5) * 10, LATCHES as u32 + 5));
        assert_eq!(got, want);
        m.push_back((1, 1));
        m.clear();
        assert_eq!(m.pop_front(), None);
    }

    #[test]
    fn a_placements_cause_is_the_line_not_its_anchor() {
        let a = tl();
        let npf = a.ns_per_frame;
        // the same line, anchored 481 frames on (t0 rounded to its nanosecond, as published)
        let b = Snapshot { x0: a.x0 + 481, t0_ns: a.t0_ns + (481.0 * npf).round() as u64, ..a };
        let (ca, cb) = (Cause::of(&a, 2100, 0, 0.0, None), Cause::of(&b, 2100, 0, 0.0, None));
        assert!(!cb.line_moved(&ca));
        assert_eq!(cb.since(&ca), "");
        // the line stepped by 1 ms
        let c = Snapshot { t0_ns: b.t0_ns + 1_000_000, ..b };
        assert_eq!(Cause::of(&c, 2100, 0, 0.0, None).since(&ca), "the player's timeline");
    }

    /// A frame's HDMI instant is the instant the player was told for it, plus δ: H (δ less the
    /// Virtual Sound offset) is not in it, so the offset is not
    #[test]
    fn the_hdmi_instant_is_the_told_one_plus_delta() {
        let t = tl();
        let npf = 1e9 / 48000.0;
        // told: frame 2000 (c_e) is 480 frames past the driver point x0 at t0
        assert!((due_ns(&t, 2000.0, 0, 0.0) - (5e9 + 480.0 * npf)).abs() < 1e-3);
        // H of 96 frames hidden from the told delay (δ 3 ms, an offset of 1 ms: H = 2 ms):
        // the HDMI hears it at the told instant plus δ, the renderer at plus H
        let h = 96;
        let told = 5e9 + (480.0 - h as f64) * npf;
        assert!((due_ns(&t, 2000.0, h, 3e6) - (told + 3e6)).abs() < 1e-3);
        // and back
        let w = frame_due_at(&t, due_ns(&t, 2123.0, h, 3e6), h, 3e6);
        assert!((w - 2123.0).abs() < 1e-9, "{w}");
    }

    /// A live re-land moves H and the timeline's end together (the told delay unmoved): a frame
    /// already in the HDMI's queue keeps its instant
    #[test]
    fn a_live_re_land_moves_no_hdmi_instant() {
        let t = tl();
        let before = due_ns(&t, 1900.0, 10, 0.0);
        // 48 frames of silence inserted after the ring's newest frame: e and H move by 48
        let mut u = t;
        u.e += 48;
        u.hide_shift += 48;
        assert!((due_ns(&u, 1900.0, 10 + 48, 0.0) - before).abs() < 1e-3);
        // the player's next 48 frames dropped: c_e moves past them, H back by 48
        let mut v = t;
        v.c_e += 48;
        assert!((due_ns(&v, 1900.0, 10 - 48, 0.0) - before).abs() < 1e-3);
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
