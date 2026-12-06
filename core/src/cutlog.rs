// SPDX-License-Identifier: GPL-2.0-or-later
//! The cuts the core asked last, for the DEFECTs a cut left undone says (`engine.rs`: "a landing
//! waited ... for its cut"; `engine/vs.rs`: "the renderer left a cut untaken"). A fixed ring of
//! the last `N` cuts, written at each commit that carries one (a backend's `cut_seq` or a render
//! ring's), each with the instant, where it went, its sequence, `cut_from` against what was
//! written then, and the backend's holder state (`hstate`) at the commit. Nothing allocated or
//! formatted on the tick: the ring is only read (`said`) when one of those DEFECTs is told. One
//! writer, the core's tick thread; the atomics only keep a read in the same thread exact.
//!
//! On the box (12-05) both DEFECTs came together twice, `cut_seq N done N-1` on the renderer's
//! output backend, 2 s each: what asked cut N and when is what this ring says.
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering::Relaxed};

/// Cuts kept: every cut of a few prepares on every backend and ring (a renderer cycle asks 7)
pub const N: usize = 32;

/// Where a cut went: a backend (`where_` its slot's address) or a render ring
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum To {
    Backend,
    Ring,
}

struct Slot {
    t_ns: AtomicU64,
    /// the backend's or the ring header's address: which one, read against the DEFECT's own
    at: AtomicU64,
    from: AtomicU64,
    written: AtomicU64,
    /// sequence, then (backend) its holder state at the commit, then 1 for a ring, 0 a backend
    seq: AtomicU32,
    hstate: AtomicU32,
    ring: AtomicU32,
}

static RING: [Slot; N] = [const { Slot { t_ns: AtomicU64::new(0), at: AtomicU64::new(0), from: AtomicU64::new(0), written: AtomicU64::new(0), seq: AtomicU32::new(0), hstate: AtomicU32::new(0), ring: AtomicU32::new(0) } }; N];
static NEXT: AtomicUsize = AtomicUsize::new(0);

/// A cut asked at `at` (a backend's or a ring header's address): its new sequence, `cut_from`,
/// what had been written there, the backend's holder state (0 for a ring)
pub fn note(to: To, at: *const u8, seq: u32, from: u64, written: u64, hstate: u32) {
    let k = NEXT.fetch_add(1, Relaxed) % N;
    let s = &RING[k];
    s.t_ns.store(crate::shm::now_raw_ns(), Relaxed);
    s.at.store(at as u64, Relaxed);
    s.from.store(from, Relaxed);
    s.written.store(written, Relaxed);
    s.seq.store(seq, Relaxed);
    s.hstate.store(hstate, Relaxed);
    s.ring.store((to == To::Ring) as u32, Relaxed);
}

/// The cuts kept that went to `at`, oldest first, as a DEFECT says them: each "seq S at -T ms
/// (from F, written W[, holder state H])" against `now`; "none kept" if none
pub fn said(at: *const u8, now: u64) -> String {
    let n = NEXT.load(Relaxed);
    let mut out = String::new();
    for k in n.saturating_sub(N)..n {
        let s = &RING[k % N];
        if s.at.load(Relaxed) != at as u64 {
            continue;
        }
        let ago = now.saturating_sub(s.t_ns.load(Relaxed)) as f64 / 1e6;
        if !out.is_empty() {
            out.push_str("; ");
        }
        out.push_str(&format!("seq {} at -{ago:.1} ms (from {}, written {}", s.seq.load(Relaxed), s.from.load(Relaxed), s.written.load(Relaxed)));
        if s.ring.load(Relaxed) == 0 {
            out.push_str(&format!(", holder state {}", s.hstate.load(Relaxed)));
        }
        out.push(')');
    }
    if out.is_empty() { "none kept".into() } else { out }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only the cuts of the place asked about, oldest first, the newest kept
    #[test]
    fn the_cuts_said_are_the_places_own_oldest_first() {
        let (a, b) = (0x7a1000 as *const u8, 0x7a2000 as *const u8);
        for k in 0..(N as u32 + 4) {
            note(To::Backend, if k % 2 == 0 { a } else { b }, k, 10 * k as u64, 10 * k as u64 + 5, 1);
        }
        note(To::Ring, b, 99, 7, 8, 0);
        let now = crate::shm::now_raw_ns();
        let sa = said(a, now);
        let seqs: Vec<u32> = sa.split("; ").map(|r| r.split(' ').nth(1).unwrap().parse().unwrap()).collect();
        assert!(seqs.iter().all(|q| q % 2 == 0) && seqs.windows(2).all(|w| w[0] < w[1]) && seqs.last() == Some(&34), "{sa}");
        assert!(sa.split("; ").all(|r| r.contains("holder state 1") && r.contains("written")), "{sa}");
        let sb = said(b, now);
        assert!(sb.ends_with(")") && sb.contains("seq 99 at") && sb.rsplit("; ").next().unwrap().contains("(from 7, written 8)"), "{sb}");
        assert_eq!(said(0x7a3000 as *const u8, now), "none kept");
    }
}
