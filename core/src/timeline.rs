// SPDX-License-Identifier: GPL-2.0-or-later
//! The timeline at the driver point and the told delay.
//!
//! The holder publishes, per plugin stream, the stream frame at the driver
//! point `X` (the backend's hw pointer minus the frames its FIFO holds,
//! stamped on CLOCK_MONOTONIC_RAW), the end `e` of everything committed and
//! the client frame `c_e` that follows it. The plugin answers
//!
//! ```text
//! exact = max(e - X(now), 0) + (wpos - c_e)
//! told  = exact - hide - hide_shift + pending
//! ```
//!
//! This module is the same arithmetic in Rust, for the core's own use and
//! for unit tests of its properties. The off-box integration tests do not
//! use it: they check the plugin's figures against the fake backend's log.

use crate::shm::{Stream, Timeline, seq_read, seq_write};
use std::sync::atomic::{Ordering, fence};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Snapshot {
    pub running: bool,
    pub generation: u32,
    pub latch_applied: u32,
    pub x0: i64,
    pub t0_ns: u64,
    pub ns_per_frame: f64,
    pub e: i64,
    pub c_e: u64,
    pub e_client: i64,
    pub pub_ns: u64,
    pub x_end: i64,
    /// proto 5: the live re-lands' shift (yse_shm.h)
    pub hide_shift: i64,
}

impl Snapshot {
    /// The stream's timeline through its latch (yse_shm.h: tl_latch, tl_b),
    /// for the core's real-time tick, which cannot wait out a write. A read
    /// of `tl` alone under its seqlock (64 retries, then nothing) failed at
    /// every tick when the holder stopped inside every write: the core's tick
    /// keeps the holder's phase, and the generation was never acknowledged
    /// (the player's open failed after 5 s) nor a landing's floor finished
    /// before its 2 s bound. Through the latch a write in progress leaves the
    /// other copy whole, one publish older (`pub_ns`). `None` only if the
    /// latch moved during each of 64 copies (a writer that published 32
    /// times while this read ran), or a writer that keeps no latch (yse_shm.h:
    /// `tl` is then read under its seqlock, as before the latch) inside its
    /// write at each try
    pub fn read(st: &Stream) -> Option<Snapshot> {
        for _ in 0..64 {
            let l = st.tl_latch.load(Ordering::Acquire);
            let tl = if l & 1 == 1 { &st.tl_b } else { &st.tl };
            // tl_b is only written while the latch names tl, so its sequence
            // stays 0; tl's is odd only inside a write
            let s = tl.seq.load(Ordering::Acquire);
            if s & 1 == 1 {
                std::hint::spin_loop();
                continue;
            }
            let v = Self::fields(tl);
            fence(Ordering::Acquire);
            if st.tl_latch.load(Ordering::Relaxed) == l && tl.seq.load(Ordering::Relaxed) == s {
                return Some(v);
            }
        }
        None
    }

    /// `tl` alone under its seqlock: what the plugin reads (it waits out a
    /// write; see pcm_yse.c tl_read)
    pub fn read_seq(tl: &Timeline) -> Option<Snapshot> {
        seq_read(&tl.seq, || Self::fields(tl))
    }

    fn fields(tl: &Timeline) -> Snapshot {
        let p = tl as *const Timeline;
        Snapshot {
            running: crate::rd!(p, running) == 1,
            generation: crate::rd!(p, generation),
            latch_applied: crate::rd!(p, latch_applied),
            x0: crate::rd!(p, x0),
            t0_ns: crate::rd!(p, t0_ns),
            ns_per_frame: crate::rd!(p, ns_per_frame_q32) as f64 / 4294967296.0,
            e: crate::rd!(p, e),
            c_e: crate::rd!(p, c_e),
            e_client: crate::rd!(p, e_client),
            pub_ns: crate::rd!(p, pub_ns),
            x_end: crate::rd!(p, x_end),
            hide_shift: crate::rd!(p, hide_shift),
        }
    }

    /// the stream frame at the driver point at `t` (fractional): it runs on
    /// up to `x_end`, past which nothing written plays
    pub fn x_at(&self, t: u64) -> f64 {
        let mut x = self.x0 as f64;
        if self.running && t > self.t0_ns && self.ns_per_frame > 0.0 {
            x += (t - self.t0_ns) as f64 / self.ns_per_frame;
            x = x.min((self.x_end as f64).max(self.x0 as f64));
        }
        x
    }

    /// frames until client frame `wpos` of generation `generation` reaches the driver point
    pub fn exact(&self, t: u64, wpos: u64, generation: u32) -> f64 {
        let ahead = (self.e as f64 - self.x_at(t)).max(0.0);
        let c_e = if self.generation == generation { self.c_e } else { 0 };
        ahead + wpos as f64 - c_e as f64
    }

    /// what the plugin tells: H and the live re-lands' shift hidden, unapplied insertions
    /// counted as if made
    pub fn told(&self, t: u64, wpos: u64, generation: u32, hide: i64, pending: i64) -> f64 {
        self.exact(t, wpos, generation) - hide as f64 - self.hide_shift as f64 + pending as f64
    }
}

/// A publish of the stream's timeline by its only writer (the core on the
/// renderer route; the holder's is its publish()): `f` writes the fields of
/// the copy it is given, `tl` under its seqlock for the plugin and then
/// `tl_b`, the latch naming the whole one meanwhile (yse_shm.h)
///
/// # Safety
///
/// `st` points to a live, mapped stream page for the whole call, and no
/// other writer publishes to it concurrently
pub unsafe fn publish(st: *mut Stream, f: impl Fn(*mut Timeline)) {
    // SAFETY: the caller's contract: `st` is live and this the only writer
    let latch = unsafe { &(*st).tl_latch };
    let l = latch.load(Ordering::Relaxed);
    latch.store(l.wrapping_add(1), Ordering::Release);
    fence(Ordering::Release);
    // (no repay unless the writer tells one: `render::publish_at`)
    let g = |tl: *mut Timeline| {
        unsafe {
            std::ptr::write_volatile(&mut (*tl).repay_from, 0);
            std::ptr::write_volatile(&mut (*tl).repay_ppb, 0);
            std::ptr::write_volatile(&mut (*tl).repay_left_q32, 0);
        }
        f(tl)
    };
    let tl = unsafe { std::ptr::addr_of_mut!((*st).tl) };
    seq_write(unsafe { &(*tl).seq }, || g(tl));
    latch.store(l.wrapping_add(2), Ordering::Release);
    fence(Ordering::Release);
    g(unsafe { std::ptr::addr_of_mut!((*st).tl_b) });
}

/// the insertions of the latches the consumer has not applied yet
pub fn pending(st: &Stream, applied: u32) -> i64 {
    let ls = st.latch_seq.load(std::sync::atomic::Ordering::Acquire);
    let p = st as *const Stream;
    let mut sum = 0;
    let mut s = applied.wrapping_add(1);
    while ls.wrapping_sub(s) < crate::shm::LATCHES as u32 && (ls.wrapping_sub(s) as i32) >= 0 {
        sum += crate::rd!(p, latch[s as usize % crate::shm::LATCHES].insert);
        s = s.wrapping_add(1);
    }
    sum
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(x0: i64, e: i64, c_e: u64) -> Snapshot {
        Snapshot {
            running: true,
            generation: 1,
            latch_applied: 0,
            x0,
            t0_ns: 1_000_000_000,
            ns_per_frame: 1e9 / 48000.0,
            e,
            c_e,
            e_client: e,
            pub_ns: 0,
            x_end: i64::MAX,
            hide_shift: 0,
        }
    }

    /// A live re-land (engine/reland.rs) moves the end by dH (silence inserted) or the client
    /// frame after it by |dH| (the player's frames dropped), and the shift by dH in the same
    /// publish: the told delay does not move, whichever way, and the next GEN or FLUSH's
    /// timeline (its cut, shift 0, its whole H pending then hidden) tells the absolute H once
    #[test]
    fn a_live_re_land_moves_nothing_the_player_is_told() {
        let t = 1_005_000_000; // X 2240, 160 frames ahead of e
        let before = snap(2000, 2400, 1000);
        let told = before.told(t, 1300, 1, 240, 0);
        let later = Snapshot { e: 2400 + 960, hide_shift: 960, ..before };
        assert_eq!(later.told(t, 1300, 1, 240, 0), told);
        let sooner = Snapshot { c_e: 1000 + 960, hide_shift: -960, ..before };
        assert_eq!(sooner.told(t, 1300, 1, 240, 0), told);
        // the drop taken as the player writes: c_e past wpos for a while, the told delay as before
        assert_eq!(sooner.told(t, 1300, 1, 240, 0), before.exact(t, 1300, 1) - 240.0);
        // a seek: the cut leaves the shift 0; the latch's H (now 1200, the new offset's) is
        // pending until applied, hidden after: exact - H, never exact - H - the shift
        let cut = Snapshot { e: 3000, c_e: 5000, hide_shift: 0, latch_applied: 1, ..before };
        assert_eq!(cut.told(t, 5100, 1, 1200, 1200), cut.exact(t, 5100, 1));
        let landed = Snapshot { e: 3000 + 1200, latch_applied: 2, ..cut };
        assert_eq!(landed.told(t, 5100, 1, 1200, 0), cut.exact(t, 5100, 1));
    }

    /// a writer stopped inside its write of `tl` (the holder preempted
    /// there, at the core's phase): the seqlock read of `tl` finds nothing,
    /// the latch's read finds the timeline before, whole
    #[test]
    fn a_write_stopped_inside_leaves_the_latch_its_last_whole_timeline() {
        let mut st: Box<Stream> = Box::new(unsafe { std::mem::zeroed() });
        let p: *mut Stream = &mut *st;
        let fill = |x0: i64, e: i64, pub_ns: u64| {
            move |tl: *mut Timeline| unsafe {
                std::ptr::write_volatile(&mut (*tl).running, 1);
                std::ptr::write_volatile(&mut (*tl).generation, 3);
                std::ptr::write_volatile(&mut (*tl).x0, x0);
                std::ptr::write_volatile(&mut (*tl).e, e);
                std::ptr::write_volatile(&mut (*tl).pub_ns, pub_ns);
                std::ptr::write_volatile(&mut (*tl).x_end, e);
            }
        };
        unsafe { publish(p, fill(100, 600, 1_000_000)) };
        let whole = Snapshot::read(&st).unwrap();
        assert_eq!((whole.x0, whole.e, whole.pub_ns, whole.generation), (100, 600, 1_000_000, 3));
        // the next publish, stopped half-way through tl: the latch odd, tl's seqlock odd
        let l = st.tl_latch.load(Ordering::Relaxed);
        st.tl_latch.store(l + 1, Ordering::Release);
        let q = st.tl.seq.load(Ordering::Relaxed);
        st.tl.seq.store(q + 1, Ordering::Release);
        unsafe { std::ptr::write_volatile(&mut (*p).tl.x0, 148) };
        assert_eq!(Snapshot::read_seq(&st.tl), None, "the seqlock read of tl alone");
        assert_eq!(Snapshot::read(&st), Some(whole), "the latch: the timeline before, whole");
        // the write ends: the new timeline, from both copies in turn
        unsafe { std::ptr::write_volatile(&mut (*p).tl.e, 648) };
        unsafe { std::ptr::write_volatile(&mut (*p).tl.pub_ns, 2_000_000) };
        st.tl.seq.store(q + 2, Ordering::Release);
        st.tl_latch.store(l + 2, Ordering::Release);
        let new = Snapshot::read(&st).unwrap();
        assert_eq!((new.x0, new.e, new.pub_ns), (148, 648, 2_000_000));
        unsafe { publish(p, fill(196, 696, 3_000_000)) };
        st.tl_latch.store(l + 3, Ordering::Release);
        assert_eq!(Snapshot::read(&st).map(|t| (t.x0, t.e)), Some((196, 696)), "tl_b, written whole by the publish before");
    }

    /// a writer that keeps no latch (tl_latch stays 0): `tl` under its
    /// seqlock, as before the latch
    #[test]
    fn a_writer_without_the_latch_is_read_under_the_seqlock() {
        let mut st: Box<Stream> = Box::new(unsafe { std::mem::zeroed() });
        let p: *mut Stream = &mut *st;
        st.tl.seq.store(1, Ordering::Release);
        unsafe { std::ptr::write_volatile(&mut (*p).tl.x0, 7) };
        assert_eq!(Snapshot::read(&st), None, "inside its write");
        st.tl.seq.store(2, Ordering::Release);
        assert_eq!(Snapshot::read(&st).map(|t| t.x0), Some(7));
    }

    #[test]
    fn committing_client_frames_does_not_move_the_delay() {
        // e and c_e move together when the consumer commits n client frames
        let a = snap(1000, 2000, 900);
        let b = Snapshot { e: 2000 + 480, c_e: 900 + 480, ..a };
        assert_eq!(a.exact(a.t0_ns, 5000, 1), b.exact(a.t0_ns, 5000, 1));
    }

    #[test]
    fn the_delay_falls_with_time_and_rises_with_writes() {
        let a = snap(1000, 2000, 900);
        let t = a.t0_ns + 10_000_000; // 10 ms = 480 frames
        assert!((a.exact(a.t0_ns, 5000, 1) - a.exact(t, 5000, 1) - 480.0).abs() < 1e-6);
        assert_eq!(a.exact(t, 5480, 1) - a.exact(t, 5000, 1), 480.0);
    }

    #[test]
    fn a_pending_insertion_keeps_the_told_delay_where_it_was() {
        // latch with H = 300 frames: before the consumer applies it, pending = 300
        let before = snap(1000, 2000, 900);
        let told0 = before.told(before.t0_ns, 5000, 1, 0, 0);
        let pending = before.told(before.t0_ns, 5000, 1, 300, 300);
        let applied = Snapshot { e: 2300, latch_applied: 1, ..before };
        let told1 = applied.told(before.t0_ns, 5000, 1, 300, 0);
        assert_eq!(told0, pending);
        assert_eq!(told0, told1);
        // and the real delay grew by H: the frame lands H later than told
        assert_eq!(applied.exact(before.t0_ns, 5000, 1) - told1, 300.0);
    }

    #[test]
    fn a_drop_is_continuous_too() {
        let before = snap(1000, 2000, 900);
        let told0 = before.told(before.t0_ns, 5000, 1, 0, 0);
        // H = -200: c_e jumps by 200 when applied
        let applied = Snapshot { c_e: 1100, latch_applied: 1, ..before };
        assert_eq!(told0, applied.told(before.t0_ns, 5000, 1, -200, 0));
        assert_eq!(told0, before.told(before.t0_ns, 5000, 1, -200, -200));
    }

    #[test]
    fn past_the_committed_end_nothing_is_ahead() {
        // the DMA ran dry: the driver point passed e; the next frame plays at once
        let a = snap(1000, 1500, 900);
        let t = a.t0_ns + 1_000_000_000;
        assert_eq!(a.exact(t, 900, 1), 0.0);
    }

    #[test]
    fn a_new_generation_counts_from_zero() {
        let a = snap(1000, 2000, 900); // generation 1 committed up to 900
        assert_eq!(a.exact(a.t0_ns, 100, 2), 1000.0 + 100.0);
    }
}
