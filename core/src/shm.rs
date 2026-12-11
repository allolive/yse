// SPDX-License-Identifier: GPL-2.0-or-later
//! The Rust mirror of `include/yse_shm.h`. `tests/layout.rs` checks every
//! size and offset against the C compiler's.
//!
//! The structs live in memory other processes write, so fields that are not
//! atomics are read and written through [`rd`]/[`wr`] (volatile), after the
//! acquire load that orders them (a seqlock, a sequence counter, `ack_seq`).

use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::ptr;
use std::sync::atomic::{AtomicI64, AtomicU32, AtomicU64, Ordering, fence};

/// 5: the live re-land (yse_shm.h): the timeline's hide_shift, the latch's keep, the
/// backend's hide_shift, the render ring's re-land records. 7: the timeline's repay
pub const PROTO: u32 = 7;
/// the oldest renderer proto taken: a proto-4 renderer renders as before (no live re-land)
pub const PROTO_RENDERER_MIN: u32 = 4;
/// the render ring's first proto with the re-land records
pub const PROTO_RELAND: u32 = 5;
pub const RELANDS: usize = 16;
/// proto 6: the render ring's cut records (yse_shm.h YSE_CUTS)
pub const CUTS: usize = 16;
/// the first proto with the cut records and the renderer's word on its resume
pub const PROTO_CUTS: u32 = 6;
pub const MAX_CH: usize = 8;
pub const LATCHES: usize = 16;
pub const MAX_BACKENDS: usize = 4;
pub const MAX_STREAMS: usize = 4;
pub const UB: usize = 256;
pub const PCM_NAME: usize = 96;
pub const MAX_CTLS: usize = 4;
pub const CTL_NAME: usize = 44;
pub const DELTA_MODES: usize = 16;
/// the core ring per backend in the session, then two pad-pattern halves
pub const YSE_RING_BYTES: u32 = 192000 * 32 * 3 / 2;
pub const YSE_PAD_HALF: u32 = 61440;
/// a cut of the DMA tail keeps this much past the DMA pointer (yse_shm.h YSE_CUT_MARGIN_NS)
pub const CUT_MARGIN_NS: u64 = 1_000_000;

/// How far ahead of the driver point a promise still lies so the holder can cut to it: a holder
/// tick and the cut margin, frames rounded up (yse_shm.h YSE_PROMISE_FRAMES, which the holder
/// pads a carrier to, past its start fill)
pub fn promise_frames(holder_tick_ns: u64, rate: u32) -> u32 {
    ((holder_tick_ns + CUT_MARGIN_NS) * rate as u64).div_ceil(1_000_000_000) as u32
}

pub const STREAM_MAGIC: u32 = 0x3153_5359;
pub const KPAGE_MAGIC: u32 = 0x3147_5059;
pub const SESSION_MAGIC: u32 = 0x5345_5359;

pub mod codec {
    pub const STEREO_PCM: u32 = 0;
    pub const DTS_RAW: u32 = 1;
    pub const DOLBY_DIGITAL: u32 = 2;
    pub const DTS: u32 = 3;
    pub const DD_PLUS: u32 = 4;
    pub const DTS_HD: u32 = 5;
    pub const MULTI_CHANNEL_LPCM: u32 = 6;
    pub const TRUEHD: u32 = 7;
    pub const DTS_HD_MA: u32 = 8;
    pub const HIGH_SR_STEREO_LPCM: u32 = 9;
    pub const UNKNOWN: u32 = 0xffff_ffff;
}

pub mod state {
    pub const SETUP: u32 = 0;
    pub const PREPARED: u32 = 1;
    pub const RUNNING: u32 = 2;
    pub const DRAINING: u32 = 3;
    pub const CLOSED: u32 = 4;
    /// snd_pcm_pause(1): nothing more is taken, what is written is kept
    pub const PAUSED: u32 = 5;
}

pub mod latch {
    pub const GEN: u32 = 1;
    pub const FLUSH: u32 = 2;
    pub const DROP: u32 = 3;
    pub const LAND: u32 = 4;
    /// the timed start: carrier frames ahead of the generation's first client frame
    pub const SPOT: u32 = 5;
}

pub mod owner {
    pub const NONE: u32 = 0;
    pub const CORE: u32 = 1;
    pub const HOLDER: u32 = 2;
}

pub mod sync {
    pub const NONE: u32 = 0;
    pub const STARTING: u32 = 1;
    pub const SETTLED: u32 = 2;
}

pub mod op {
    pub const NONE: u32 = 0;
    pub const OPEN: u32 = 1;
    pub const CLOSE: u32 = 2;
    pub const PROBE: u32 = 3;
    pub const ASSIGN: u32 = 4;
    pub const SETPAD: u32 = 5;
}

pub mod bstate {
    pub const CLOSED: u32 = 0;
    pub const PREPARED: u32 = 1;
    pub const RUNNING: u32 = 2;
    pub const DRAINED: u32 = 3;
    pub const FAILED: u32 = 4;
}

pub mod msg {
    pub const HELLO: u32 = 1;
    pub const CAPS: u32 = 2;
    pub const NOTREADY: u32 = 3;
    pub const ATTACH: u32 = 4;
    pub const ATTACHED: u32 = 5;
    pub const ERROR: u32 = 6;
    pub const CORE_HELLO: u32 = 7;
    pub const SESSION: u32 = 8;
    pub const STREAM: u32 = 9;
    pub const STREAM_GONE: u32 = 10;
    pub const KICK: u32 = 11;
}

/// snd_pcm_format_t values the engine handles
pub mod fmt {
    pub const S16_LE: i32 = 2;
    pub const S24_LE: i32 = 6;
    pub const S32_LE: i32 = 10;
    pub const FLOAT_LE: i32 = 14;
    pub const S24_3LE: i32 = 32;
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Latch {
    pub kind: u32,
    pub generation: u32,
    pub wpos: u64,
    pub hide: i64,
    pub insert: i64,
    /// proto 5: 1 when this latch keeps the H in force (DROP; a LAND in the display mode H
    /// was taken for): the live re-land's shift stays in force across it
    pub keep: u32,
    pub _r: u32,
}

#[repr(C)]
pub struct Timeline {
    pub seq: AtomicU32,
    pub running: u32,
    pub generation: u32,
    pub latch_applied: u32,
    pub x0: i64,
    pub t0_ns: u64,
    pub ns_per_frame_q32: u64,
    pub e: i64,
    pub c_e: u64,
    pub e_client: i64,
    pub pub_ns: u64,
    pub x_end: i64,
    /// proto 5: frames the live re-lands moved the content by since the last landing
    /// (yse_shm.h): the plugin tells exact - hide - hide_shift + pending
    pub hide_shift: i64,
    /// proto 7: a repay under way, past the frames x0 counts it for (yse_shm.h): the plugin
    /// tells the frames written past `repay_from` that much sooner
    pub repay_from: u64,
    pub repay_ppb: i64,
    pub repay_left_q32: u64,
}

#[repr(C)]
pub struct Stream {
    pub magic: u32,
    pub proto: u32,
    pub rate: u32,
    pub channels: u32,
    pub format: i32,
    pub frame_bytes: u32,
    pub ring_frames: u32,
    pub period_frames: u32,
    pub iec: u32,
    pub codec: u32,
    pub aes: [u8; 4],
    pub chmap_n: u32,
    pub chmap: [u32; MAX_CH],
    pub ring_off: u64,
    pub map_len: u64,
    pub client_pid: u32,
    pub _r0: u32,
    pub state: AtomicU32,
    pub generation: AtomicU32,
    pub wpos: AtomicU64,
    pub latch_seq: AtomicU32,
    pub _r1: u32,
    pub latch: [Latch; LATCHES],
    pub owner: AtomicU32,
    pub ack_gen: AtomicU32,
    pub latch_done: AtomicU32,
    pub promise_keep: u32,
    pub rpos: AtomicU64,
    pub hide_next: AtomicI64,
    pub notified: AtomicU64,
    pub tl: Timeline,
    pub pr_seq: AtomicU32,
    pub pr_gen: u32,
    pub pr_wpos: u64,
    pub pr_e: i64,
    pub role: u32,
    /// core-written: why it takes nothing of this stream on purpose (`wait`), 0 while it
    /// takes the stream as it plays (yse_shm.h)
    pub core_waits: AtomicU32,
    /// the timeline's latch (yse_shm.h): odd while `tl` is written, `tl_b`
    /// then the whole copy; even while `tl_b` is
    pub tl_latch: AtomicU32,
    pub _r4: u32,
    pub tl_b: Timeline,
    /// core-written (yse_shm.h): a timed start (SPOT): the stream's next content start told
    /// and placed to play at `spot_at_ns`, asked at `spot_pub_ns`; a seqlock: `spot_seq` 0 while
    /// they change, the request's seq after them with release
    pub spot_seq: AtomicU32,
    pub _r5: u32,
    pub spot_pub_ns: u64,
    pub spot_at_ns: i64,
}

#[repr(C)]
pub struct KPage {
    pub magic: u32,
    pub proto: u32,
    pub seq: AtomicU32,
    pub flush_gen: u32,
    pub generation: u32,
    pub sync_state: u32,
    pub display_mode: u32,
    pub session_active: u32,
    pub aim_ns: i64,
    pub t_vblank_mono_ns: i64,
    pub pts_us: i64,
    pub clock_us: i64,
    pub clock_raw_ns: i64,
    pub clock_speed: f64,
    pub pair_mono_ns: i64,
    pub pair_raw_ns: i64,
    pub err_k_us: i64,
    pub pub_count: u64,
    /// proto 2 (yse_shm.h): the timed start, outside the seqlock; a proto-1
    /// page is 112 bytes and has none
    pub start_seq: AtomicU32,
    pub start_kind: u32,
    pub start_frame: u64,
    /// proto 3: the display's grid (G, raw ns; P, ns, 0 = none)
    pub start_grid_ns: i64,
    pub start_period_ns: i64,
    /// proto 4 (SPOT): the first frame plays this long after at_ns
    pub start_offset_ns: i64,
}

/// the proto-1 page's length: the start fields follow it
pub const KPAGE_PROTO1_LEN: usize = 112;
pub const KPAGE_PROTO_START: u32 = 2;
pub const KPAGE_PROTO_GRID: u32 = 3;
/// the proto-2 page's length: the grid follows it
pub const KPAGE_PROTO2_LEN: usize = 128;
pub const KPAGE_PROTO_OFFSET: u32 = 4;
/// the proto-3 page's length: the first frame's offset follows it
pub const KPAGE_PROTO3_LEN: usize = 144;
pub mod start {
    pub const UNPAUSE: u32 = 1;
    pub const SPOT: u32 = 2;
}
pub const START_MAGIC: u32 = 0x3154_5359;
pub const START_PROTO: u32 = 1;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct StartAnswer {
    pub magic: u32,
    pub proto: u32,
    pub seq: u32,
    pub leadin: u32,
    pub at_ns: i64,
    pub leadin_ms: u32,
    pub leadin_cfg_ms: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Chmap {
    pub n: u32,
    pub pos: [u32; MAX_CH],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Caps {
    pub valid: u32,
    pub formats_n: u32,
    pub formats: [i32; 16],
    pub rates_n: u32,
    pub rates: [u32; 16],
    pub ch_min: u32,
    pub ch_max: u32,
    pub chmaps_n: u32,
    pub _r0: u32,
    pub chmaps: [Chmap; 8],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Probe {
    pub ok: u32,
    pub formats_n: u32,
    pub formats: [i32; 16],
    pub rates_n: u32,
    pub rates: [u32; 16],
    pub ch_min: u32,
    pub ch_max: u32,
    pub chmaps_n: u32,
    pub _r0: u32,
    pub chmaps: [Chmap; 8],
}

#[repr(C)]
pub struct Backend {
    pub req_seq: AtomicU32,
    pub req_op: u32,
    pub pcm: [u8; PCM_NAME],
    pub format: i32,
    pub rate: u32,
    pub channels: u32,
    pub frame_bytes: u32,
    pub period_frames: u32,
    pub buffer_frames: u32,
    pub codec: u32,
    pub iec: u32,
    pub slot_frames: u32,
    pub pause_rep_frames: u32,
    pub start_frames: u32,
    pub low_frames: u32,
    pub stream_slot: u32,
    pub prev_backend: u32,
    pub fifo_frames_cfg: i32,
    pub chmap_n: u32,
    pub chmap: [u32; MAX_CH],
    pub ring_off: u64,
    pub ring_frames: u32,
    pub pad_frames: u32,
    pub pad_off: u64,
    pub ack_seq: AtomicU32,
    pub status: i32,
    pub hstate: AtomicU32,
    pub fifo_frames: u32,
    pub probe: Probe,
    pub core_r: AtomicU64,
    pub cut_done: AtomicU32,
    pub hw_seq: AtomicU32,
    pub pads: AtomicU64,
    pub pad_total: AtomicU64,
    pub hw_appl: AtomicU64,
    pub hw_total: AtomicU64,
    pub hw_ns: AtomicU64,
    pub hw_core_end: AtomicU64,
    pub xruns: AtomicU64,
    pub cseq: AtomicU32,
    pub c_gen: u32,
    pub core_w: u64,
    pub c_e: u64,
    pub latch_applied: u32,
    pub cut_seq: u32,
    pub cut_from: u64,
    pub write_closed: u32,
    pub any_boundary: u32,
    /// proto 5: the timeline's hide_shift for this commit (the holder publishes it)
    pub hide_shift: i64,
    pub ub_w: AtomicU64,
    pub ub: [u64; UB],
    pub ctl_n: u32,
    pub aes_set: u32,
    pub ctl: [Ctl; MAX_CTLS],
    pub aes: [u8; 4],
    pub fifo_live_mframes: AtomicU32,
    /// the soft hold (yse_shm.h): core-written
    pub hold_seq: AtomicU32,
    pub hold_on: u32,
    pub hold_t_ns: u64,
    /// holder-written
    pub hold_done: AtomicU32,
    pub hold_cut_lead: u32,
    pub hold_lead: AtomicI64,
    /// core-written with an off: the timed start's lead-in (core frames)
    pub hold_replay: u64,
    /// holder-written under hw_seq: the pointer's line past hw_total at hw_ns, in thousandths
    pub hw_frac_mframes: AtomicU32,
    /// holder-written with hold_lead: frames past it the release puts before the first held
    /// frame, in thousandths (yse_shm.h)
    pub hold_pad: AtomicI64,
    /// core-written under cseq: a placement, core frame place_from at DMA frame place_at
    /// (yse_shm.h); place_at 0 is none
    pub place_seq: u32,
    pub place_from: u64,
    pub place_at: u64,
}

/// a card control the holder sets before a backend's prepare
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Ctl {
    pub name: [u8; CTL_NAME],
    pub value: u32,
}

impl Default for Ctl {
    fn default() -> Self {
        Ctl { name: [0; CTL_NAME], value: 0 }
    }
}

#[repr(C)]
pub struct StreamSlot {
    pub used: AtomicU32,
    pub id: u32,
    pub owner_req: AtomicU32,
    pub backend: AtomicU32,
    pub closed: AtomicU32,
    pub _r0: u32,
    /// 1 while the stream is on the renderer route: the core publishes its timeline
    pub core_tl: AtomicU32,
    pub _r1: u32,
}

#[repr(C)]
pub struct Session {
    pub magic: u32,
    pub proto: u32,
    pub map_len: u64,
    pub core_beat_ns: AtomicU64,
    pub core_pid: AtomicU32,
    pub core_attached: AtomicU32,
    pub takeovers: AtomicU64,
    pub caps: Caps,
    pub streams: [StreamSlot; MAX_STREAMS],
    pub be: [Backend; MAX_BACKENDS],
    pub card_hdmi: [u8; PCM_NAME],
    pub card_surround71: [u8; PCM_NAME],
    pub soc_family: u32,
    pub card_ready: AtomicU32,
    pub delta_seq: AtomicU32,
    pub _r2: u32,
    pub delta_prev: [DeltaEntry; DELTA_MODES],
    /// what the configured backends offer, as probed (`caps` is what is advertised)
    pub card_caps: Caps,
    /// the real-time ticks' lateness: the holder's and the core's wake lateness and run
    pub holder_late: Lat,
    pub holder_run: Lat,
    pub core_late: Lat,
    pub core_run: Lat,
    /// holder-written defects, per backend: the DMA ran dry under a running stream
    /// (events, frames of silence fill), and frames carried for a gone core
    pub dry_events: [AtomicU64; MAX_BACKENDS],
    pub dry_frames: [AtomicU64; MAX_BACKENDS],
    pub cover_frames: [AtomicU64; MAX_BACKENDS],
    /// holder-written: its worst wake lateness while a core-owned stream plays, since the
    /// core moved `late_play_reset` (a player session's end)
    pub holder_late_play_ns: AtomicU64,
    pub late_play_reset: AtomicU32,
    /// core-written: the renderer route's programme has ended (yse_shm.h)
    pub render_input_ended: AtomicU32,
    /// core-written: its worst wake lateness while a stream plays, back to 0 with
    /// `late_play_reset` (yse_shm.h)
    pub core_late_play_ns: AtomicU64,
    /// holder-written before the session is handed out: its tick, ns (yse_shm.h)
    pub holder_tick_ns: u64,
}

/// `yse_lat_edge_us`: bin k counts the ticks at or under edge k (the last: over the one before)
pub const LAT_EDGE_US: [u32; LAT_BINS] = [250, 500, 1000, 1500, 2000, 2500, 3000, 4000, 5000, 6000, 8000, 10000, 15000, 20000, 50000, u32::MAX];
pub const LAT_BINS: usize = 16;

/// `struct yse_lat`: a tick lateness histogram, its count and worst
#[repr(C)]
pub struct Lat {
    pub n: AtomicU64,
    pub max_ns: AtomicU64,
    pub bin: [AtomicU64; LAT_BINS],
}

impl Lat {
    /// one tick's `ns`, by the only writer
    pub fn add(&self, ns: u64) {
        let us = ns / 1000;
        let k = LAT_EDGE_US.iter().position(|&e| us <= e as u64).unwrap_or(LAT_BINS - 1);
        self.bin[k].fetch_add(1, Ordering::Relaxed);
        if ns > self.max_ns.load(Ordering::Relaxed) {
            self.max_ns.store(ns, Ordering::Relaxed);
        }
        self.n.fetch_add(1, Ordering::Release);
    }

    /// `n max bins`, for a log line or the status: the bins as `edge:count` where counted
    pub fn summary(&self) -> String {
        let mut s = format!("{} ticks, worst {:.3} ms", self.n.load(Ordering::Acquire), self.max_ns.load(Ordering::Relaxed) as f64 / 1e6);
        for (k, b) in self.bin.iter().enumerate() {
            let c = b.load(Ordering::Relaxed);
            if c > 0 {
                if k + 1 == LAT_BINS {
                    s += &format!(", >{} us {c}", LAT_EDGE_US[k - 1]);
                } else {
                    s += &format!(", <={} us {c}", LAT_EDGE_US[k]);
                }
            }
        }
        s
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct DeltaEntry {
    pub mode: u32,
    pub stamp: u32,
    pub delta_ns: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Msg {
    pub kind: u32,
    pub proto: u32,
    pub a: i64,
    pub b: i64,
    pub caps: Caps,
}

impl Msg {
    pub fn new(kind: u32) -> Self {
        Msg { kind, proto: PROTO, a: 0, b: 0, caps: Caps::default() }
    }
}

/// a volatile read of a field another process may write
#[macro_export]
macro_rules! rd {
    ($p:expr, $($f:tt)+) => {
        unsafe { ::std::ptr::read_volatile(::std::ptr::addr_of!((*$p).$($f)+)) }
    };
}

/// a volatile write of a field this process owns
#[macro_export]
macro_rules! wr {
    ($p:expr, $v:expr, $($f:tt)+) => {
        unsafe { ::std::ptr::write_volatile(::std::ptr::addr_of_mut!((*$p).$($f)+), $v) }
    };
}

/// a shared mapping of a file descriptor
pub struct Map {
    pub ptr: *mut u8,
    pub len: usize,
    _fd: Option<OwnedFd>,
}

unsafe impl Send for Map {}

impl Map {
    pub fn new(fd: OwnedFd, writable: bool) -> io::Result<Map> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let len = st.st_size as usize;
        if len == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "empty mapping"));
        }
        let prot = libc::PROT_READ | if writable { libc::PROT_WRITE } else { 0 };
        let p = unsafe { libc::mmap(ptr::null_mut(), len, prot, libc::MAP_SHARED, fd.as_raw_fd(), 0) };
        if p == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Map { ptr: p as *mut u8, len, _fd: Some(fd) })
    }

    pub fn at<T>(&self, off: usize) -> *mut T {
        assert!(off + std::mem::size_of::<T>() <= self.len);
        unsafe { self.ptr.add(off) as *mut T }
    }
}

impl Drop for Map {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.ptr as *mut libc::c_void, self.len) };
    }
}

/// a consistent read under a seqlock: `f` copies, `seq` is the lock word
pub fn seq_read<T>(seq: &AtomicU32, mut f: impl FnMut() -> T) -> Option<T> {
    for _ in 0..64 {
        let s1 = seq.load(Ordering::Acquire);
        if s1 & 1 != 0 {
            std::hint::spin_loop();
            continue;
        }
        let v = f();
        fence(Ordering::Acquire);
        if seq.load(Ordering::Relaxed) == s1 {
            return Some(v);
        }
    }
    None
}

/// a write under a seqlock this process owns
/// (an odd sequence was left by a writer killed inside its commit: taken as
/// this write's opening, so it closes even and readers see it again)
pub fn seq_write(seq: &AtomicU32, f: impl FnOnce()) {
    let s = seq.load(Ordering::Relaxed) | 1;
    seq.store(s, Ordering::Relaxed);
    fence(Ordering::Release);
    f();
    seq.store(s.wrapping_add(1), Ordering::Release);
}

pub fn now_raw_ns() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC_RAW, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

pub fn now_mono_ns() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

/// bytes per sample of a format, as stored in a frame
pub fn sample_bytes(format: i32) -> Option<u32> {
    match format {
        fmt::S16_LE => Some(2),
        fmt::S24_3LE => Some(3),
        fmt::S24_LE | fmt::S32_LE | fmt::FLOAT_LE => Some(4),
        _ => None,
    }
}

pub fn name_bytes(s: &str) -> [u8; PCM_NAME] {
    let mut b = [0u8; PCM_NAME];
    let n = s.len().min(PCM_NAME - 1);
    b[..n].copy_from_slice(&s.as_bytes()[..n]);
    b
}

/// whether a backend's PCM name is `s`, read in place (no String: the tick compares it)
pub fn name_is(b: &[u8; PCM_NAME], s: &str) -> bool {
    let n = b.iter().position(|&c| c == 0).unwrap_or(PCM_NAME);
    &b[..n] == s.as_bytes()
}

pub fn name_str(b: &[u8; PCM_NAME]) -> String {
    let n = b.iter().position(|&c| c == 0).unwrap_or(PCM_NAME);
    String::from_utf8_lossy(&b[..n]).into_owned()
}

// ---- the renderer link (yse_shm.h) ----------------------------------------------

pub const RENDER_SOCK_DEFAULT: &str = "@yse-render";
pub const RENDER_MAGIC: u32 = 0x3152_5259;
pub const RENDERER_FILE_DEFAULT: &str = "/run/yse/renderer";
pub const RENDERER_MAGIC: u32 = 0x3152_5359;
/// the player reads the renderer's file: its own version, not PROTO
pub const RENDERER_PROTO: u32 = 1;

/// `Stream::core_waits`, a bit per wait (yse_shm.h enum yse_core_wait)
pub mod wait {
    /// the renderer's latency measured before the player's content goes on (`render::Hold`)
    pub const RENDER_LATENCY: u32 = 1 << 0;
}

pub mod role {
    pub const PLAYER: u32 = 0;
    pub const RENDER: u32 = 1;
}

pub mod rmsg {
    pub const HELLO: u32 = 1;
    pub const SET: u32 = 2;
    pub const STREAM: u32 = 3;
    pub const GONE: u32 = 4;
    pub const BYE: u32 = 5;
    /// the pause hold on the renderer route (yse_shm.h): slot, id; `vs_offset_ns`
    /// is t_ns there, the clock's stop
    pub const PAUSE: u32 = 6;
    /// t_ns (`vs_offset_ns`) when the held output plays again, shift_ns
    /// (`lead_ns`) that less the stop; flags CUT: ended by a cut
    pub const RESUME: u32 = 7;
    /// proto 4: renderer -> core under the pause hold: `lead_ns` frames more of
    /// the stream released ahead of what the renderer plays (its input made
    /// deeper in place); core -> renderer: the frames granted (0: refused), and
    /// in `vs_offset_ns` the release they take `rel` to
    pub const DEEPEN: u32 = 8;
}

pub mod rflag {
    /// HELLO, SET: the renderer takes PAUSE and RESUME
    pub const PAUSES: u32 = 1;
    /// RESUME: the hold ended by a cut, what was held never plays
    pub const CUT: u32 = 2;
    /// HELLO, SET: the renderer keeps its latency across a cut, PCM or bitstream (`Render::cut_skip`)
    pub const KEEPS: u32 = 4;
    /// HELLO, SET: HDMI plays alongside the renderer, whose output is not the HDMI (yse_shm.h
    /// YSE_RFLAG_BESIDE, engine/beside.rs)
    pub const BESIDE: u32 = 8;
}

/// `Render::cut_skip`: said (the core keeps the renderer's latency across this cut)
pub const CUT_SKIP_SAID: u32 = 0x8000_0000;

/// `Render::session`: said (the core writes it), and the player's session open
pub const SESSION_SAID: u32 = 0x8000_0000;
pub const SESSION_OPEN: u32 = 1;

#[repr(C)]
pub struct Render {
    pub magic: u32,
    pub proto: u32,
    pub rate: u32,
    pub channels: u32,
    pub format: i32,
    pub frame_bytes: u32,
    pub iec: u32,
    pub codec: u32,
    pub ring_frames: u32,
    pub slot: u32,
    pub stream_id: u32,
    /// core-written every tick: what the renderer's output must hold past its driver point at
    /// a write (us): its FIFO, a core and a holder tick and their worst lateness measured; grows only
    pub floor_us: AtomicU32,
    pub ring_off: u64,
    pub map_len: u64,
    pub w: AtomicU64,
    pub rel: AtomicU64,
    pub cut_seq: AtomicU32,
    pub closed: AtomicU32,
    pub cut_to: AtomicU64,
    pub r: AtomicU64,
    pub cut_ack: AtomicU32,
    pub mseq: AtomicU32,
    pub running: u32,
    pub valid: u32,
    pub k: i64,
    pub t_k: u64,
    pub declared_ns: i64,
    /// proto 3: the rate the core asks of the renderer, and what it applies (ppb, positive: faster)
    pub rate_ask_ppb: AtomicI64,
    pub rate_applied_ppb: AtomicI64,
    /// proto 5: the newest re-land record (yse_shm.h), written after the record (release)
    pub reland_seq: AtomicU32,
    /// proto 4 and 5: with each cut, before cut_seq: `CUT_SKIP_SAID` | the frames the release
    /// moved on by since the last cut the renderer took (every cut since in it), for a renderer
    /// keeping its latency across it (yse_shm.h); 0: none kept
    pub cut_skip: AtomicU32,
    pub reland: [Reland; RELANDS],
    /// proto 6: each cut's own record, cut `q` at `q % CUTS` (yse_shm.h)
    pub cut: [CutRec; CUTS],
    /// proto 6, renderer-written, a seqlock (odd while written): its held output went on
    /// `resumed_ns` after the instant the RESUME of instant `resumed_t_ns` asked (+ late)
    pub resumed_seq: AtomicU32,
    /// core-written, every tick: the player's session open and its clock standing (yse_shm.h)
    pub stood: AtomicU32,
    pub resumed_t_ns: i64,
    pub resumed_ns: i64,
    /// core-written, every tick while the player's page is there: `SESSION_SAID` | `SESSION_OPEN`
    /// while the player's session is open, `SESSION_SAID` alone while none is; 0 not said
    /// (no page yet, or an older core) (yse_shm.h)
    pub session: AtomicU32,
}

/// proto 6: a cut's record in the render ring, a seqlock (`seq` 0 while written)
#[repr(C)]
#[derive(Debug, Default)]
pub struct CutRec {
    pub seq: AtomicU32,
    /// `CUT_SKIP_SAID` | the frames the release moved on by at this cut; 0: not kept
    pub skip: u32,
    pub to: u64,
}

/// proto 5: where the feed's offset in force changes in a render ring (yse_shm.h)
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reland {
    pub mark: u64,
    pub count: i64,
    pub vs_offset_ns: i64,
    pub kind: u32,
    pub _r: u32,
}

pub mod reland {
    /// a live re-land: a SET's changed offset, `count` frames inserted or dropped at the mark
    pub const LIVE: u32 = 1;
    /// a landing (a seek, a generation, a LAND into another display mode): from the mark the
    /// content is landed with this offset; `count` what it inserted in the programme (a LAND)
    pub const LANDING: u32 = 2;
    /// the ring's first content: the offset the stream carries onto the renderer route
    pub const START: u32 = 3;
}

#[repr(C)]
pub struct RendererFile {
    pub magic: u32,
    pub proto: u32,
    pub generation: AtomicU32,
    pub codecs: AtomicU32,
    /// moves after the advertised capabilities changed for the renderer
    pub caps_generation: AtomicU32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct RMsg {
    pub kind: u32,
    pub proto: u32,
    pub codecs: u32,
    pub slot: u32,
    pub id: u32,
    /// rflag::*
    pub flags: u32,
    /// HELLO, SET: the Virtual Sound offset; PAUSE, RESUME: t_ns; DEEPEN (answer): rel_to
    pub vs_offset_ns: i64,
    /// HELLO, SET: the lead; RESUME: shift_ns; DEEPEN: frames
    pub lead_ns: i64,
    pub declared_ns: i64,
}

impl RMsg {
    pub fn new(kind: u32) -> RMsg {
        RMsg { kind, proto: PROTO, ..Default::default() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_write_after_a_writer_killed_mid_commit_closes_the_sequence_even() {
        let seq = AtomicU32::new(7); // a dead writer's opening: readers give up on it
        let mut v = 0u64;
        assert_eq!(seq_read(&seq, || v), None);
        seq_write(&seq, || v = 42);
        assert_eq!(seq.load(Ordering::Relaxed) & 1, 0);
        assert_eq!(seq_read(&seq, || v), Some(42));
        // an ordinary write moves by two
        let s0 = seq.load(Ordering::Relaxed);
        seq_write(&seq, || v = 43);
        assert_eq!(seq.load(Ordering::Relaxed), s0 + 2);
    }
}
