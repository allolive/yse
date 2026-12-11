// SPDX-License-Identifier: GPL-2.0-or-later
//! One plugin stream into one core ring: the core's per-stream work.
//!
//! - PCM passes frame for frame.
//! - A bitstream moves in whole units: a data burst's whole repetition
//!   period, one of the player's own pause bursts, or a run without a burst.
//!   A run without a burst (the player's zero fill) becomes pause bursts of
//!   the session's type and the same length exactly where
//!   today's Kodi sends pause bursts on the AML HDMI device: TrueHD and
//!   DTS-HD sessions, once a data burst went out (AESinkALSA
//!   WantsIECPauseBursts, ActiveAESink m_hasSubmittedIECFrame). Other codecs
//!   keep the player's zeros, as today. Bytes that are neither a burst nor
//!   zero (a burst the holder cut while it owned the stream) always become
//!   a pause run: they must not reach the receiver. Data bursts are never touched.
//! - Latches (yse_shm.h) are applied in order, and nothing past an
//!   unapplied latch's boundary is consumed: GEN, FLUSH and DROP cut what
//!   is not yet past the driver point; GEN, FLUSH and LAND then insert H
//!   frames before the boundary or drop them after it (bitstream: whole
//!   bursts and a pause remainder, so the amount is exact).
//! - Every commit publishes, in one seqlock write, the committed end and
//!   the client frame after it, with the latch applied: the told delay is
//!   continuous across every latch.

use crate::iec::{self, Header};
use crate::shm::{Latch, latch, state};

pub trait Input {
    fn frame_bytes(&self) -> usize;
    fn wpos(&self) -> u64;
    fn state(&self) -> u32;
    fn latch_seq(&self) -> u32;
    fn latch(&self, seq: u32) -> Latch;
    /// ring frames [at, at + frames) into dst
    fn read(&self, at: u64, frames: usize, dst: &mut [u8]);
}

pub trait Output {
    /// frames the holder has not taken yet
    fn fill(&self) -> u64;
    fn room(&self) -> u64;
    /// core frames written so far
    fn written(&self) -> u64;
    /// one unit (a unit boundary at its start)
    fn write(&mut self, bytes: &[u8]);
    /// publish: the client frame after everything written, its generation,
    /// the newest latch applied, a cut from `cut_from` back (unread
    /// frames before it are dropped, then the DMA tail), and the live re-lands' shift in
    /// force with them (yse_shm.h: the timeline's hide_shift)
    fn commit(&mut self, c_e: u64, generation: u32, latch_applied: u32, cut_from: Option<u64>, hide_shift: i64);
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    pub data_bursts: u64,
    pub own_pause_bursts: u64,
    pub substituted_frames: u64,
    pub garbage_frames: u64,
    pub dropped_frames: u64,
    pub inserted_frames: u64,
    pub codec_mismatches: u64,
    pub cuts: u64,
    /// real frames inserted to hold the fill at the floor (told, not hidden)
    pub floor_frames: u64,
}

/// A latch that marks a position and cuts nothing: it applies once rd is at its wpos, never
/// stops a bitstream unit short, and composes with a drop running (LAND, SPOT)
fn positional(kind: u32) -> bool {
    kind == latch::LAND || kind == latch::SPOT
}

pub struct Pump {
    /// a SPOT latch (the timed start's carrier ahead of the first frame) applied with no pad:
    /// a renderer route's hold places the first frame on its promise itself (engine/vs.rs)
    pub spot_placed_by_hold: bool,
    /// the core cut the stream itself for a timed start (engine.rs `spot_precut`): the
    /// player's next GEN or FLUSH, before any of its frames, cuts nothing more (the
    /// renderer is not started over again) and lands no H (it is in already)
    pub precut: bool,
    /// the timed start the precut was for was answered: its hold's promise is the instant
    pub spot_answered: bool,
    pub fb: usize,
    pub iec: bool,
    pub format: i32,
    pub channels: usize,
    pub rate: u32,
    pub generation: u32,
    /// next client frame to read
    pub rd: u64,
    /// the client frame after the committed end
    pub c_e: u64,
    pub latch_done: u32,
    pub latch_applied: u32,
    /// the session's burst type (low bits of Pc) and its pause repetition
    pub pc: Option<u16>,
    pub codec: u32,
    /// a bitstream drop in progress: discard units up to here, then pad the remainder
    pub(crate) skip_to: Option<u64>,
    /// taken back mid-stream: until the first sync, what is there is the
    /// rest of a burst the holder skipped into, never the player's pause
    pub resync: bool,
    pub stats: Stats,
    /// the session type changed: the holder's pad pattern needs renewing
    pub pad_dirty: bool,
    /// Kodi's stream family and codec rate (m_sampleRate), as its parser
    /// would have them, and the pause chunk its packer writes for them
    pub kodi: Option<iec::Kodi>,
    pub codec_rate: Option<u32>,
    pub chunk: Option<Vec<u8>>,
    /// a GEN or FLUSH latch whose cut went out: it waits for the engine to
    /// measure what is left ahead of the boundary and hold the real fill at
    /// the floor ([`Pump::finish_fill`]), then its H goes in
    pub pending_fill: Option<(u32, Latch)>,
    /// What the live re-lands (engine/reland.rs) moved the content by since the last landing,
    /// frames (positive: later): the timeline's hide_shift (yse_shm.h), committed with every
    /// commit so it changes in the same publish as the frames it accounts for. A GEN or
    /// FLUSH's cut takes it to 0 (what the re-lands moved goes with the cut, the latch's H goes
    /// in whole); a LAND into another display mode folds it into its insertion (the H it lands
    /// is whole); a latch that keeps H keeps it
    pub hide_shift: i64,
    /// a landing applied since the engine last looked (`take_landed`): (its latch, the core
    /// frame its content starts at, the frames it inserted in the programme (a LAND's; 0 for a
    /// cut's, whose H lies after the cut))
    pub landed: Option<(u32, u64, i64)>,
    buf: Vec<u8>,
}

pub struct Step {
    pub ack_gen: Option<u32>,
}

impl Pump {
    pub fn new(fb: usize, iec: bool, format: i32, channels: usize, rate: u32, codec: u32) -> Pump {
        Pump {
            fb,
            iec,
            format,
            channels,
            rate,
            generation: 0,
            rd: 0,
            c_e: 0,
            latch_done: 0,
            latch_applied: 0,
            pc: if iec { iec::default_pc_for_codec(codec) } else { None },
            codec,
            skip_to: None,
            resync: false,
            stats: Stats::default(),
            pad_dirty: false,
            kodi: None,
            codec_rate: None,
            chunk: None,
            pending_fill: None,
            spot_placed_by_hold: false,
            precut: false,
            spot_answered: false,
            hide_shift: 0,
            landed: None,
            buf: Vec::new(),
        }
        .with_kodi_default()
    }

    fn with_kodi_default(mut self) -> Pump {
        if let Some(pc) = self.pc {
            self.kodi = iec::Kodi::from_burst(pc, self.channels);
            self.codec_rate = self.kodi.and_then(|k| k.rate_from_stream(self.rate));
            self.renew_chunk();
        }
        self
    }

    fn renew_chunk(&mut self) {
        self.chunk = match (self.kodi, self.codec_rate) {
            (Some(k), Some(r)) => Some(iec::kodi_pause_chunk(k, r)).filter(|c| !c.is_empty() && c.len() % self.fb == 0),
            _ => None,
        };
    }

    /// a data burst: Kodi's family and codec rate for it
    fn learn(&mut self, h: &Header, payload: &[u8]) {
        let k = iec::Kodi::from_burst(h.pc, self.channels);
        let r = match k {
            Some(k) => k.rate_from_stream(self.rate).or_else(|| iec::codec_rate_in(k, payload)).or(if k == self.kodi.unwrap_or(k) { self.codec_rate } else { None }),
            None => None,
        };
        if k != self.kodi || r != self.codec_rate {
            self.kodi = k;
            self.codec_rate = r;
            self.renew_chunk();
            self.pad_dirty = true;
        }
    }

    pub fn iec_type(&self) -> u8 {
        self.pc.map(|p| (p & 0x7f) as u8).unwrap_or(iec::T_AC3)
    }

    /// today's Kodi sends IEC pause bursts in this session (see the module
    /// note), and the chunk it would send is known
    pub fn pauses_as_today(&self) -> bool {
        matches!(self.kodi, Some(iec::Kodi::TrueHd | iec::Kodi::DtsHd | iec::Kodi::DtsHdMa))
            && self.stats.data_bursts > 0
            && self.chunk.is_some()
    }

    pub fn pause_rep(&self) -> usize {
        self.kodi.map(|k| k.rep()).unwrap_or_else(|| iec::pause_rep(self.iec_type())) as usize
    }

    pub fn slot_frames(&self) -> usize {
        self.pc.and_then(iec::slot_bytes).map(|b| b / self.fb).unwrap_or(0)
    }

    /// a pad of exactly n frames: zeros, or a pause run
    fn pad(&mut self, n: u64, out: &mut dyn Output) {
        let mut left = n as usize;
        // in pieces that keep the pause grid: whole Kodi chunks (or bursts),
        // the last piece takes the remainder
        let rep = if self.iec { self.pause_rep() } else { 1 };
        let unit = self.chunk.as_ref().map(|c| c.len() / self.fb).filter(|_| self.iec).unwrap_or(rep).max(1);
        let piece_max = ((1 << 17) / self.fb / unit).max(1) * unit;
        while left > 0 {
            let k = if left > piece_max + 2 * rep { piece_max } else { left };
            let mut b = std::mem::take(&mut self.buf);
            b.resize(k * self.fb, 0);
            if self.iec {
                iec::kodi_pause_run(&mut b, k, self.fb, rep, self.chunk.as_deref());
            } else {
                b.fill(0);
            }
            out.write(&b);
            self.buf = b;
            left -= k;
        }
    }

    /// `d` more client frames dropped from rd on, after any drop still running: drops compose,
    /// so a latch applied while one runs moves the content exactly as it would at its end
    pub(crate) fn drop_more(&mut self, d: u64) {
        let to = self.skip_to.unwrap_or(self.rd) + d;
        self.skip_to = Some(to);
        self.c_e = to;
    }

    /// the second half of a GEN or FLUSH latch: `fill` real frames (told, not
    /// hidden) that bring the frames ahead of the boundary up to the floor,
    /// then the latch's own insertion (hidden), then the latch is done
    pub fn finish_fill(&mut self, fill: u64, out: &mut dyn Output) {
        let Some((seq, l)) = self.pending_fill.take() else { return };
        self.landed = Some((seq, out.written(), 0));
        if fill > 0 {
            self.pad(fill, out);
            self.stats.floor_frames += fill;
        }
        if l.insert > 0 {
            self.pad(l.insert as u64, out);
            self.stats.inserted_frames += l.insert as u64;
        } else if l.insert < 0 {
            self.drop_more((-l.insert) as u64);
        }
        self.latch_done = seq;
        self.latch_applied = seq;
        out.commit(self.c_e, self.generation, self.latch_applied, None, self.hide_shift);
    }

    /// a cut is queued after `seq`: a FLUSH or DROP of `generation`, or a GEN
    fn cut_follows(inp: &dyn Input, seq: u32, generation: u32) -> bool {
        let last = inp.latch_seq();
        let mut q = seq.wrapping_add(1);
        while (last.wrapping_sub(q) as i32) >= 0 {
            let l = inp.latch(q);
            if l.kind == latch::GEN || (matches!(l.kind, latch::FLUSH | latch::DROP) && l.generation == generation) {
                return true;
            }
            q = q.wrapping_add(1);
        }
        false
    }

    /// a GEN latch is queued after `seq`
    fn gen_follows(inp: &dyn Input, seq: u32) -> bool {
        let last = inp.latch_seq();
        let mut q = seq.wrapping_add(1);
        while (last.wrapping_sub(q) as i32) >= 0 {
            if inp.latch(q).kind == latch::GEN {
                return true;
            }
            q = q.wrapping_add(1);
        }
        false
    }

    /// apply the next latch if it can be applied now
    fn try_latch(&mut self, inp: &dyn Input, out: &mut dyn Output, wpos: u64) -> Option<Option<u32>> {
        if self.pending_fill.is_some() {
            return None;
        }
        let seq = self.latch_done.wrapping_add(1);
        if (inp.latch_seq().wrapping_sub(seq) as i32) < 0 {
            return None;
        }
        let l = inp.latch(seq);
        let current = l.generation == self.generation;
        // A cut queued after this latch (a FLUSH or DROP of this generation,
        // or a new generation) cuts what this one waits for. On the box a
        // seek through a hold deadlocked: Kodi's generation mark made a LAND
        // that waits until rd reaches it, the hold stopped rd short of it,
        // and the drop and the prepare's generation queued behind it were
        // never applied (no sound, every prepare unacknowledged)
        let cut_after = Self::cut_follows(inp, seq, l.generation);
        match l.kind {
            latch::GEN => {}
            // waits for the frames written before it, unless a prepare followed:
            // the plugin zeroes wpos before a GEN latch, so they never come
            latch::FLUSH | latch::DROP if current && wpos < l.wpos && !Self::gen_follows(inp, seq) => return None,
            // a position latch (LAND, SPOT) applies once rd is at its wpos; not one whose
            // frames a later cut takes
            k if positional(k) && current && self.rd < l.wpos && !cut_after => return None,
            _ => {}
        }
        // No latch waits for a drop still running: a position latch's own move composes with
        // it (`drop_more`: its drop added to the one running, its pad written ahead of the
        // frames after the drop, which the dropped ones never are), as when applied at the
        // drop's end; a cut ends it. Latches waiting for drops deadlocked whenever a latch
        // behind them bounded the drop short of its end: on the box (12-09, 12-10) a cut's
        // negative H, then the timed start's SPOT, or the page's LAND and the SPOT: nothing
        // taken, the plugin's stall bound, Kodi's EPIPE (183 times in a soak)
        let cuts = matches!(l.kind, latch::FLUSH | latch::DROP) || cut_after;
        if cuts && current {
            self.skip_to = None;
        }
        // a position latch a cut follows moves nothing: the cut's own landing (FLUSH, GEN)
        // puts the whole H in again, and a timed start's carrier ahead of content the cut
        // takes is no one's
        if positional(l.kind) && cut_after {
            self.latch_done = seq;
            self.latch_applied = seq;
            out.commit(self.c_e, self.generation, self.latch_applied, None, self.hide_shift);
            return Some(None);
        }
        // the timed start's own cut came first: what this one would cut is the carrier the
        // core put in since; the generation or the boundary is taken, nothing cut or landed
        if self.precut && (l.kind == latch::GEN || (l.kind == latch::FLUSH && current)) {
            let mut ack = None;
            if l.kind == latch::GEN {
                self.generation = l.generation;
                self.rd = 0;
                self.c_e = 0;
                ack = Some(l.generation);
            } else {
                self.rd = l.wpos.max(self.rd);
                self.c_e = self.rd;
            }
            self.skip_to = None;
            self.hide_shift = 0;
            self.latch_done = seq;
            self.latch_applied = seq;
            out.commit(self.c_e, self.generation, self.latch_applied, None, self.hide_shift);
            return Some(ack);
        }
        let mut ack = None;
        let mut cut_from = None;
        match l.kind {
            latch::GEN => {
                self.generation = l.generation;
                self.rd = 0;
                self.c_e = 0;
                cut_from = Some(out.written());
                self.skip_to = None;
                ack = Some(l.generation);
            }
            latch::FLUSH | latch::DROP if current => {
                self.rd = l.wpos.max(self.rd);
                self.c_e = self.rd;
                cut_from = Some(out.written());
            }
            _ => {}
        }
        if cut_from.is_some() {
            self.stats.cuts += 1;
            // a cut of the player's own after the timed start's (a seek again before its first
            // frame: Kodi's DROP): the timed start is over, its carrier cut with the rest. Its
            // precut kept, the seek's FLUSH after it was taken for the start's own and made no
            // hold, and the next timed start's cut was not made at all (the box, soak14 12-10:
            // that start waited for a latency measured again, a DEFECT at 461 ms)
            (self.precut, self.spot_answered) = (false, false);
        }
        // GEN and FLUSH: the cut goes out now; the fill to the floor and the
        // insertion wait for the holder to have cut (finish_fill). What the live re-lands
        // moved goes with the cut: the shift is 0 from the cut's own commit on, so the told
        // delay counts the latch's whole H (pending) against what is left, once
        if l.kind == latch::GEN || (l.kind == latch::FLUSH && current) {
            self.hide_shift = 0;
            out.commit(self.c_e, self.generation, self.latch_applied, cut_from, self.hide_shift);
            self.pending_fill = Some((seq, l));
            return Some(ack);
        }
        if current || l.kind == latch::GEN {
            // A LAND that lands H whole (into another display mode: the plugin's insertion is
            // its H less the H it told before) lands it against the H in force, the shift of
            // the live re-lands in it: that much less goes in, and the shift is 0 after it.
            // The told delay is continuous across it (the plugin counts the latch's insertion
            // pending, and the shift, until this commit). A LAND that keeps H keeps the shift
            let mut insert = l.insert;
            if (l.kind == latch::SPOT || (l.kind == latch::LAND && self.precut)) && self.spot_placed_by_hold {
                insert = 0;
            }
            if l.kind == latch::LAND && l.keep == 0 {
                insert -= self.hide_shift;
                self.hide_shift = 0;
                self.landed = Some((seq, out.written(), insert));
            }
            if insert > 0 {
                self.pad(insert as u64, out);
                self.stats.inserted_frames += insert as u64;
            } else if insert < 0 {
                self.drop_more((-insert) as u64);
            }
        }
        self.latch_done = seq;
        self.latch_applied = seq;
        out.commit(self.c_e, self.generation, self.latch_applied, cut_from, self.hide_shift);
        Some(ack)
    }

    /// one tick: latches, then consumption up to `target` frames in the core ring
    pub fn step(&mut self, inp: &dyn Input, out: &mut dyn Output, target: u64) -> Step {
        self.step_in(inp, out, target, false)
    }

    /// `step` from a player whose own pause has landed (state PAUSED): what it wrote before
    /// it is there, its pointer still (a deepening granted in the pause hold is taken from it:
    /// `engine::vshold::vs_deepen`)
    pub fn step_paused(&mut self, inp: &dyn Input, out: &mut dyn Output, target: u64) -> Step {
        self.step_in(inp, out, target, true)
    }

    fn step_in(&mut self, inp: &dyn Input, out: &mut dyn Output, target: u64, paused: bool) -> Step {
        let mut ack = None;
        let mut wpos = inp.wpos();
        loop {
            while let Some(a) = self.try_latch(inp, out, wpos) {
                if a.is_some() {
                    ack = a;
                    wpos = inp.wpos();
                }
            }
            // never past an unapplied latch of this generation. A bitstream's
            // unit that a position latch (LAND, SPOT) falls inside (the player's
            // write was cut in two: the plugin latches at its wpos) is taken whole:
            // it cuts nothing and applies once rd is at or past it, and a unit
            // never goes in part, so stopping inside it would wait for ever
            // (on the box: TrueHD after a seek, Kodi's writes timed out). A drop
            // running goes as far as the latch and on after it (`drop_more`)
            let mut limit = wpos;
            let mut hard = wpos;
            let ls = inp.latch_seq();
            let mut s = self.latch_done.wrapping_add(1);
            while (ls.wrapping_sub(s) as i32) >= 0 {
                let l = inp.latch(s);
                if l.generation == self.generation && l.wpos < limit {
                    limit = l.wpos;
                }
                if l.generation == self.generation && !positional(l.kind) && l.wpos < hard {
                    hard = l.wpos;
                }
                if l.kind == latch::GEN {
                    limit = self.rd;
                    hard = self.rd;
                    break;
                }
                s = s.wrapping_add(1);
            }
            let st = inp.state();
            let running = st == state::RUNNING || st == state::DRAINING || paused && st == state::PAUSED;
            if self.pending_fill.is_some() {
                break;
            }
            if !running || limit <= self.rd {
                // a LAND at rd can go now
                if self.try_latch(inp, out, wpos).is_some() {
                    continue;
                }
                break;
            }
            let before = self.rd;
            if self.iec {
                self.consume_iec(inp, out, limit, hard.max(limit), target, st == state::DRAINING);
            } else {
                self.consume_pcm(inp, out, limit, target);
            }
            if self.rd == before {
                break;
            }
            if self.rd < limit {
                break; // the core ring is at its target
            }
        }
        Step { ack_gen: ack }
    }

    fn consume_pcm(&mut self, inp: &dyn Input, out: &mut dyn Output, limit: u64, target: u64) {
        if let Some(to) = self.skip_to {
            let n = (to.min(limit)).saturating_sub(self.rd);
            self.rd += n;
            self.stats.dropped_frames += n;
            if self.rd >= to {
                self.skip_to = None;
                self.c_e = self.rd;
                // the drop's end published even when nothing follows it yet (as the
                // bitstream's path does): the told delay never counts dropped frames
                out.commit(self.c_e, self.generation, self.latch_applied, None, self.hide_shift);
            }
            if self.rd >= limit {
                return;
            }
        }
        let fill = out.fill();
        if fill >= target {
            return;
        }
        let n = (limit - self.rd).min(target - fill).min(out.room()) as usize;
        if n == 0 {
            return;
        }
        let mut b = std::mem::take(&mut self.buf);
        b.resize(n * self.fb, 0);
        inp.read(self.rd, n, &mut b);
        out.write(&b);
        self.buf = b;
        self.rd += n as u64;
        self.c_e = self.rd;
        out.commit(self.c_e, self.generation, self.latch_applied, None, self.hide_shift);
    }

    /// frames that are verified silence: PCM all zero; a bitstream with no
    /// data burst in it (zeros, pause or null bursts)
    pub fn is_silence(&self, b: &[u8]) -> bool {
        if !self.iec {
            return b.iter().all(|&x| x == 0);
        }
        let frames = b.len() / self.fb;
        (0..frames).all(|f| iec::Header::parse(&b[f * self.fb..]).is_none_or(|h| !h.is_data()))
    }

    /// whether the player's next n frames (from `rd`, past a drop still running: `skip_to`) are
    /// verified silence, read through the
    /// pump's own buffer: it grows to the largest n once and is reused, never allocated per
    /// tick (P5: the renderer route's pause hold allocated n frames at every tick once its
    /// ring was full)
    pub fn due_is_silence(&mut self, inp: &dyn Input, n: usize) -> bool {
        let mut b = std::mem::take(&mut self.buf);
        b.resize(n * self.fb, 0);
        inp.read(self.skip_to.unwrap_or(self.rd), n, &mut b);
        let quiet = self.is_silence(&b);
        self.buf = b;
        quiet
    }

    /// n frames of verified silence the player wrote are dropped (a soft
    /// hold's core ring is full): taken, never played, and not told. A drop still running
    /// (`skip_to`) takes them after its own (`due_is_silence` verified those): the read
    /// position moved past it instead, the drop's end stood behind it and its c_e was lost
    /// (the live re-land's give-back read `skip_to - rd` from it, engine/reland.rs)
    pub fn drop_silence(&mut self, n: u64, out: &mut dyn Output) {
        if self.skip_to.is_some() {
            self.drop_more(n);
            return;
        }
        self.rd += n;
        self.c_e = self.rd;
        self.stats.dropped_frames += n;
        out.commit(self.c_e, self.generation, self.latch_applied, None, self.hide_shift);
    }

    fn sync_in(&self, b: &[u8], frame: usize) -> bool {
        iec::sync_at(&b[frame * self.fb..])
    }

    /// units that start before `limit`, read up to `hard` (a unit a LAND
    /// latch falls inside goes whole)
    fn consume_iec(&mut self, inp: &dyn Input, out: &mut dyn Output, limit: u64, hard: u64, target: u64, draining: bool) {
        let fb = self.fb;
        let hdr_frames = 8usize.div_ceil(fb);
        loop {
            if self.rd >= limit {
                return;
            }
            let avail = (hard - self.rd) as usize;
            let dropping = self.skip_to.is_some();
            if !dropping && out.fill() >= target {
                return;
            }
            // look at up to one MAT slot (the longest burst period, and the
            // longest Kodi pause chunk) plus two bursts and a header
            let look = avail.min(61440 / fb + 2 * self.pause_rep() + hdr_frames);
            // Looked at first as far as a pause burst and the next sync: a
            // run of the player's pause bursts (a few frames each) read the
            // whole look for each, 61 KB at 192 kHz x 8 for every 4 frames
            // (a drop of 41500 frames read 49.9 M; on the box, the tick that
            // dropped 41498 frames after a seek on the renderer route ran
            // 23.9 ms). The whole look only when the near one cannot say
            let near = look.min(2 * self.pause_rep() + 2 * hdr_frames);
            let mut b = std::mem::take(&mut self.buf);
            b.resize(near * fb, 0);
            inp.read(self.rd, near, &mut b);
            let (mut unit, sure) = self.classify(&b, near, avail, draining, hdr_frames);
            if !sure && near < look {
                b.resize(look * fb, 0);
                inp.read(self.rd, look, &mut b);
                unit = self.classify(&b, look, avail, draining, hdr_frames).0;
            }
            let Some((mut n, kind)) = unit else {
                self.buf = b;
                return;
            };
            if out.room() < n as u64 && !dropping {
                self.buf = b;
                return;
            }
            if dropping {
                self.stats.dropped_frames += n as u64;
                self.rd += n as u64;
                let to = self.skip_to.unwrap();
                if self.rd >= to {
                    // the whole bursts went past the amount: the remainder is a pause run
                    let r = self.rd - to;
                    self.skip_to = None;
                    self.buf = b;
                    if r > 0 {
                        self.pad(r, out);
                    }
                    self.c_e = self.rd;
                    out.commit(self.c_e, self.generation, self.latch_applied, None, self.hide_shift);
                } else {
                    self.buf = b;
                }
                continue;
            }
            match kind {
                Unit::Data(h) => {
                    self.resync = false;
                    let t = h.data_type();
                    if !iec::types_for_codec(self.codec).is_empty() && !iec::types_for_codec(self.codec).contains(&t) {
                        self.stats.codec_mismatches += 1;
                    }
                    if self.pc != Some(h.pc) {
                        self.pc = Some(h.pc);
                        self.pad_dirty = true;
                    }
                    let pl = (8 + h.payload_bytes()).min(n * fb);
                    self.learn(&h, &b[8.min(pl)..pl]);
                    self.stats.data_bursts += 1;
                    out.write(&b[..n * fb]);
                }
                Unit::OwnPause => {
                    self.resync = false;
                    self.stats.own_pause_bursts += 1;
                    out.write(&b[..n * fb]);
                }
                Unit::Run { garbage, closed } => {
                    if garbage {
                        self.stats.garbage_frames += n as u64;
                    }
                    if garbage || self.resync {
                        // not the player's pause: the tail bursts of a Kodi chunk; an
                        // open run keeps one burst back, so its last burst can take
                        // the remainder as stuffing when it closes
                        let rep = self.pause_rep();
                        if !closed {
                            if n < 2 * rep {
                                self.buf = b;
                                return;
                            }
                            n = (n - rep) / rep * rep;
                        }
                        self.stats.substituted_frames += n as u64;
                        iec::pause_run(&mut b, n, fb, rep, 0);
                    } else if self.pauses_as_today() {
                        // the player's zeros become the chunks Kodi writes there today:
                        // whole chunks; an open run waits for its next whole chunk
                        // read in place: a clone of it (61 KB for TrueHD) was allocated and
                        // copied on the real-time tick at every zero run (P3)
                        let cf = self.chunk.as_ref().unwrap().len() / fb;
                        let whole = n / cf * cf;
                        if whole == 0 && !closed {
                            self.buf = b;
                            return;
                        }
                        if !closed {
                            n = whole;
                        }
                        let rep = self.pause_rep();
                        iec::kodi_pause_run(&mut b, whole, fb, rep, self.chunk.as_deref());
                        b[whole * fb..n * fb].fill(0); // a closed run's rest stays the player's zeros
                        self.stats.substituted_frames += whole as u64;
                    } else {
                        b[..n * fb].fill(0);
                    }
                    out.write(&b[..n * fb]);
                }
            }
            self.buf = b;
            self.rd += n as u64;
            self.c_e = self.rd;
            out.commit(self.c_e, self.generation, self.latch_applied, None, self.hide_shift);
        }
    }

    /// the unit at rd: its length and kind, or None to wait for more frames;
    /// and whether that answer is the same however far past `look` the
    /// frames had been looked at (a sync ended the unit inside `look`, a
    /// burst's whole period was in it, or it waits on `avail` alone)
    fn classify(&self, b: &[u8], look: usize, avail: usize, draining: bool, hdr_frames: usize) -> (Option<(usize, Unit)>, bool) {
        let fb = self.fb;
        if look < hdr_frames {
            return (if draining { Some((look, Unit::Run { garbage: b[..look * fb].iter().any(|&x| x != 0), closed: true })) } else { None }, look == avail);
        }
        if let Some(h) = Header::parse(b) {
            if h.is_data() {
                let slot = h.slot_bytes().map(|x| x / fb).unwrap_or(0);
                if slot == 0 {
                    // an unknown type: as far as the next sync
                    let (n, sure) = self.run_to_sync(b, look, avail, draining, 1);
                    return (n.map(|n| (n, Unit::OwnPause)), sure);
                }
                if avail < slot {
                    return (if draining { Some((avail, Unit::Data(h))) } else { None }, true);
                }
                // a sync after the payload but inside the period ends the unit there
                let payload_end = (8 + h.payload_bytes()).div_ceil(fb).max(hdr_frames);
                for f in payload_end..slot.min(look) {
                    if self.sync_in(b, f) {
                        return (Some((f, Unit::Data(h))), true);
                    }
                }
                return (Some((slot, Unit::Data(h))), slot <= look);
            }
            // the player's own pause or null burst: up to the next sync
            let (n, sure) = self.run_to_sync(b, look, avail, draining, 1);
            return (n.map(|n| (n, Unit::OwnPause)), sure);
        }
        // no burst here: a run up to the next sync
        let mut end = None;
        for f in 1..look {
            if self.sync_in(b, f) {
                end = Some(f);
                break;
            }
        }
        let garbage = |n: usize| b[..n * fb].iter().any(|&x| x != 0);
        match end {
            Some(n) => (Some((n, Unit::Run { garbage: garbage(n), closed: true })), true),
            None if draining => (Some((look, Unit::Run { garbage: garbage(look), closed: true })), look == avail),
            // open: the consumer decides how much of it can go now
            None => (Some((look, Unit::Run { garbage: garbage(look), closed: false })), look == avail),
        }
    }

    /// up to the next sync from `from`, and whether one was found inside
    /// `look` (else the answer is `look`'s: a longer look may find one)
    fn run_to_sync(&self, b: &[u8], look: usize, avail: usize, draining: bool, from: usize) -> (Option<usize>, bool) {
        for f in from.max(8usize.div_ceil(self.fb))..look {
            if self.sync_in(b, f) {
                return (Some(f), true);
            }
        }
        let slot = self.slot_frames().max(2 * self.pause_rep());
        if avail >= slot || draining {
            return (Some(look.min(slot.max(1))), look == avail);
        }
        (None, look == avail)
    }
}

/// A hold that takes the player's frames at the real-time pace and keeps them unheard: the
/// soft hold (a backend's), the renderer route's pause hold (`render::Paused`) and its wait for
/// the player's clock (`render::Stood`). The player's pointer moves as a device's does: what
/// the output would have taken since the hold began (or the last cut in it) goes into the ring,
/// less the silence dropped at that pace once the ring is full. Silence that does not fit is
/// dropped (counted, never told); the player's content never is: it overflows the hold, which
/// ends, and the fill it ended at is kept (`KeepFill`) so the pointer goes on at the same pace
/// after it
#[derive(Clone, Copy, Debug)]
pub struct PacedHold {
    /// the pump's cuts when the hold began (a hold a cut ends reads it)
    pub since_cuts: u64,
    /// the real-time pace counts from here (the hold, or the last cut in it)
    pub pace_from: u64,
    /// the pump's cuts when the pace last started
    pub cuts: u64,
    /// silence dropped at that pace since (the ring full)
    pub dropped: u64,
    /// the player's content did not fit the ring: the hold ends
    pub overflow: bool,
}

/// one tick of a `PacedHold`: the fill the pump takes the player's frames up to this tick
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Paced {
    /// the hold goes on
    Take(u64),
    /// the player's content overflowed the ring this tick: the hold ends (its fill kept)
    Overflowed(u64),
    /// overflowed before
    Over(u64),
}

/// The fill a paced hold ended at when the player's content overflowed it, kept so the
/// player's pointer goes on at the real-time pace after the hold, until the next cut (the fill,
/// the pump's cuts then). Set by `PacedHold::step` alone; every output's target goes through
/// `target`
#[derive(Clone, Copy, Debug, Default)]
pub struct KeepFill(Option<(u64, u64)>);

impl KeepFill {
    /// `target`, at least the fill kept while no cut came since it (`cuts`: the pump's now);
    /// a cut lets it go
    pub fn target(&mut self, target: u64, cuts: u64) -> u64 {
        match self.0 {
            Some((f, c)) if c == cuts => target.max(f),
            Some(_) => {
                self.0 = None;
                target
            }
            None => target,
        }
    }

    /// a fill is kept (as of the last `target`)
    pub fn is_kept(&self) -> bool {
        self.0.is_some()
    }
}

impl PacedHold {
    pub fn new(now: u64, cuts: u64) -> PacedHold {
        PacedHold { since_cuts: cuts, pace_from: now, cuts, dropped: 0, overflow: false }
    }

    /// The fill the pump takes the player's frames up to at `now`: `base` (the output's own
    /// target, at least the fill `keep` holds) plus what the real-time pace took since, less
    /// the silence dropped. With the ring full (less than a `period` of room) and frames due,
    /// verified silence is dropped, else the hold overflows and `keep` keeps the fill it ended
    /// at
    #[allow(clippy::too_many_arguments)]
    pub fn step(&mut self, now: u64, rate: u32, period: u64, base: u64, keep: &mut KeepFill, pump: &mut Pump, inp: &dyn Input, out: &mut dyn Output) -> Paced {
        let base = keep.target(base, pump.stats.cuts);
        if self.overflow {
            return Paced::Over(base);
        }
        if self.cuts != pump.stats.cuts {
            (self.cuts, self.pace_from, self.dropped) = (pump.stats.cuts, now, 0);
        }
        let paced = (now.saturating_sub(self.pace_from) as u128 * rate as u128 / 1_000_000_000) as u64;
        let t = base + paced.saturating_sub(self.dropped);
        // (the frames due past a drop still running: those up to its end are not played)
        let due = t.saturating_sub(out.fill()).min(inp.wpos().saturating_sub(pump.skip_to.unwrap_or(pump.rd)));
        if inp.state() == state::RUNNING && out.room() < period.max(1) && due > 0 && inp.latch_seq() == pump.latch_done {
            if pump.due_is_silence(inp, due as usize) {
                pump.drop_silence(due, out);
                self.dropped += due;
            } else {
                self.overflow = true;
                let f = out.fill();
                keep.0 = Some((f, pump.stats.cuts));
                return Paced::Overflowed(base.max(f));
            }
        }
        Paced::Take(t)
    }
}

#[derive(Debug, Clone, Copy)]
enum Unit {
    Data(Header),
    OwnPause,
    Run { garbage: bool, closed: bool },
}

#[cfg(test)]
pub mod mem {
    //! in-memory Input and Output for the unit tests
    use super::*;

    pub struct MemIn {
        pub fb: usize,
        pub data: Vec<u8>, // client frames from 0 (no wrap needed in tests)
        pub wpos: u64,
        pub state: u32,
        pub latches: Vec<Latch>, // seq 1 is latches[0]
        pub reads: std::cell::Cell<(u64, u64)>, // (calls, frames)
    }

    impl MemIn {
        pub fn new(fb: usize) -> Self {
            MemIn { fb, data: Vec::new(), wpos: 0, state: state::RUNNING, latches: Vec::new(), reads: Default::default() }
        }
        pub fn push(&mut self, b: &[u8]) {
            assert_eq!(b.len() % self.fb, 0);
            self.data.extend_from_slice(b);
            self.wpos = (self.data.len() / self.fb) as u64;
        }
        pub fn add_latch(&mut self, kind: u32, generation: u32, wpos: u64, hide: i64, insert: i64) {
            self.latches.push(Latch { kind, generation, wpos, hide, insert, keep: (kind == latch::DROP) as u32, ..Default::default() });
        }
        /// a latch with the plugin's keep flag as given (a LAND that keeps H, or lands it whole)
        pub fn add_latch_keep(&mut self, kind: u32, generation: u32, wpos: u64, hide: i64, insert: i64, keep: bool) {
            self.latches.push(Latch { kind, generation, wpos, hide, insert, keep: keep as u32, ..Default::default() });
        }
    }

    impl Input for MemIn {
        fn frame_bytes(&self) -> usize {
            self.fb
        }
        fn wpos(&self) -> u64 {
            self.wpos
        }
        fn state(&self) -> u32 {
            self.state
        }
        fn latch_seq(&self) -> u32 {
            self.latches.len() as u32
        }
        fn latch(&self, seq: u32) -> Latch {
            self.latches[seq as usize - 1]
        }
        fn read(&self, at: u64, frames: usize, dst: &mut [u8]) {
            let (c, f) = self.reads.get();
            self.reads.set((c + 1, f + frames as u64));
            let a = at as usize * self.fb;
            dst[..frames * self.fb].copy_from_slice(&self.data[a..a + frames * self.fb]);
        }
    }

    #[derive(Default)]
    pub struct MemOut {
        pub fb: usize,
        pub bytes: Vec<u8>,
        pub taken: u64,
        pub units: Vec<u64>,
        pub commits: Vec<(u64, u64, u32, u32, Option<u64>)>, // (written, c_e, generation, applied, cut)
    }

    impl MemOut {
        pub fn new(fb: usize) -> Self {
            MemOut { fb, ..Default::default() }
        }
        /// the holder takes everything written so far
        pub fn drain(&mut self) {
            self.taken = self.written();
        }
        /// e − c_e of the last commit: what the told delay sees of the pipeline
        pub fn ahead(&self) -> i64 {
            let c = self.commits.last().unwrap();
            c.0 as i64 - c.1 as i64
        }
    }

    impl Output for MemOut {
        fn fill(&self) -> u64 {
            self.written() - self.taken
        }
        fn room(&self) -> u64 {
            1 << 30
        }
        fn written(&self) -> u64 {
            (self.bytes.len() / self.fb) as u64
        }
        fn write(&mut self, b: &[u8]) {
            assert_eq!(b.len() % self.fb, 0);
            self.units.push(self.written());
            self.bytes.extend_from_slice(b);
        }
        fn commit(&mut self, c_e: u64, generation: u32, applied: u32, cut: Option<u64>, _hide_shift: i64) {
            self.commits.push((self.written(), c_e, generation, applied, cut));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::mem::*;
    use super::*;
    use crate::shm::{codec, fmt};

    /// A paced hold's overflow keeps its fill for every target after it, until a cut: driven
    /// through `PacedHold::step` as the pause hold drives it (its fill from what each tick
    /// returns), the overflow's tick, the ticks after it (`Over`), and a cut. The pause hold's
    /// `Over` took its own target before (the fill dropped back to it at the next tick), and its
    /// kept fill was applied with no look at the cuts (held past one)
    #[test]
    fn a_paced_holds_overflow_keeps_its_fill_until_a_cut() {
        let mut inp = MemIn::new(4);
        gen1(&mut inp);
        let data: Vec<u8> = (1..=4800u32).flat_map(|i| i.to_le_bytes()).collect();
        inp.push(&data);
        let mut out = MemOut::new(4);
        let mut p = Pump::new(4, false, fmt::S16_LE, 2, 48000, codec::STEREO_PCM);
        // the output holds 1000 frames as the hold begins, its own target 480
        run(&mut p, &inp, &mut out, 1000);
        assert_eq!(out.fill(), 1000);
        let (target, ms) = (480, 1_000_000);
        let mut hold = PacedHold::new(0, p.stats.cuts);
        let mut keep = KeepFill::default();
        // the ring full (less than a period of room) and the player's content due: it overflows
        let full = 1 << 31;
        let tick = |hold: &mut PacedHold, keep: &mut KeepFill, p: &mut Pump, out: &mut MemOut, now: u64| {
            let r = hold.step(now, 48000, full, target, keep, p, &inp, out);
            let (Paced::Take(t) | Paced::Overflowed(t) | Paced::Over(t)) = r;
            run(p, &inp, out, t);
            r
        };
        assert_eq!(tick(&mut hold, &mut keep, &mut p, &mut out, 0), Paced::Take(480), "nothing paced yet");
        assert_eq!(tick(&mut hold, &mut keep, &mut p, &mut out, 20 * ms), Paced::Overflowed(1000), "overflowed at the fill");
        for n in 1..=3 {
            assert_eq!(tick(&mut hold, &mut keep, &mut p, &mut out, (20 + n) * ms), Paced::Over(1000), "kept after it ({n})");
            assert_eq!(out.fill(), 1000);
        }
        // a cut lets it go: the output's own target
        p.stats.cuts += 1;
        assert_eq!(tick(&mut hold, &mut keep, &mut p, &mut out, 30 * ms), Paced::Over(480), "let go at the cut");
        assert!(!keep.is_kept());
        p.stats.cuts -= 1;
        assert_eq!(keep.target(target, p.stats.cuts), 480, "gone for good");
    }

    /// A paced hold dropping the player's silence while a drop runs (a live re-land's sooner,
    /// `skip_to`): the silence is verified and dropped past the drop's end, which moves on by
    /// it. The read position moved past the drop's end instead, its c_e lost with it, and the
    /// re-land's give-back read `skip_to - rd` below zero (engine/reland.rs)
    #[test]
    fn a_paced_holds_silence_drop_goes_after_a_running_drop() {
        let mut inp = MemIn::new(4);
        gen1(&mut inp);
        inp.push(&[0u8; 4800 * 4]);
        let mut out = MemOut::new(4);
        let mut p = Pump::new(4, false, fmt::S16_LE, 2, 48000, codec::STEREO_PCM);
        run(&mut p, &inp, &mut out, 1000);
        assert_eq!((p.rd, out.fill()), (1000, 1000));
        p.drop_more(100);
        let mut hold = PacedHold::new(0, p.stats.cuts);
        let mut keep = KeepFill::default();
        // 20 ms paced on the output's target of 480: 1440, the output holding 1000: 440 due
        let r = hold.step(20_000_000, 48000, 1 << 31, 480, &mut keep, &mut p, &inp, &mut out);
        assert_eq!(r, Paced::Take(1440));
        assert_eq!((p.rd, p.skip_to, p.c_e), (1000, Some(1540), 1540), "the silence after the running drop");
        let (Paced::Take(t) | Paced::Overflowed(t) | Paced::Over(t)) = r;
        run(&mut p, &inp, &mut out, t);
        // the drop and the silence taken (540), then the output filled to the target from there
        assert_eq!((p.skip_to, p.stats.dropped_frames, p.rd - out.fill()), (None, 540, 1540 - 1000));
        assert_eq!(p.c_e, p.rd);
    }

    /// a step and, as the engine does once the holder cut, the latch's second half (no fill)
    fn run(p: &mut Pump, inp: &dyn Input, out: &mut dyn Output, target: u64) -> Step {
        let mut s = p.step(inp, out, target);
        while p.pending_fill.is_some() {
            p.finish_fill(0, out);
            let s2 = p.step(inp, out, target);
            s.ack_gen = s.ack_gen.or(s2.ack_gen);
        }
        s
    }

    fn burst(t: u8, slot_frames: usize, fb: usize, payload: usize, seq: u32) -> Vec<u8> {
        let mut b = vec![0u8; slot_frames * fb];
        b[0..2].copy_from_slice(&iec::PA.to_le_bytes());
        b[2..4].copy_from_slice(&iec::PB.to_le_bytes());
        b[4..6].copy_from_slice(&(t as u16).to_le_bytes());
        let pd = if t == iec::T_AC3 || t == iec::T_DTS1 { payload * 8 } else { payload };
        b[6..8].copy_from_slice(&(pd as u16).to_le_bytes());
        for i in 0..payload {
            b[8 + i] = (seq as usize * 31 + i * 7) as u8 | 1;
        }
        if t == iec::T_TRUEHD {
            // a major sync at 48 kHz where Kodi's parser finds it (swapped words)
            b[8 + 16..8 + 22].copy_from_slice(&[0x72, 0xF8, 0xBA, 0x6F, 0x00, 0x00]);
        }
        b
    }

    fn gen1(inp: &mut MemIn) {
        inp.add_latch(latch::GEN, 1, 0, 0, 0);
    }

    #[test]
    fn pcm_passes_frame_for_frame() {
        let mut inp = MemIn::new(4);
        gen1(&mut inp);
        let mut out = MemOut::new(4);
        let mut p = Pump::new(4, false, fmt::S16_LE, 2, 48000, codec::STEREO_PCM);
        let data: Vec<u8> = (0..4000u32).flat_map(|i| i.to_le_bytes()).collect();
        let s = run(&mut p, &inp, &mut out, 1 << 20);
        assert_eq!(s.ack_gen, Some(1));
        inp.push(&data);
        run(&mut p, &inp, &mut out, 1 << 20);
        assert_eq!(out.bytes, data);
        assert_eq!(p.rd, 4000);
        assert_eq!(out.ahead(), 0);
    }

    #[test]
    fn the_fill_target_paces_consumption() {
        let mut inp = MemIn::new(4);
        gen1(&mut inp);
        inp.push(&vec![1u8; 4 * 1000]);
        let mut out = MemOut::new(4);
        let mut p = Pump::new(4, false, fmt::S16_LE, 2, 48000, codec::STEREO_PCM);
        run(&mut p, &inp, &mut out, 192);
        assert_eq!(out.written(), 192);
        out.drain();
        run(&mut p, &inp, &mut out, 192);
        assert_eq!(out.written(), 384);
    }

    fn zero_run_case(t: u8, slot: usize, fb: usize, payload: usize, c: u32, rep: u64) -> (Vec<u8>, Vec<u8>, Pump) {
        let mut inp = MemIn::new(fb);
        gen1(&mut inp);
        let mut stream = Vec::new();
        stream.extend(vec![0u8; 700 * fb]); // the player's zero fill before the first burst
        for k in 0..3 {
            stream.extend(burst(t, slot, fb, payload, k));
        }
        stream.extend(vec![0u8; slot * 2 * fb + 5 * fb]); // a pause as zeros, not a multiple of the repetition
        stream.extend(burst(t, slot, fb, payload, 3));
        let mut out = MemOut::new(fb);
        let mut p = Pump::new(fb, true, fmt::S16_LE, fb / 2, 192000, c);
        run(&mut p, &inp, &mut out, 1 << 30);
        inp.push(&stream);
        run(&mut p, &inp, &mut out, 1 << 30);
        assert_eq!(out.bytes.len(), stream.len(), "same length");
        let s = iec::check_structure(&out.bytes, fb, rep);
        assert_eq!(s.data_bursts, 4);
        assert_eq!((s.overlaps, s.garbage_bytes), (0, 0), "{s:?}");
        for (off, _) in &s.data {
            let o = *off as usize * fb;
            assert_eq!(&out.bytes[o..o + slot * fb], &stream[o..o + slot * fb], "bursts byte for byte");
        }
        assert_eq!(out.ahead(), 0);
        (stream, out.bytes, p)
    }

    #[test]
    fn truehd_zero_runs_become_pause_bursts_once_a_burst_went_out() {
        let (stream, outb, p) = zero_run_case(iec::T_TRUEHD, 3840, 16, 61424, codec::TRUEHD, 4);
        // before the first burst: zeros, as today
        assert!(outb[..700 * 16].iter().all(|&x| x == 0));
        // the pause after it: Kodi's own pause chunks (3840 frames at 48 kHz),
        // the 5 frames that are no whole chunk stay zeros
        assert_eq!(p.stats.substituted_frames, 3840 * 2);
        let chunk = iec::kodi_pause_chunk(iec::Kodi::TrueHd, 48000);
        let at = (700 + 3 * 3840) * 16;
        assert_eq!(&outb[at..at + chunk.len()], &chunk[..]);
        assert_eq!(&outb[at + chunk.len()..at + 2 * chunk.len()], &chunk[..]);
        assert!(outb[at + 2 * chunk.len()..at + 2 * chunk.len() + 5 * 16].iter().all(|&x| x == 0));
        assert_ne!(stream, outb);
    }

    #[test]
    fn ac3_keeps_the_players_zeros_as_today() {
        let (stream, outb, p) = zero_run_case(iec::T_AC3, 1536, 4, 1792, codec::DOLBY_DIGITAL, 3);
        assert_eq!(p.stats.substituted_frames, 0);
        assert_eq!(stream, outb, "byte for byte what the player wrote");
    }

    #[test]
    fn a_burst_moves_only_when_whole() {
        let fb = 16;
        let mut inp = MemIn::new(fb);
        gen1(&mut inp);
        let b = burst(iec::T_TRUEHD, 3840, fb, 61424, 0);
        let mut out = MemOut::new(fb);
        let mut p = Pump::new(fb, true, fmt::S16_LE, 8, 192000, codec::TRUEHD);
        run(&mut p, &inp, &mut out, 1 << 30);
        inp.push(&b[..3000 * fb]);
        run(&mut p, &inp, &mut out, 1 << 30);
        assert_eq!(out.written(), 0, "a partial MAT frame waits");
        inp.push(&b[3000 * fb..]);
        run(&mut p, &inp, &mut out, 1 << 30);
        assert_eq!(out.bytes, b);
    }

    /// On the box (build 7): TrueHD after a seek, a LAND latch (a page
    /// generation, no flush) at a wpos inside a MAT frame (Kodi's write was
    /// cut in two by the room it found): the pump stopped at the latch 3831
    /// frames into a 3840-frame unit, the latch waited for rd to reach it, the
    /// ring filled, Kodi's writes timed out and the player stalled. The unit
    /// goes whole, the latch applies past it, and what follows plays on.
    #[test]
    fn a_land_latch_inside_a_burst_lets_the_burst_go_whole() {
        let fb = 16;
        let mut inp = MemIn::new(fb);
        gen1(&mut inp);
        let b0 = burst(iec::T_TRUEHD, 3840, fb, 61424, 0);
        let b1 = burst(iec::T_TRUEHD, 3840, fb, 61424, 1);
        let b2 = burst(iec::T_TRUEHD, 3840, fb, 61424, 2);
        let mut out = MemOut::new(fb);
        let mut p = Pump::new(fb, true, fmt::S16_LE, 8, 192000, codec::TRUEHD);
        run(&mut p, &inp, &mut out, 1 << 30);
        inp.push(&b0);
        inp.push(&b1[..9 * fb]);
        // the page's generation moved with 9 frames of the next frame written
        inp.add_latch(latch::LAND, 1, 3840 + 9, 0, 0);
        inp.push(&b1[9 * fb..]);
        inp.push(&b2);
        for _ in 0..3 {
            run(&mut p, &inp, &mut out, 1 << 30);
        }
        assert_eq!(p.latch_done, 2, "the LAND applied");
        assert_eq!(p.rd, 3 * 3840, "everything written went on");
        assert_eq!(out.bytes, [b0, b1, b2].concat(), "whole frames, in order");
    }

    /// On the box (2.0 PCM, Kodi's sink kept open between films): the film
    /// start's underrun recovery prepared the stream, its GEN latch landing
    /// with H -460 (460 frames to drop from frame 0); Kodi's clock start moved
    /// the page's generation before the first write, so that write pushed a
    /// LAND at wpos 0. The drop stopped at the LAND's boundary and the LAND
    /// waited for the drop: rd stayed 0 with the ring full, Kodi's write never
    /// returned and every later film was silent. The drop runs through the
    /// LAND's boundary, then the LAND applies.
    #[test]
    fn a_land_inside_a_generations_drop_lets_the_drop_finish() {
        for (land_at, land_hide) in [(0u64, -460i64), (0, -500), (0, -400), (0, 100), (200, -460), (459, -300)] {
            let fb = 8;
            let mut inp = MemIn::new(fb);
            inp.add_latch(latch::GEN, 1, 0, -460, -460);
            let mut out = MemOut::new(fb);
            let mut p = Pump::new(fb, false, fmt::S32_LE, 2, 48000, codec::STEREO_PCM);
            let s = run(&mut p, &inp, &mut out, 1 << 30);
            assert_eq!(s.ack_gen, Some(1));
            let data: Vec<u8> = (0..9600u32).flat_map(|i| [i.to_le_bytes(), (!i).to_le_bytes()].concat()).collect();
            inp.push(&data[..land_at as usize * fb]);
            // the plugin: the LAND's insertion is its H minus the H in force (the GEN's)
            inp.add_latch(latch::LAND, 1, land_at, land_hide, land_hide + 460);
            inp.push(&data[land_at as usize * fb..]);
            for _ in 0..3 {
                run(&mut p, &inp, &mut out, 1 << 30);
            }
            let case = format!("LAND at {land_at} with H {land_hide}");
            assert_eq!(p.latch_done, 2, "{case}: the LAND applied");
            assert_eq!(p.rd, 9600, "{case}: everything written was taken");
            // the GEN's 460 frames dropped, then the LAND's own move: more dropped, or padded
            let moved = land_hide + 460;
            let dropped = 460 + (-moved).max(0) as u64;
            let padded = moved.max(0) as u64;
            assert_eq!(p.stats.dropped_frames, dropped, "{case}");
            assert_eq!(out.written(), 9600 - dropped + padded, "{case}");
            assert!(out.bytes[..padded as usize * fb].iter().all(|&x| x == 0), "{case}: the pad first");
            assert_eq!(&out.bytes[padded as usize * fb..], &data[dropped as usize * fb..], "{case}: then the frames after the drop, in order");
            assert_eq!(out.ahead(), land_hide, "{case}: the pipeline is the H in force, exactly");
        }
    }

    /// the same with a bitstream: the drop is whole bursts and a pause
    /// remainder, through the LAND's boundary
    #[test]
    fn a_land_inside_a_bitstream_drop_lets_the_drop_finish() {
        let fb = 4;
        let mut inp = MemIn::new(fb);
        inp.add_latch(latch::GEN, 1, 0, -2000, -2000);
        let mut out = MemOut::new(fb);
        let mut p = Pump::new(fb, true, fmt::S16_LE, 2, 48000, codec::DOLBY_DIGITAL);
        run(&mut p, &inp, &mut out, 1 << 30);
        inp.add_latch(latch::LAND, 1, 0, -2000, 0);
        for k in 0..6 {
            inp.push(&burst(iec::T_AC3, 1536, fb, 1792, k));
        }
        for _ in 0..3 {
            run(&mut p, &inp, &mut out, 1 << 30);
        }
        assert_eq!(p.latch_done, 2, "the LAND applied");
        assert_eq!(p.rd, 6 * 1536);
        assert_eq!(p.stats.dropped_frames, 3072, "two whole bursts");
        assert_eq!(out.ahead(), -2000, "exactly H");
        let s = iec::check_structure(&out.bytes, fb, 3);
        assert_eq!((s.overlaps, s.garbage_bytes, s.gaps_over, s.data_bursts), (0, 0, 0, 4), "{s:?}");
    }

    /// 9600 PCM frames of 8 bytes, each frame's index in its first word (and its complement)
    fn tagged_frames() -> Vec<u8> {
        (0..9600u32).flat_map(|i| [i.to_le_bytes(), (!i).to_le_bytes()].concat()).collect()
    }

    /// What `spot_in_drop_pcm` put out
    struct SpotInDrop {
        /// latches applied, and the last one latched
        done: u32,
        seq: u32,
        /// what the pump read, and what the player wrote
        rd: u64,
        wpos: u64,
        dropped: u64,
        inserted: u64,
        out: MemOut,
        /// what was out before the cut's content: the frames before a FLUSH
        before: u64,
    }

    /// A timed start at a content start whose cut drops H, PCM: the plugin's latches (the cut
    /// dropping 300; at a prepare's first write the page's LAND, `land` its insertion; the SPOT
    /// with 1696 of carrier, at the content start or at wpos 0), then the content after them
    fn spot_in_drop_pcm(first: u32, land: Option<i64>, spot_at_start: bool) -> SpotInDrop {
        let fb = 8;
        let mut inp = MemIn::new(fb);
        inp.add_latch(latch::GEN, 1, 0, 0, 0);
        let mut out = MemOut::new(fb);
        let mut p = Pump::new(fb, false, fmt::S32_LE, 2, 48000, codec::STEREO_PCM);
        run(&mut p, &inp, &mut out, 1 << 30);
        let data = tagged_frames();
        let (at, g) = if first == latch::FLUSH {
            inp.push(&data[..4800 * fb]);
            run(&mut p, &inp, &mut out, 1 << 30);
            inp.add_latch(latch::FLUSH, 1, 4800, -300, -300);
            (4800u64, 1)
        } else {
            inp.add_latch(latch::GEN, 2, 0, -300, -300);
            (0, 2)
        };
        if let Some(li) = land {
            inp.add_latch_keep(latch::LAND, g, at, -300 + li, li, li == 0);
        }
        inp.add_latch(latch::SPOT, g, if spot_at_start { at } else { 0 }, -300 + land.unwrap_or(0), 1696);
        let before = out.written();
        inp.push(&data[at as usize * fb..]);
        for _ in 0..3 {
            run(&mut p, &inp, &mut out, 1 << 30);
        }
        SpotInDrop { done: p.latch_done, seq: inp.latch_seq(), rd: p.rd, wpos: inp.wpos(), dropped: p.stats.dropped_frames, inserted: p.stats.inserted_frames, out, before }
    }

    /// A timed start's SPOT applied inside the drop of its cut's negative H, with or without
    /// the page's LAND between them (a prepare's first write), the SPOT at its content start
    /// or at wpos 0 (the plugin before it said where): every latch applies, the drops add up
    /// (the cut's and the LAND's), the pads go ahead of the frames after them, in order. On
    /// the box the latches waited for the drop the SPOT bounded short of its end: "nothing
    /// taken for 1001 ms ... latches 2/4" (12-10), 183 stalls in a soak (12-09), Kodi's EPIPE
    #[test]
    fn a_timed_start_inside_its_cuts_drop_takes_the_frames() {
        let fb = 8;
        let data = tagged_frames();
        for first in [latch::GEN, latch::FLUSH] {
            let lands: &[Option<i64>] = if first == latch::GEN { &[None, Some(0), Some(-100), Some(100)] } else { &[None] };
            for &land in lands {
                for spot_at_start in [true, false] {
                    let case = format!("cut {first}, LAND {land:?}, SPOT at the start {spot_at_start}");
                    let r = spot_in_drop_pcm(first, land, spot_at_start);
                    assert_eq!(r.done, r.seq, "{case}: every latch applied");
                    assert_eq!(r.rd, r.wpos, "{case}: everything written taken");
                    let li = land.unwrap_or(0);
                    let want_dropped = 300 + (-li).max(0) as u64;
                    let want_pad = 1696 + li.max(0) as u64;
                    assert_eq!(r.dropped, want_dropped, "{case}: the drops added, once each");
                    assert_eq!(r.inserted, want_pad, "{case}: the pads, once each");
                    let at = if first == latch::FLUSH { 4800usize } else { 0 };
                    let tail = &r.out.bytes[r.before as usize * fb..];
                    assert!(tail[..want_pad as usize * fb].iter().all(|&x| x == 0), "{case}: the pads first");
                    assert_eq!(&tail[want_pad as usize * fb..], &data[(at + want_dropped as usize) * fb..], "{case}: then the frames after the drop, in order");
                }
            }
        }
    }

    /// The same on a bitstream: the drop ends inside a burst, which goes whole (the remainder a
    /// pause run), and neither the LAND nor the SPOT stops a burst short. With the SPOT a hard
    /// boundary at wpos 0, the drop could never take the burst it ends in whole: nothing read
    #[test]
    fn a_timed_start_inside_its_cuts_drop_takes_a_bitstream_whole() {
        for land in [false, true] {
            let case = format!("LAND {land}");
            let fb = 4;
            let mut inp = MemIn::new(fb);
            inp.add_latch(latch::GEN, 1, 0, 0, 0);
            let mut out = MemOut::new(fb);
            let mut p = Pump::new(fb, true, fmt::S16_LE, 2, 48000, codec::DOLBY_DIGITAL);
            run(&mut p, &inp, &mut out, 1 << 30);
            inp.add_latch(latch::GEN, 2, 0, -2000, -2000);
            if land {
                inp.add_latch_keep(latch::LAND, 2, 0, -2000, 0, true);
            }
            // a prepare's content start: wpos 0
            inp.add_latch(latch::SPOT, 2, 0, -2000, 1536);
            for k in 0..6 {
                inp.push(&burst(iec::T_AC3, 1536, fb, 1792, k));
            }
            for _ in 0..3 {
                run(&mut p, &inp, &mut out, 1 << 30);
            }
            assert_eq!(p.latch_done, inp.latch_seq(), "{case}: every latch applied");
            assert_eq!(p.rd, 6 * 1536, "{case}: everything written taken");
            assert_eq!(p.stats.dropped_frames, 3072, "{case}: two whole bursts");
            let s = iec::check_structure(&out.bytes, fb, 3);
            assert_eq!((s.overlaps, s.garbage_bytes, s.gaps_over, s.data_bursts), (0, 0, 0, 4), "{case}: {s:?}");
        }
    }

    /// a FLUSH inside a burst still bounds what is read: the frames before it
    /// are the player's last before the flush
    #[test]
    fn a_flush_latch_still_stops_where_it_is() {
        let fb = 16;
        let mut inp = MemIn::new(fb);
        gen1(&mut inp);
        let b0 = burst(iec::T_TRUEHD, 3840, fb, 61424, 0);
        let mut out = MemOut::new(fb);
        let mut p = Pump::new(fb, true, fmt::S16_LE, 8, 192000, codec::TRUEHD);
        run(&mut p, &inp, &mut out, 1 << 30);
        inp.push(&b0[..2000 * fb]);
        inp.add_latch(latch::FLUSH, 1, 3840, 0, 0);
        run(&mut p, &inp, &mut out, 1 << 30);
        assert_eq!(p.rd, 0, "a partial frame before a flush boundary not yet written waits");
    }

    #[test]
    fn an_open_zero_run_moves_in_whole_kodi_chunks() {
        let fb = 16;
        let mut inp = MemIn::new(fb);
        gen1(&mut inp);
        let mut out = MemOut::new(fb);
        let mut p = Pump::new(fb, true, fmt::S16_LE, 8, 192000, codec::TRUEHD);
        run(&mut p, &inp, &mut out, 1 << 30);
        inp.push(&burst(iec::T_TRUEHD, 3840, fb, 61424, 0));
        // the player's silence arrives in pieces: two of Kodi's chunks in all
        inp.push(&vec![0u8; 3000 * fb]);
        run(&mut p, &inp, &mut out, 1 << 30);
        assert_eq!(out.written(), 3840, "no whole chunk yet: the run waits");
        inp.push(&vec![0u8; 4680 * fb]);
        run(&mut p, &inp, &mut out, 1 << 30);
        assert_eq!(out.written(), 3 * 3840);
        inp.push(&burst(iec::T_TRUEHD, 3840, fb, 61424, 1));
        run(&mut p, &inp, &mut out, 1 << 30);
        assert_eq!(out.written(), 4 * 3840);
        let chunk = iec::kodi_pause_chunk(iec::Kodi::TrueHd, 48000);
        assert_eq!(&out.bytes[3840 * fb..3840 * fb + chunk.len()], &chunk[..]);
        let s = iec::check_structure(&out.bytes, fb, 4);
        assert_eq!((s.overlaps, s.garbage_bytes, s.gaps_over, s.data_bursts), (0, 0, 0, 2), "{s:?}");
    }

    #[test]
    fn a_pcm_landing_inserts_exactly_h_before_the_boundary() {
        let mut inp = MemIn::new(4);
        let mut out = MemOut::new(4);
        let mut p = Pump::new(4, false, fmt::S16_LE, 2, 48000, codec::STEREO_PCM);
        inp.add_latch(latch::GEN, 1, 0, 0, 0);
        inp.push(&vec![7u8; 4 * 1000]);
        run(&mut p, &inp, &mut out, 1 << 30);
        let ahead0 = out.ahead();
        // a page generation at 1000 with H = 576 frames (12 ms)
        inp.add_latch(latch::LAND, 1, 1000, 576, 576);
        inp.push(&vec![9u8; 4 * 500]);
        run(&mut p, &inp, &mut out, 1 << 30);
        assert_eq!(out.written(), 1000 + 576 + 500);
        assert!(out.bytes[4000..4000 + 576 * 4].iter().all(|&x| x == 0));
        assert_eq!(&out.bytes[4000 + 576 * 4..4000 + 576 * 4 + 4], &[9, 9, 9, 9]);
        // the pipeline grew by H exactly: hidden from the told delay by hide
        assert_eq!(out.ahead() - ahead0, 576);
        let c = out.commits.iter().find(|c| c.3 == 2).unwrap();
        assert_eq!(c.0 - c.1, 576, "the insertion and latch_applied go out in one commit");
    }

    /// A drop over the player's pause bursts (the frames told for a seek's gap,
    /// dropped once the renderer's latency is measured again) reads each frame
    /// a few times (its near look: 10 frames for a 4-frame burst), never the
    /// whole look for each burst. Each 4-frame pause burst
    /// read the whole look (3849 frames at 192 kHz x 8): 41500 frames dropped
    /// read 49.9 M frames in 13440 reads, 8.1 ms on this host; on the box the
    /// tick that dropped 41498 such frames ran 23.9 ms, the next one 22.956 ms
    /// late, and the pipeline target was raised for it
    #[test]
    fn a_drop_over_pause_bursts_reads_each_frame_a_few_times() {
        let fb = 16;
        for case in ["mat", "zeros", "pause"] {
            let mut inp = MemIn::new(fb);
            let mut out = MemOut::new(fb);
            let mut p = Pump::new(fb, true, fmt::S16_LE, 8, 192000, codec::TRUEHD);
            inp.add_latch(latch::GEN, 1, 0, 0, 0);
            for k in 0..2 {
                inp.push(&burst(iec::T_TRUEHD, 3840, fb, 20000, k));
            }
            run(&mut p, &inp, &mut out, 1 << 30);
            for k in 2..16 {
                match case {
                    "mat" => inp.push(&burst(iec::T_TRUEHD, 3840, fb, 20000, k)),
                    "zeros" => inp.push(&vec![0u8; 3840 * fb]),
                    _ => {
                        let mut b = vec![0u8; 3840 * fb];
                        iec::pause_run(&mut b, 3840, fb, 4, 0);
                        inp.push(&b)
                    }
                }
            }
            let dropped0 = p.stats.dropped_frames;
            p.apply_insert(-41498, &mut out);
            inp.reads.set((0, 0));
            let t0 = std::time::Instant::now();
            run(&mut p, &inp, &mut out, 1 << 30);
            let (calls, frames) = inp.reads.get();
            let dropped = p.stats.dropped_frames - dropped0;
            eprintln!("{case}: a drop of {dropped} frames read {frames} frames in {calls} reads, {:.3} ms", t0.elapsed().as_secs_f64() * 1e3);
            assert!(dropped >= 41498, "{case}: {dropped}");
            // what is read: the dropped frames and what follows them to the end (the rest played)
            let left = inp.wpos - 41498;
            assert!(frames <= 4 * (41498 + left), "{case}: {frames} frames read for a drop of {dropped}");
        }
    }

    #[test]
    fn a_bitstream_drop_is_whole_bursts_and_a_pause_remainder() {
        let fb = 4;
        let mut inp = MemIn::new(fb);
        let mut out = MemOut::new(fb);
        let mut p = Pump::new(fb, true, fmt::S16_LE, 2, 48000, codec::DOLBY_DIGITAL);
        inp.add_latch(latch::GEN, 1, 0, 0, 0);
        for k in 0..2 {
            inp.push(&burst(iec::T_AC3, 1536, fb, 1792, k));
        }
        run(&mut p, &inp, &mut out, 1 << 30);
        let ahead0 = out.ahead();
        // land with H = -2000 frames at frame 3072: drop two bursts (3072), pad 1072
        inp.add_latch(latch::LAND, 1, 3072, -2000, -2000);
        for k in 2..6 {
            inp.push(&burst(iec::T_AC3, 1536, fb, 1792, k));
        }
        run(&mut p, &inp, &mut out, 1 << 30);
        assert_eq!(p.stats.dropped_frames, 3072);
        assert_eq!(out.ahead() - ahead0, -2000, "exactly H");
        let s = iec::check_structure(&out.bytes, fb, 3);
        assert_eq!((s.overlaps, s.garbage_bytes, s.gaps_over), (0, 0, 0), "{s:?}");
        assert_eq!(s.data_bursts, 4);
        // the told delay was continuous at every commit: e - c_e only moved by -2000 once
        let mut prev = None;
        for c in &out.commits {
            let a = c.0 as i64 - c.1 as i64;
            if let Some(pa) = prev {
                assert!(a == pa || a == pa - 2000, "{pa} -> {a}");
            }
            prev = Some(a);
        }
    }

    #[test]
    fn a_flush_skips_the_unread_tail_and_asks_for_a_cut() {
        let mut inp = MemIn::new(4);
        let mut out = MemOut::new(4);
        let mut p = Pump::new(4, false, fmt::S16_LE, 2, 48000, codec::STEREO_PCM);
        inp.add_latch(latch::GEN, 1, 0, 0, 0);
        inp.push(&vec![1u8; 4 * 1000]);
        run(&mut p, &inp, &mut out, 300);
        assert_eq!(p.rd, 300);
        // the player flushed at 1000; frames 300..1000 are the old tail
        inp.add_latch(latch::FLUSH, 1, 1000, 0, 0);
        inp.push(&vec![2u8; 4 * 100]);
        run(&mut p, &inp, &mut out, 1 << 30);
        assert_eq!(p.rd, 1100);
        assert_eq!(out.written(), 400);
        let cut = out.commits.iter().rev().find_map(|c| c.4).unwrap(); // the GEN latch made the first one
        assert_eq!(cut, 300, "everything written before the flush may be cut");
        assert!(out.bytes[300 * 4..].iter().all(|&x| x == 2));
        assert_eq!(out.ahead(), 300 - 1000, "c_e jumped to the boundary");
    }

    #[test]
    fn nothing_past_an_unapplied_latch_is_consumed() {
        let mut inp = MemIn::new(4);
        let mut out = MemOut::new(4);
        let mut p = Pump::new(4, false, fmt::S16_LE, 2, 48000, codec::STEREO_PCM);
        inp.add_latch(latch::GEN, 1, 0, 0, 0);
        inp.push(&vec![1u8; 4 * 100]);
        // the flush latch is visible with its boundary 50 frames ahead of wpos
        inp.add_latch(latch::FLUSH, 1, 150, 0, 0);
        run(&mut p, &inp, &mut out, 1 << 30);
        assert_eq!(p.rd, 100);
        assert_eq!(p.latch_done, 1, "the flush waits for its boundary frame");
        inp.push(&vec![2u8; 4 * 100]);
        run(&mut p, &inp, &mut out, 1 << 30);
        assert_eq!(p.latch_done, 2);
        assert!(out.bytes[100 * 4..].iter().all(|&x| x == 2));
    }

    #[test]
    fn a_new_generation_restarts_at_zero_and_cuts() {
        let mut inp = MemIn::new(4);
        let mut out = MemOut::new(4);
        let mut p = Pump::new(4, false, fmt::S16_LE, 2, 48000, codec::STEREO_PCM);
        inp.add_latch(latch::GEN, 1, 0, 0, 0);
        inp.push(&vec![1u8; 4 * 100]);
        run(&mut p, &inp, &mut out, 1 << 30);
        inp.add_latch(latch::GEN, 2, 0, 48, 48);
        inp.data.clear();
        inp.wpos = 0;
        let s = run(&mut p, &inp, &mut out, 1 << 30);
        assert_eq!(s.ack_gen, Some(2));
        assert_eq!((p.rd, p.c_e, p.generation), (0, 0, 2));
        assert_eq!(out.commits.iter().rev().find_map(|c| c.4), Some(100));
        assert_eq!(out.written(), 148, "H of the new generation after the cut point");
    }
}
