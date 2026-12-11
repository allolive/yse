// SPDX-License-Identifier: GPL-2.0-or-later
//! The player page: what Kodi's AML writer publishes, read
//! under its seqlock, and the picture residual δ computed from it.

use std::fs::OpenOptions;
use std::os::fd::OwnedFd;
use std::path::Path;

use crate::shm::{KPAGE_MAGIC, KPAGE_PROTO1_LEN, KPAGE_PROTO2_LEN, KPAGE_PROTO3_LEN, KPAGE_PROTO_GRID, KPAGE_PROTO_OFFSET, KPAGE_PROTO_START, KPage, Map, seq_read};

/// one consistent read of the page
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Sample {
    pub flush_gen: u32,
    pub generation: u32,
    pub sync_state: u32,
    pub display_mode: u32,
    pub session_active: bool,
    /// Kodi's audio delay: logged; Kodi applies it itself (not part of H)
    pub aim_ns: i64,
    pub picture: Picture,
    pub pub_count: u64,
}

/// the picture and clock samples δ is made of
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Picture {
    pub t_vblank_mono_ns: i64,
    pub pts_us: i64,
    pub clock_us: i64,
    pub clock_raw_ns: i64,
    pub clock_speed: f64,
    pub pair_mono_ns: i64,
    pub pair_raw_ns: i64,
}

/// The timed start's request as read (`Page::start`): start_seq, start_kind, start_frame, the
/// grid (G, P) on proto 3, and the first frame's offset (ns, SPOT) on proto 4 (else 0).
pub type StartAsk = (u32, u32, u64, Option<(i64, i64)>, i64);

impl Picture {
    /// δ = t_vblank(frame) − t_due(pts), on CLOCK_MONOTONIC_RAW:
    /// - t_vblank comes on CLOCK_MONOTONIC and is moved with the paired read;
    /// - t_due is when the player clock reaches pts, from the clock sample
    ///   and its speed. None when the page has no usable sample yet.
    pub fn delta_ns(&self) -> Option<f64> {
        if self.clock_raw_ns == 0 || self.t_vblank_mono_ns == 0 || self.clock_speed <= 0.0 {
            return None;
        }
        let t_vblank_raw = (self.t_vblank_mono_ns - self.pair_mono_ns + self.pair_raw_ns) as f64;
        let t_due_raw = self.clock_raw_ns as f64 + (self.pts_us - self.clock_us) as f64 * 1000.0 / self.clock_speed;
        Some(t_vblank_raw - t_due_raw)
    }
}

pub struct Page {
    map: Map,
}

impl Page {
    pub fn open(path: &Path) -> Option<Page> {
        let f = OpenOptions::new().read(true).open(path).ok()?;
        let map = Map::new(OwnedFd::from(f), false).ok()?;
        if map.len < KPAGE_PROTO1_LEN {
            return None;
        }
        let p = Page { map };
        if crate::rd!(p.ptr(), magic) != KPAGE_MAGIC {
            return None;
        }
        Some(p)
    }

    fn ptr(&self) -> *const KPage {
        self.map.at::<KPage>(0)
    }

    /// the timed start's request (proto 2): (start_seq, start_kind,
    /// start_frame, the grid (G, P) on proto 3), start_seq read first with
    /// acquire; None on a proto-1 page
    pub fn start(&self) -> Option<StartAsk> {
        let proto = crate::rd!(self.ptr(), proto);
        if self.map.len < KPAGE_PROTO2_LEN || proto < KPAGE_PROTO_START {
            return None;
        }
        let q = self.ptr();
        let seq = unsafe { (*q).start_seq.load(std::sync::atomic::Ordering::Acquire) };
        let grid = (proto >= KPAGE_PROTO_GRID && self.map.len >= KPAGE_PROTO3_LEN)
            .then(|| (crate::rd!(q, start_grid_ns), crate::rd!(q, start_period_ns)))
            .filter(|g| g.1 > 0);
        let offset = if proto >= KPAGE_PROTO_OFFSET && self.map.len >= std::mem::size_of::<KPage>() { crate::rd!(q, start_offset_ns) } else { 0 };
        Some((seq, crate::rd!(q, start_kind), crate::rd!(q, start_frame), grid, offset))
    }

    pub fn read(&self) -> Option<Sample> {
        let p = self.ptr();
        let seq = unsafe { &(*p).seq };
        seq_read(seq, || Sample {
            flush_gen: crate::rd!(p, flush_gen),
            generation: crate::rd!(p, generation),
            sync_state: crate::rd!(p, sync_state),
            display_mode: crate::rd!(p, display_mode),
            session_active: crate::rd!(p, session_active) != 0,
            aim_ns: crate::rd!(p, aim_ns),
            picture: Picture {
                t_vblank_mono_ns: crate::rd!(p, t_vblank_mono_ns),
                pts_us: crate::rd!(p, pts_us),
                clock_us: crate::rd!(p, clock_us),
                clock_raw_ns: crate::rd!(p, clock_raw_ns),
                clock_speed: crate::rd!(p, clock_speed),
                pair_mono_ns: crate::rd!(p, pair_mono_ns),
                pair_raw_ns: crate::rd!(p, pair_raw_ns),
            },
            pub_count: crate::rd!(p, pub_count),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delta_is_vblank_minus_due_with_the_clocks_paired() {
        // MONOTONIC runs 5 s ahead of RAW here; the clock reads pts 2 ms before it is due
        let p = Picture {
            t_vblank_mono_ns: 105_000_000_000 + 2_000_000 + 12_000_000,
            pts_us: 7_002_000,
            clock_us: 7_000_000,
            clock_raw_ns: 100_000_000_000,
            clock_speed: 1.0,
            pair_mono_ns: 105_000_000_000,
            pair_raw_ns: 100_000_000_000,
        };
        assert!((p.delta_ns().unwrap() - 12_000_000.0).abs() < 1e-3);
    }

    #[test]
    fn the_clock_speed_scales_the_wait_for_pts() {
        let p = Picture {
            t_vblank_mono_ns: 1_004_000_000,
            pts_us: 2_002_000,
            clock_us: 2_000_000,
            clock_raw_ns: 1_000_000_000,
            clock_speed: 0.5, // 2 ms of stream take 4 ms
            pair_mono_ns: 1_000_000_000,
            pair_raw_ns: 1_000_000_000,
        };
        assert!(p.delta_ns().unwrap().abs() < 1e-3);
        assert_eq!(Picture::default().delta_ns(), None);
    }
}
