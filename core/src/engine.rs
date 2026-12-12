// SPDX-License-Identifier: GPL-2.0-or-later
//! The core process: it attaches to the holder's session, routes each plugin
//! stream to a backend route class, runs the pump into that backend's core
//! ring every tick, lands H from the player page, and beats.

use std::collections::HashMap;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::PathBuf;
use std::sync::atomic::Ordering;

use crate::iec;
use crate::landing::{DeltaPrev, Landing, NoTrim, Phase, Settle, Trim};
use crate::render::{RenderOut, Renderer};
use crate::page::{Page, Sample};
use crate::pump::{Input, Output, Pump};
use crate::route::{self, CardPcms, Family, Role, RouteClass, StreamFormat};
use crate::shm::*;
use crate::{rd, wr};

#[derive(Clone, Debug)]
pub struct Config {
    pub holder: String,
    pub family: Family,
    /// --soc was given: the holder's SoC reading is not taken
    pub family_given: bool,
    /// the clock trim through the kernel's audio_sdm_trim (off: --no-trim)
    pub trim: bool,
    pub pcms: CardPcms,
    /// frames the backend FIFO holds, when the card has no "FRDDR FIFO Bytes" control (fakes)
    pub fifo_frames: i32,
    /// the same per role (each DAI has its own FIFO), over fifo_frames
    pub fifo_by_role: Vec<(Role, i32)>,
    pub page: Option<PathBuf>,
    pub vs_offset_ns: i64,
    pub tick_ns: u64,
    pub period_ms: u32,
    pub periods: u32,
    pub verbose: bool,
    /// the wakeup lateness the pipeline target allows for, core and holder.
    /// 4 ms each: under SCHED_FIFO (rtkit) off the box, tick start to tick
    /// start, the suite measured the holder up to 2.7 ms and the core up to
    /// 3 ms late (one 6 ms core tick, at a backend open the core waits on);
    /// at 1 ms each streams ran into silence fill. To be measured on the box.
    pub core_late_ns: u64,
    pub holder_late_ns: u64,
    /// the holder's tick, as its session says it (`attach`): what lands within one is sized
    /// from it (the default: yse-holder's --tick-us default, until attached)
    pub holder_tick_ns: u64,
    /// test only: move every stream to the other role's PCM at random intervals (ms)
    pub switch_every_ms: Option<(u64, u64)>,
    pub seed: u64,
    /// the renderer's socket (Virtual Sound), and the file that tells the player what it decodes
    pub render_sock: Option<String>,
    pub renderer_file: Option<PathBuf>,
    /// where the settled picture delta per display mode is kept across boots (δ_prev, a measured
    /// value, written again whenever it is learned anew); None: the session's memory only
    pub delta_file: Option<PathBuf>,
    /// the timed start: the lead-in a start from a saved spot plays ahead of
    /// it (YSE_LEADIN_MS, told to the player in every answer; an un-pause
    /// replays nothing), and the file the answers go to (None: no timed start)
    pub lead_in_ms: u32,
    pub start_file: Option<PathBuf>,
    /// the timed start of a stream (SPOT): what the player's path from the answer to its
    /// first write may take, on top of where that frame would go now (--spot-margin-ms)
    pub spot_margin_ns: u64,
    /// tests (--test-deepen-untold): a renderer's deepening never said in
    /// the hold, as a grant that would come after the restart
    pub test_deepen_untold: bool,
    /// --trace-reads N: each stream's tick that takes more than N frames of its
    /// plugin ring, each change of its pipeline target and why, and each pad and
    /// xrun its backend's holder counts, logged (0: off, nothing done)
    pub trace_reads: u64,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            holder: "@yse-holder".into(),
            family: Family::G12B,
            family_given: false,
            trim: true,
            pcms: CardPcms::default(),
            fifo_frames: -1,
            fifo_by_role: Vec::new(),
            page: None,
            vs_offset_ns: 0,
            tick_ns: 1_000_000,
            period_ms: 4,
            periods: 4,
            verbose: false,
            core_late_ns: 4_000_000,
            holder_late_ns: 4_000_000,
            holder_tick_ns: 1_000_000,
            switch_every_ms: None,
            seed: 1,
            render_sock: None,
            renderer_file: None,
            delta_file: None,
            lead_in_ms: 500,
            start_file: None,
            spot_margin_ns: 40_000_000,
            test_deepen_untold: false,
            trace_reads: 0,
        }
    }
}

/// the told delay's floor beyond the player's first period (pcm_yse.c)
const FLOOR_MARGIN_NS: u64 = 2_000_000;
/// a landing's second half waiting longer than this for its cut is a defect
/// (a cut is taken within a holder or renderer tick)
const FILL_WAIT_DEFECT_NS: u64 = 2_000_000_000;
/// a stream on a backend nothing is taken of this long, its frames waiting, is said with its
/// state (`Ctx::idle_since`): a second before the plugin's stall bound (2 s and more) fires
const IDLE_SAY_NS: u64 = 1_000_000_000;

/// SIGTERM: the loop ends at its next tick, the log written out (main)
pub static QUIT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// how often the card's channel maps are asked for again while it offers none
const MAP_PROBE_NS: u64 = 2_000_000_000;
/// how often a core that is not verbose reports δ_drv and the landings
const INFO_REPORT_NS: u64 = 10_000_000_000;

macro_rules! log {
    ($($a:tt)*) => { $crate::log::line_args(format_args!("core: {}", format_args!($($a)*))) };
}

// ---- the socket -----------------------------------------------------------

fn connect_seqpacket(path: &str) -> io::Result<OwnedFd> {
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut sa: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    sa.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let b = path.as_bytes();
    let n = b.len().min(sa.sun_path.len() - 1);
    for (i, &c) in b[..n].iter().enumerate() {
        sa.sun_path[i] = c as libc::c_char;
    }
    let mut len = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
    if b.first() == Some(&b'@') {
        sa.sun_path[0] = 0;
        len = (std::mem::size_of::<libc::sa_family_t>() + n) as libc::socklen_t;
    }
    if unsafe { libc::connect(fd.as_raw_fd(), &sa as *const _ as *const libc::sockaddr, len) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

fn send_msg(fd: RawFd, m: &Msg) -> io::Result<()> {
    let n = unsafe { libc::send(fd, m as *const Msg as *const libc::c_void, std::mem::size_of::<Msg>(), libc::MSG_NOSIGNAL) };
    if n != std::mem::size_of::<Msg>() as isize {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// one message and its fds; Ok(None) when nothing is waiting
fn recv_msg(fd: RawFd, wait_ms: i32) -> io::Result<Option<(Msg, Vec<OwnedFd>)>> {
    let mut p = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    let r = unsafe { libc::poll(&mut p, 1, wait_ms) };
    if r < 0 {
        return Err(io::Error::last_os_error());
    }
    if r == 0 {
        return Ok(None);
    }
    let mut m = Msg::new(0);
    let mut iov = libc::iovec { iov_base: &mut m as *mut Msg as *mut libc::c_void, iov_len: std::mem::size_of::<Msg>() };
    let mut cbuf = [0u64; 8];
    let mut h: libc::msghdr = unsafe { std::mem::zeroed() };
    h.msg_iov = &mut iov;
    h.msg_iovlen = 1;
    h.msg_control = cbuf.as_mut_ptr() as *mut libc::c_void;
    h.msg_controllen = std::mem::size_of_val(&cbuf) as _;
    let n = unsafe { libc::recvmsg(fd, &mut h, libc::MSG_CMSG_CLOEXEC | libc::MSG_DONTWAIT) };
    if n == 0 {
        return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "holder closed"));
    }
    if n < 0 {
        let e = io::Error::last_os_error();
        return if e.kind() == io::ErrorKind::WouldBlock { Ok(None) } else { Err(e) };
    }
    let mut fds = Vec::new();
    unsafe {
        let mut c = libc::CMSG_FIRSTHDR(&h);
        while !c.is_null() {
            if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                let k = ((*c).cmsg_len as usize - libc::CMSG_LEN(0) as usize) / std::mem::size_of::<RawFd>();
                let d = libc::CMSG_DATA(c) as *const RawFd;
                for i in 0..k {
                    fds.push(OwnedFd::from_raw_fd(std::ptr::read_unaligned(d.add(i))));
                }
            }
            c = libc::CMSG_NXTHDR(&h, c);
        }
    }
    if n as usize != std::mem::size_of::<Msg>() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "short message"));
    }
    Ok(Some((m, fds)))
}

// ---- the plugin stream as the pump's input ----------------------------------

struct StreamIn {
    /// the stream's backend already plays (a carrier): frames written before
    /// snd_pcm_start go in at once, so no carrier pad lands between the
    /// player's first delay and its first frame (the plugin zeroes wpos before
    /// a generation, so these are never an old generation's)
    carrier_running: bool,
    st: *mut Stream,
    ring: *const u8,
    ring_frames: u64,
    fb: usize,
}

impl Input for StreamIn {
    fn frame_bytes(&self) -> usize {
        self.fb
    }
    fn wpos(&self) -> u64 {
        unsafe { (*self.st).wpos.load(Ordering::Acquire) }
    }
    fn state(&self) -> u32 {
        let s = unsafe { (*self.st).state.load(Ordering::Acquire) };
        if s == state::PREPARED && self.carrier_running { state::RUNNING } else { s }
    }
    fn latch_seq(&self) -> u32 {
        unsafe { (*self.st).latch_seq.load(Ordering::Acquire) }
    }
    fn latch(&self, seq: u32) -> Latch {
        rd!(self.st, latch[seq as usize % LATCHES])
    }
    fn read(&self, at: u64, frames: usize, dst: &mut [u8]) {
        let mut done = 0usize;
        while done < frames {
            let pos = (at + done as u64) % self.ring_frames;
            let k = (frames - done).min((self.ring_frames - pos) as usize);
            unsafe {
                std::ptr::copy_nonoverlapping(self.ring.add(pos as usize * self.fb), dst.as_mut_ptr().add(done * self.fb), k * self.fb);
            }
            done += k;
        }
    }
}

// ---- a backend's core ring as the pump's output ------------------------------

struct BeOut {
    be: *mut Backend,
    ring: *mut u8,
    ring_frames: u64,
    fb: usize,
    core_w: u64,
    rate: u32,
    /// the last consistent (pointer, instant) the holder published
    hw_last: std::cell::Cell<(u64, u64)>,
    /// the writer's frames in another channel layout than the backend's (a stream handed over
    /// from its HDMI copy at Virtual Sound Off, engine/beside.rs): each frame put in the
    /// backend's as it is written
    perm: Option<Box<Perm>>,
}

/// A frame of the writer's in the backend's channels: for each backend channel the writer's
/// that goes there (None: silence)
pub(crate) struct Perm {
    pub from: Vec<Option<usize>>,
    pub fb_in: usize,
    pub sb: usize,
    pub buf: Vec<u8>,
}

impl BeOut {
    fn new(sess: *mut u8, be: *mut Backend, fb: usize) -> BeOut {
        let ring_off = rd!(be, ring_off) as usize;
        let ring_frames = rd!(be, ring_frames) as u64;
        BeOut { be, ring: unsafe { sess.add(ring_off) }, ring_frames, fb, core_w: rd!(be, core_w), rate: rd!(be, rate), hw_last: std::cell::Cell::new((0, 0)), perm: None }
    }
}

/// a backend's pointer and its instant (RAW ns, 0 while stopped), read under
/// their seqlock; bounded, (0, 0) if the holder is mid-write throughout
pub(crate) fn hw_pair(be: *mut Backend) -> (u64, u64) {
    let be = unsafe { &*be };
    for _ in 0..64 {
        let q = be.hw_seq.load(Ordering::Acquire);
        let hw = be.hw_total.load(Ordering::Acquire);
        let ns = be.hw_ns.load(Ordering::Acquire);
        if q & 1 == 0 && be.hw_seq.load(Ordering::Acquire) == q {
            return (hw, ns);
        }
        std::hint::spin_loop();
    }
    (0, 0)
}

/// a backend's pointer at its instant as the holder's driver line puts it, to a fraction of a
/// frame (the integer pointer and its line's fraction past it), and that instant: 0 while
/// stopped (hw_pair's)
pub(crate) fn hw_line(be: *mut Backend) -> (f64, u64) {
    let be = unsafe { &*be };
    for _ in 0..64 {
        let q = be.hw_seq.load(Ordering::Acquire);
        let hw = be.hw_total.load(Ordering::Acquire);
        let ns = be.hw_ns.load(Ordering::Acquire);
        let m = be.hw_frac_mframes.load(Ordering::Acquire);
        if q & 1 == 0 && be.hw_seq.load(Ordering::Acquire) == q {
            return (hw as f64 + m as f64 / 1000.0, ns);
        }
        std::hint::spin_loop();
    }
    (0.0, 0)
}

/// a backend's last placement while the holder has not taken its frame yet (`r`, its core
/// read position, at or before it): (the core frame placed, the DMA frame it goes at). The
/// fields are the core's own (written under cseq by this thread)
pub(crate) fn placement(be: *mut Backend, r: u64) -> Option<(u64, u64)> {
    let (from, at) = (rd!(be, place_from), rd!(be, place_at));
    (at != 0 && r <= from).then_some((from, at))
}

/// a backend's core read position and the DMA position after its last core frame, the pair
/// the holder publishes under hw_seq (`pub_core_pos`); None if it is mid-write throughout
pub(crate) fn core_pos(be: *mut Backend) -> Option<(u64, u64)> {
    let be = unsafe { &*be };
    for _ in 0..64 {
        let q = be.hw_seq.load(Ordering::Acquire);
        let r = be.core_r.load(Ordering::Acquire);
        let end = be.hw_core_end.load(Ordering::Acquire);
        if q & 1 == 0 && be.hw_seq.load(Ordering::Acquire) == q {
            return Some((r, end));
        }
        std::hint::spin_loop();
    }
    None
}

impl Output for BeOut {
    /// the engine's whole pipeline: the core ring and the core frames the
    /// holder put in the DMA buffer that have not played
    fn fill(&self) -> u64 {
        let be = unsafe { &*self.be };
        let ring = self.core_w - be.core_r.load(Ordering::Acquire);
        // the pointer as of now: the holder's last read moved on at the rate
        // (up to a tick and its lateness old, as much as the target itself)
        // bounded as every seqlock read here: a holder killed between its two
        // increments leaves the sequence odd, and an unbounded spin at
        // SCHED_FIFO would hold a CPU and stop the beat; the last consistent
        // pair stands in (older: the fill reads high, the core writes less,
        // the holder pads)
        let mut got = None;
        for _ in 0..64 {
            let q = be.hw_seq.load(Ordering::Acquire);
            let hw = be.hw_total.load(Ordering::Acquire);
            let ns = be.hw_ns.load(Ordering::Acquire);
            if q & 1 == 0 && be.hw_seq.load(Ordering::Acquire) == q {
                got = Some((hw, ns));
                break;
            }
            std::hint::spin_loop();
        }
        let (hw, ns) = match got {
            Some(p) => {
                self.hw_last.set(p);
                p
            }
            None => self.hw_last.get(),
        };
        // the core's frames only: pads past them are cut when its next frames
        // go in, or were told (and then are in the delay, not the pipeline)
        let appl = be.hw_core_end.load(Ordering::Acquire);
        let moved = if ns != 0 { (now_raw_ns().saturating_sub(ns) as u128 * self.rate as u128 / 1_000_000_000) as u64 } else { 0 };
        // a placement the holder has not taken yet: the frames from it end where it put them
        if let Some((from, at)) = placement(self.be, be.core_r.load(Ordering::Acquire))
            && self.core_w >= from
        {
            return (at + (self.core_w - from)).saturating_sub(hw + moved);
        }
        let dma = appl.saturating_sub(hw + moved);
        ring + dma
    }
    fn room(&self) -> u64 {
        self.ring_frames.saturating_sub(self.core_w - unsafe { (*self.be).core_r.load(Ordering::Acquire) })
    }
    fn written(&self) -> u64 {
        self.core_w
    }
    fn write(&mut self, b: &[u8]) {
        if let Some(mut p) = self.perm.take() {
            let n = b.len() / p.fb_in;
            let mut buf = std::mem::take(&mut p.buf);
            buf.clear();
            buf.resize(n * self.fb, 0);
            for k in 0..n {
                beside::remap(&b[k * p.fb_in..(k + 1) * p.fb_in], &mut buf[k * self.fb..(k + 1) * self.fb], &p.from, p.sb);
            }
            self.write_frames(&buf);
            p.buf = buf;
            self.perm = Some(p);
            return;
        }
        self.write_frames(b);
    }
    fn commit(&mut self, c_e: u64, generation: u32, applied: u32, cut_from: Option<u64>, hide_shift: i64) {
        self.commit_frames(c_e, generation, applied, cut_from, hide_shift, None);
    }
}

impl BeOut {
    /// frames already in the backend's layout
    fn write_frames(&mut self, b: &[u8]) {
        let frames = (b.len() / self.fb) as u64;
        let be = unsafe { &*self.be };
        let w = be.ub_w.load(Ordering::Relaxed);
        wr!(self.be, self.core_w, ub[w as usize % UB]);
        be.ub_w.store(w + 1, Ordering::Release);
        let mut done = 0u64;
        while done < frames {
            let pos = (self.core_w + done) % self.ring_frames;
            let k = (frames - done).min(self.ring_frames - pos);
            unsafe {
                std::ptr::copy_nonoverlapping(
                    b.as_ptr().add(done as usize * self.fb),
                    self.ring.add(pos as usize * self.fb),
                    k as usize * self.fb,
                );
            }
            done += k;
        }
        self.core_w += frames;
    }
    /// a commit that places: the core frame written next goes at DMA frame `at` (yse_shm.h
    /// place_at), whatever the holder adds before it sees this commit; with a cut, what the
    /// backend holds past its driver point goes first
    /// The holder's start fill of this backend to `start` (the lead's, `Engine::start_frames`):
    /// at once when it does not rise or the backend does not play yet, else once the frames
    /// committed reach it. The holder pads a backend up to its start fill when its core ring is
    /// empty: a carrier (an HDMI copy's backend) on any tick, a bitstream's below its low water
    /// (pause bursts, kept under a running stream). Raised before the frames over it are
    /// committed (a late tick's `relead` at the top of the tick, the holder's tick before the
    /// tick's write), the pads went up to the new fill: silence or pause bursts in the
    /// programme past the stall's own, everything after them that much later. Stored after the
    /// commit, with release: the holder reads it before the commits (acquire, yse_holder.c
    /// be_service), so a start fill it sees raised comes with the frames over it. Some(the fill
    /// it was) when it moved
    pub(crate) fn follow_start(&self, start: u32) -> Option<u32> {
        let be = self.be;
        let now = rd!(be, start_frames);
        if now == start || (start > now && hw_line(be).1 != 0 && crate::pump::Output::fill(self) < start as u64) {
            return None;
        }
        // SAFETY: the backend's slot is mapped for the engine's life; an aligned u32 the core alone writes
        unsafe { std::sync::atomic::AtomicU32::from_ptr(std::ptr::addr_of_mut!((*be).start_frames)) }.store(start, Ordering::Release);
        Some(now)
    }
    pub(crate) fn commit_placed(&mut self, c_e: u64, generation: u32, cut: bool, at: u64) {
        let w = self.core_w;
        self.commit_frames(c_e, generation, 0, cut.then_some(w), 0, Some((w, at)));
    }
    fn commit_frames(&mut self, c_e: u64, generation: u32, applied: u32, cut_from: Option<u64>, hide_shift: i64, place: Option<(u64, u64)>) {
        let be = self.be;
        let w = self.core_w;
        seq_write(unsafe { &(*be).cseq }, || {
            if let Some((from, at)) = place {
                wr!(be, from, place_from);
                wr!(be, at.max(1), place_at);
                let q = rd!(be, place_seq).wrapping_add(1);
                wr!(be, q, place_seq);
            }
            wr!(be, w, core_w);
            fault_die_in_commit();
            wr!(be, c_e, c_e);
            wr!(be, generation, c_gen);
            wr!(be, applied, latch_applied);
            wr!(be, hide_shift, hide_shift);
            if let Some(f) = cut_from {
                wr!(be, f, cut_from);
                let next = rd!(be, cut_seq).wrapping_add(1);
                wr!(be, next, cut_seq);
                // kept for the DEFECT a cut left undone says (`cutlog`)
                crate::cutlog::note(crate::cutlog::To::Backend, be as *const u8, next, f, w, unsafe { (*be).hstate.load(Ordering::Acquire) });
            }
        });
    }
}

/// YSE_CORE_RELEASE_TRACE: every release of a renderer ring (the tick's instant, `rel`,
/// what the player has written into the core ring, what the renderer has read). Off unless
/// set; handed to a writer thread as `notify_trace` does (never a file write in the tick)
pub(crate) fn release_trace(now: u64, rel: u64, w: u64, r: u64) {
    if let Some(tx) = release_trace_q() {
        let _ = tx.try_send((now, rel, w, r));
    }
}

/// `release_trace`'s writer, made once (`read_test_hooks`, before the first tick)
fn release_trace_q() -> &'static Option<std::sync::mpsc::SyncSender<(u64, u64, u64, u64)>> {
    use std::io::Write;
    type Tx = std::sync::mpsc::SyncSender<(u64, u64, u64, u64)>;
    static Q: std::sync::OnceLock<Option<Tx>> = std::sync::OnceLock::new();
    Q.get_or_init(|| {
        let path = std::env::var_os("YSE_CORE_RELEASE_TRACE")?;
        let mut f = std::io::BufWriter::new(std::fs::OpenOptions::new().create(true).append(true).open(path).ok()?);
        let (tx, rx) = std::sync::mpsc::sync_channel::<(u64, u64, u64, u64)>(1 << 16);
        std::thread::Builder::new()
            .name("yse-trace".into())
            .spawn(move || {
                while let Ok((t, rel, w, r)) = rx.recv() {
                    let _ = writeln!(f, "rel {t} {rel} w {w} r {r}");
                    if rx.try_recv().is_err() {
                        let _ = f.flush();
                    }
                }
            })
            .ok()?;
        Some(tx)
    })
}

/// YSE_CORE_NOTIFY_TRACE: every wakeup the core gives a writer (stream slot,
/// instant before the write, rpos). Off unless set. The tick only hands the
/// line to a writer thread (a bounded queue, never waiting, a full queue
/// drops the line): a file write in the real-time tick ran it 26 ms on the box
fn notify_trace(slot: usize, r: u64, t: u64) {
    if let Some(tx) = notify_trace_q() {
        let _ = tx.try_send((slot, r, t));
    }
}

/// `notify_trace`'s writer, made once (`read_test_hooks`, before the first tick)
fn notify_trace_q() -> &'static Option<std::sync::mpsc::SyncSender<(usize, u64, u64)>> {
    use std::io::Write;
    static Q: std::sync::OnceLock<Option<std::sync::mpsc::SyncSender<(usize, u64, u64)>>> = std::sync::OnceLock::new();
    Q.get_or_init(|| {
        let path = std::env::var_os("YSE_CORE_NOTIFY_TRACE")?;
        let mut f = std::io::BufWriter::new(std::fs::OpenOptions::new().create(true).append(true).open(path).ok()?);
        let (tx, rx) = std::sync::mpsc::sync_channel::<(usize, u64, u64)>(1 << 16);
        std::thread::Builder::new()
            .name("yse-trace".into())
            .spawn(move || {
                while let Ok((s, r, t)) = rx.recv() {
                    let _ = writeln!(f, "n {t} r {r} s {s}");
                    if rx.try_recv().is_err() {
                        let _ = f.flush();
                    }
                }
            })
            .ok()?;
        Some(tx)
    })
}

/// YSE_CORE_MAP_TRACE: every renderer mapping the core reads, the first time it reads it (the
/// mapping's sequence, the stream slot, the raw instant of the read). Off unless set; handed to
/// a writer thread as `release_trace` does. capture_paced tells by it when the core read the
/// renderer's first mapping made after a run dry
pub(crate) fn map_trace_on() -> bool {
    map_trace_q().is_some()
}

pub(crate) fn map_trace(slot: u32, seq: u32, t: u64) {
    if let Some(tx) = map_trace_q() {
        let _ = tx.try_send((slot, seq, t));
    }
}

/// `map_trace`'s writer, made once (`read_test_hooks`, before the first tick)
fn map_trace_q() -> &'static Option<std::sync::mpsc::SyncSender<(u32, u32, u64)>> {
    use std::io::Write;
    type Tx = std::sync::mpsc::SyncSender<(u32, u32, u64)>;
    static Q: std::sync::OnceLock<Option<Tx>> = std::sync::OnceLock::new();
    Q.get_or_init(|| {
        let path = std::env::var_os("YSE_CORE_MAP_TRACE")?;
        let mut f = std::io::BufWriter::new(std::fs::OpenOptions::new().create(true).append(true).open(path).ok()?);
        let (tx, rx) = std::sync::mpsc::sync_channel::<(u32, u32, u64)>(1 << 16);
        std::thread::Builder::new()
            .name("yse-trace".into())
            .spawn(move || {
                while let Ok((s, q, t)) = rx.recv() {
                    let _ = writeln!(f, "map {q} read at {t} slot {s}");
                    if rx.try_recv().is_err() {
                        let _ = f.flush();
                    }
                }
            })
            .ok()?;
        Some(tx)
    })
}

/// The test hooks' environment (YSE_CORE_FAULT, YSE_CORE_SWITCH, the trace files), read once
/// before the first tick (main): unset, a hook costs a load; no environment read, allocation,
/// file open or thread made in a tick. Never read (unit tests), every hook is off
static HOOKS: std::sync::OnceLock<(Option<String>, Vec<String>)> = std::sync::OnceLock::new();

pub fn read_test_hooks() {
    HOOKS.get_or_init(|| (std::env::var("YSE_CORE_FAULT").ok(), std::env::var("YSE_CORE_SWITCH").map(|v| v.split(',').map(String::from).collect()).unwrap_or_default()));
    let _ = (release_trace_q(), notify_trace_q(), map_trace_q());
}

/// YSE_CORE_FAULT as read at the start (`read_test_hooks`)
pub(crate) fn core_fault() -> Option<&'static str> {
    HOOKS.get().and_then(|h| h.0.as_deref())
}

/// the holder acts on a soft-hold request in this wakeup (YSE_MSG_KICK);
/// lost, it acts at its next tick
fn kick(fd: RawFd) {
    // never waits: a holder that is not reading (stalled) gets it at its tick
    let m = Msg::new(msg::KICK);
    unsafe { libc::send(fd, &m as *const Msg as *const libc::c_void, std::mem::size_of::<Msg>(), libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT) };
}

/// a soft-hold request to the holder (yse_shm.h): its fields, then the sequence
fn post_hold(be: *mut Backend, on: bool, t_ns: u64, cut_lead: u32) {
    post_hold_replay(be, on, t_ns, cut_lead, 0);
}

/// a release that plays `replay` core frames before the first held frame
/// again (the timed start's lead-in)
fn post_hold_replay(be: *mut Backend, on: bool, t_ns: u64, cut_lead: u32, replay: u64) {
    wr!(be, on as u32, hold_on);
    if on {
        wr!(be, cut_lead, hold_cut_lead);
    } else {
        wr!(be, replay, hold_replay);
    }
    wr!(be, t_ns, hold_t_ns);
    let b = unsafe { &*be };
    b.hold_seq.store(b.hold_seq.load(Ordering::Relaxed).wrapping_add(1), Ordering::Release);
}

/// where the lead-in starts: `want` frames before `first` at least, never
/// before `lo` (the history since the last cut, still in the core ring; a
/// shorter history gives a shorter lead-in). On a bitstream at a unit start
/// the core wrote (its data bursts whole), on TrueHD one whose MAT frame
/// opens with a major sync (the receiver's decoder starts there): the last
/// such at or before `want` back, else the first after `lo`; none: `first`
/// What the reaper thread drops, unmapping it off the tick (held only to be dropped there)
/// Unboxed on purpose: a Box would be allocated on the tick to send it
#[allow(dead_code, clippy::large_enum_variant)]
pub(crate) enum Reaped {
    Render(RenderOut),
    Map(Map),
}

// ---- fault injection (tests) ----------------------------------------------------

/// YSE_CORE_FAULT, off-box reproductions of two failures (tests/takeover.rs):
/// - die-in-commit:N: the core exits inside its N-th backend commit, its
///   sequence left odd;
/// - stall-in-commit:N:MS: it sleeps MS inside its N-th commit, as a core
///   preempted there
fn fault_die_in_commit() {
    static AT: std::sync::OnceLock<(u64, u64, bool)> = std::sync::OnceLock::new();
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let (at, ms, die) = *AT.get_or_init(|| {
        let v = core_fault().unwrap_or("");
        if let Some(n) = v.strip_prefix("die-in-commit:") {
            return (n.parse().unwrap_or(0), 0, true);
        }
        if let Some((n, ms)) = v.strip_prefix("stall-in-commit:").and_then(|r| r.split_once(':')) {
            return (n.parse().unwrap_or(0), ms.parse().unwrap_or(0), false);
        }
        (0, 0, false)
    });
    if at != 0 && N.fetch_add(1, Ordering::Relaxed) + 1 == at {
        if die {
            unsafe { libc::_exit(3) };
        }
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
}

/// YSE_CORE_FAULT=relead-slow (the rig): the tick that grows the lead (`relead`) sleeps
/// `RELEAD_SLOW_TICKS` holder ticks after it, before its work: the holder ticks between the lead
/// grown and the frames that tick writes, as it does when the tick's work after it outlasts the
/// holder's next tick (a loaded host)
fn fault_relead_slow() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| core_fault() == Some("relead-slow"))
}
/// (longer than a bitstream backend's padding period, its start fill less its low water, 5
/// holder ticks here: a pad comes inside it whatever its phase)
const RELEAD_SLOW_TICKS: u64 = 6;

/// YSE_CORE_FAULT=drop-after-close (tests): a stream's DROP latch (its PCM's drop, as its close
/// drops) held while its backend is open, applied once the holder has closed it. The order the
/// rig and the box met by chance (12-05, 12-06: a renderer's output closed with no player
/// session, its DROP applied in the tick that saw its slot let go, the backend's CLOSE posted in
/// that tick and taken by the holder before its service): the cut asked of a backend the holder
/// has closed, every time
fn fault_drop_after_close() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| core_fault() == Some("drop-after-close"))
}

/// YSE_CORE_FAULT=late-restart:MS (tests): the core's tick that releases a pause hold (the player's
/// clock restart seen, or a timed un-pause answered) runs MS late from there (preempted after it
/// read the clock), as the rig's under load 12-07: a tick 4.157 ms late at a restart, the release
/// taking effect 4.56 ms later than asked
pub(crate) fn fault_late_restart_ns() -> u64 {
    static NS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *NS.get_or_init(|| {
        core_fault().and_then(|v| v.strip_prefix("late-restart:").and_then(|ms| ms.parse::<u64>().ok())).map_or(0, |ms| ms * 1_000_000)
    })
}

/// YSE_CORE_SWITCH=claim,ack,data (tests): a route change posted at a
/// defined point of each stream's life, once: in the tick its pump starts
/// (before its generation is acknowledged), the tick its generation is
/// acknowledged, the first tick its pump took client frames
fn test_switch_at(point: &str) -> bool {
    HOOKS.get().is_some_and(|h| h.1.iter().any(|x| x == point))
}

fn test_switch_at_claim() -> bool {
    test_switch_at("claim")
}

// ---- requests -----------------------------------------------------------------

/// a request posted to the holder and not answered yet
#[derive(Clone, Copy)]
struct Posted {
    op: u32,
    seq: u32,
    t0: u64,
    warned: bool,
}

// ---- streams ------------------------------------------------------------------

struct Ctx {
    slot: usize,
    id: u32,
    /// the plugin's stream page; at the stream's end handed to the reaper (unmapped off the tick)
    _map: Option<Map>,
    st: *mut Stream,
    ring: *const u8,
    evfd: OwnedFd,
    pump: Option<Pump>,
    out: Option<BeOut>,
    claim_asked: bool,
    landing: Landing,
    next_switch_ns: u64,
    /// when the holder was seen done with the cut of a pending fill
    cut_seen_ns: u64,
    /// the latch the landing last saw applied
    last_applied: u32,
    /// a placement posted to the holder: (backend, the slot's backend when it was posted)
    placing: Option<(usize, u32)>,
    /// a route change posted: (new backend, the old one)
    switching: Option<(usize, usize)>,
    /// no new placement before this (a failed one is not retried every tick)
    retry_ns: u64,
    /// a takeback waiting for a consistent read of where the holder left the stream
    start_wait_ns: u64,
    start_wait_said: bool,
    /// the test switch points already taken for this stream (YSE_CORE_SWITCH)
    test_switched: u8,
    /// the renderer route (Virtual Sound): the render ring in place of a backend
    rout: Option<RenderOut>,
    /// enum yse_stream_role: a player's stream or the renderer's own output
    role: u32,
    /// when the core took the stream (RAW): a clock stop before it is not this stream's
    born_ns: u64,
    /// `clock_stops` at this stream's last landing: a LAND with none since is no speed change
    stops_at_land: u64,
    /// the soft hold in force (the page's clock stopped while this stream played)
    soft: Option<Soft>,
    /// the clock stop the last soft hold was for: one hold per stop
    soft_stop: u64,
    /// a paced hold (soft, pause, stood) that overflowed with the player's content: the
    /// pipeline keeps the fill it ended at, so the player's pointer goes on at the real-time
    /// rate, until the next cut
    keep_fill: crate::pump::KeepFill,
    /// the engine's history (the timed start's lead-in): core frames from
    /// here on are this stream's content since its last cut
    hist_from: u64,
    hist_cuts: u64,
    /// the timed start's answer this stream made in its service
    start_answer: Option<crate::shm::StartAnswer>,
    /// the renderer's own output soft-held for the renderer route's pause
    /// hold: begun and released by it (engine/vshold.rs), never by itself
    vs_soft: bool,
    /// since when a landing's second half has waited for its cut (0: none)
    fill_wait_ns: u64,
    /// --trace-reads: what the last traced tick saw
    trace: ReadTrace,
    /// the renderer's own output let go of its backend after its renderer left
    /// (`let_render_out_go`): what it writes is read and not played
    left: bool,
    /// Virtual Sound On, make before break: the render ring while the player plays direct
    pre: Option<mbb::Pre>,
    /// the renderer's own output taken at a direct backend's clock until the splice
    shadow: Option<mbb::Shadow>,
    /// the renderer's output came in another format: this stream switches as before
    no_mbb: bool,
    /// a SET changed the Virtual Sound offset while this stream was on the renderer route:
    /// it re-lands live (engine/reland.rs) at the first tick it can
    reland_want: bool,
    /// `fault_drop_after_close`: when its DROP was first held (0: none)
    drop_held_ns: u64,
    /// on a backend: since when nothing was taken of it with its frames waiting (0: taken),
    /// and whether that was said (`idle_say`)
    idle_since: u64,
    idle_said: bool,
    /// Virtual Sound Off wanted for this stream on the renderer route and not done: since when
    /// (`off_since`), whether that was said (`engine/vs.rs` `off_refused`)
    off_since: u64,
    off_said: bool,
    /// on the renderer route with HDMI alongside it: the stream's copy on the card (engine/beside.rs)
    beside: Option<beside::Beside>,
}

/// --trace-reads: the target, its backend's pad and xrun counts at a stream's last tick
#[derive(Clone, Copy, Debug, Default)]
struct ReadTrace {
    target: u64,
    be: u64,
    pads: u64,
    pad_total: u64,
    xruns: u64,
}

/// CLOCK_REALTIME as local HH:MM:SS.mmm, as the renderer's log stamps its lines
fn wall_ms() -> String {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::clock_gettime(libc::CLOCK_REALTIME, &mut ts);
        libc::localtime_r(&ts.tv_sec, &mut tm);
    }
    format!("{:02}:{:02}:{:02}.{:03}", tm.tm_hour, tm.tm_min, tm.tm_sec, ts.tv_nsec / 1_000_000)
}

/// a soft hold (yse_shm.h): the player's clock stopped and its pause has not
/// reached the device yet; the output holds, the player's frames are taken at
/// the real-time rate and kept unheard, and play first at the clock's restart
#[derive(Clone, Copy, Debug)]
struct Soft {
    t_stop: u64,
    /// the player's frames taken at the real-time pace (the core ring)
    paced: crate::pump::PacedHold,
}

impl Ctx {
    fn input(&self) -> StreamIn {
        StreamIn { carrier_running: false, st: self.st, ring: self.ring, ring_frames: rd!(self.st, ring_frames) as u64, fb: rd!(self.st, frame_bytes) as usize }
    }
    fn format(&self) -> StreamFormat {
        StreamFormat {
            format: rd!(self.st, format),
            rate: rd!(self.st, rate),
            channels: rd!(self.st, channels),
            iec: rd!(self.st, iec) != 0,
            codec: rd!(self.st, codec),
        }
    }
}

/// a re-probe of the card's PCMs: the backend slot it runs in, the PCMs in
/// turn, what they offered so far
struct MapProbe {
    be: usize,
    names: Vec<String>,
    at: usize,
    caps: Caps,
}

pub struct Engine {
    cfg: Config,
    sock: OwnedFd,
    sess_map: Map,
    sess: *mut Session,
    streams: HashMap<usize, Ctx>,
    page: Option<Page>,
    page_tried_ns: u64,
    /// the timed start: the last start_seq answered, the request this tick
    start_seen: u32,
    /// the first start_seq this core read: a request an earlier core answered
    /// (the answer file held its seq when this core started) is not taken again
    start_primed: bool,
    /// the answer file's seq before this core's blank answer replaced it
    start_prior: Option<u32>,
    start_req: Option<(u32, u32)>,
    /// the request's display grid (G raw ns, P ns), page proto 3
    start_grid: Option<(i64, i64)>,
    /// the SPOT request's first-frame offset (page proto 4, ns)
    start_offset: i64,
    /// a SPOT request waiting for the renderer's latency, measured again after the core's
    /// cut (`spot_start`, `spot_wait_tick`)
    spot_wait: Option<SpotWait>,
    start_answer: Option<crate::shm::StartAnswer>,
    last_page: Option<Sample>,
    trim: Box<dyn Trim>,
    /// δ_prev per display mode, for every stream; saved in the session
    delta: DeltaPrev,
    delta_saved: u64,
    delta_stamp: u32,
    /// a player session was seen open (its end resets the trim)
    session_seen: bool,
    /// a stream went to or from the renderer in this player session: Kodi
    /// may have moved its clock for the switch's landing, so no δ settled in
    /// it is the display pipeline's (on the box: -24.8 ms learned after
    /// Virtual Sound Off, the next film 17 ms off)
    pub(crate) route_switched: bool,
    /// the renderer route's correction: by the clock trim (its output on an
    /// AML route the trim reaches: Some(true)) or by the renderer's rate
    /// (Some(false)); None before a stream was on the route
    pub(crate) render_by_trim: Option<bool>,
    /// the renderer's own output seen off the engine since (render_correction)
    pub(crate) render_out_away: Option<u64>,
    /// the backend a renderer's output stream was on when it went this tick (its process gone:
    /// `fast_takeover` once the renderer is seen lost)
    dead_out: Option<(usize, u64)>,
    /// the renderer route's programme has ended (`publish_render_input_ended`)
    render_ended: bool,
    /// deepenings read with the renderer's messages in a stream's service (`render_out_drops`)
    late_deepens: Vec<(usize, u32, u64)>,
    /// the driver's picture starts (verbose: the δ_drv diagnostic)
    pic: Option<crate::picprobe::Latest>,
    /// requests posted to the holder and not answered yet, per backend: the
    /// core never waits for one (an OPEN takes milliseconds on the card)
    posted: [Option<Posted>; MAX_BACKENDS],
    /// backends to close once their pending request is answered (their stream went)
    reap: Vec<usize>,
    rng: u64,
    last_report_ns: u64,
    /// the last probe of the card's channel maps while it offered none
    last_map_probe_ns: u64,
    late_max_ns: u64,
    late_over: u64,
    last_woke: u64,
    ticks: u64,
    /// the longest a tick's own work ran, and the slowest since the last
    /// report: a tick that runs long makes the next one late
    tick_run_max_ns: u64,
    /// the lateness configured at the start (what "over the allowed" counts)
    late_allowed0: u64,
    /// the holder's lateness configured at the start (what the lead added counts from)
    holder_late0: u64,
    /// the lateness report said while streams played (one more at their end)
    lateness_told: bool,
    /// the backend the renderer's own output plays on, its dry frames counted when it came,
    /// and the run dry told since (counted and shown: `render_out_gaps`)
    render_dry: Option<(usize, u64, f64)>,
    /// a re-probe of the card's channel maps in progress: never waited on
    map_probe: Option<MapProbe>,
    /// the page publish the last δ_drv was reported from
    drv_pub: u64,
    /// the player's clock as the page shows it: stopped since (RAW instant,
    /// the clock's frozen value), or running; the last restart instant; the
    /// publish read last; whether it was ever seen running
    clock_stop: Option<(u64, i64, u32)>,
    /// the player's clock stops seen (a pause, trick play): a LAND after one is a speed change
    clock_stops: u64,
    clock_restart_ns: u64,
    /// the publish read last: Kodi's SetSpeed publish moves the generation
    /// and the clock sample, not pub_count (the frames' count)
    clock_pub: (u64, u32, i64, u64),
    clock_ran: bool,
    /// the timed start's grid: the last running clock sample (raw ns, us,
    /// speed), the instant the clock stopped worked from it, and the last
    /// pictures' vblank instants (raw ns), the display's refresh in them
    clock_last_run: Option<(i64, i64, f64)>,
    clock_stop_exact: Option<u64>,
    vblanks: std::collections::VecDeque<f64>,
    vblank_pub: u64,
    /// render rings dropped off the tick: unmapping a ring of seconds of
    /// 8-channel PCM (4.6 MB) is page work, milliseconds on the box's
    /// cores, and the tick must never wait on it
    pub(crate) reaper: std::sync::mpsc::Sender<Reaped>,
    /// render rings made off the tick
    rings: crate::render::RingMaker,
    renderer: Option<Renderer>,
    /// the renderer route's pause hold in force (engine/vshold.rs)
    pub(crate) vs: Option<vshold::VsHold>,
    /// the clock stop the last pause hold was decided for: one per stop
    pub(crate) vs_stop: u64,
    /// its release waiting to take effect
    pub(crate) vs_gate: Option<vshold::VsGate>,
    /// the release taken effect: where it placed the stop's frame, measured again until it plays
    pub(crate) vs_place: Option<vshold::VsPlace>,
    /// what is advertised is the renderer's (engine/vscaps.rs)
    advertised_vs: bool,
    /// what was advertised was for HDMI alongside the renderer (engine/beside.rs)
    advertised_beside: bool,
    /// each backend an HDMI copy let go, by the stream (slot, id) whose copy it was
    /// (engine/beside.rs `beside_leave`): its move to a backend waits for that one to close.
    /// Set where the copy lets it go, cleared where the backend opens for anything again and
    /// where it is seen closed
    beside_let_go: [Option<(usize, u32)>; MAX_BACKENDS],
}

/// The first line of `delta_file`: its version (a file without it is not read).
const DELTA_FILE_HEADER: &str = "yse-delta-prev 1";

/// A timed start (SPOT) waiting for the renderer route: its player streams cut by the core at
/// the request, the renderer started over, the answer once its latency is measured again
#[derive(Clone, Copy, Debug)]
struct SpotWait {
    seq: u32,
    since: u64,
    offset: u64,
    /// the earliest instant of the direct route's streams (0: none)
    direct_ready: u64,
    takers: [usize; crate::shm::MAX_STREAMS],
    n: usize,
}

impl Engine {
    pub fn attach(cfg: Config) -> io::Result<Engine> {
        let sock = loop {
            match connect_seqpacket(&cfg.holder) {
                Ok(s) => break s,
                Err(e) => {
                    if cfg.verbose {
                        log!("holder at {} not there yet ({e})", cfg.holder);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            }
        };
        send_msg(sock.as_raw_fd(), &Msg::new(msg::CORE_HELLO))?;
        let Some((m, mut fds)) = recv_msg(sock.as_raw_fd(), 2000)? else {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "no session from the holder"));
        };
        if m.kind != msg::SESSION || fds.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "expected the session"));
        }
        let sess_map = Map::new(fds.remove(0), true)?;
        let sess = sess_map.at::<Session>(0);
        if rd!(sess, magic) != SESSION_MAGIC || rd!(sess, proto) != PROTO {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "session magic/proto"));
        }
        let mut cfg = cfg;
        cfg.holder_tick_ns = rd!(sess, holder_tick_ns);
        // no PCMs given: the AML card's, as the holder resolved them through
        // the card's alsa configuration (and the SoC family it read)
        if cfg.pcms.hdmi.is_none() && cfg.pcms.surround71.is_none() {
            let t0 = now_raw_ns();
            while unsafe { (*sess).card_ready.load(Ordering::Acquire) } == 0 {
                unsafe { (*sess).core_beat_ns.store(now_raw_ns(), Ordering::Release) };
                if now_raw_ns() - t0 > 2_000_000_000 && (now_raw_ns() - t0) % 10_000_000_000 < 50_000_000 {
                    log!("waiting for the holder to find the AML card");
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            let h = name_str(&rd!(sess, card_hdmi));
            let s71 = name_str(&rd!(sess, card_surround71));
            cfg.pcms.hdmi = (!h.is_empty()).then_some(h);
            cfg.pcms.surround71 = (!s71.is_empty()).then_some(s71);
            log!("the card's PCMs: hdmi {:?}, surround71 {:?}", cfg.pcms.hdmi, cfg.pcms.surround71);
        }
        if !cfg.family_given && unsafe { (*sess).card_ready.load(Ordering::Acquire) } != 0 {
            let f = rd!(sess, soc_family);
            if f != 0 {
                cfg.family = Family(f);
            }
        }
        let seed = cfg.seed;
        let trim: Box<dyn Trim> = match cfg.trim.then(|| crate::trim::SdmTrim::for_family(cfg.family)).flatten() {
            Some(t) => {
                log!("clock trim through {}", crate::trim::node_of(cfg.family).map(|n| n.0).unwrap_or(""));
                Box::new(t)
            }
            None => {
                log!("no clock trim on this SoC family ({:#x}) or none asked: the residual is not corrected", cfg.family.0);
                Box::new(NoTrim)
            }
        };
        let renderer = match &cfg.render_sock {
            Some(sock) => match Renderer::new(sock, cfg.renderer_file.as_deref()) {
                Ok(r) => Some(r),
                Err(e) => {
                    log!("renderer socket {sock}: {e} (no Virtual Sound route)");
                    None
                }
            },
            None => None,
        };
        let late_allowed0 = cfg.core_late_ns;
        let holder_late0 = cfg.holder_late_ns;
        let e = Engine {
            cfg,
            sock,
            sess_map,
            sess,
            streams: HashMap::new(),
            page: None,
            page_tried_ns: 0,
            start_seen: 0,
            start_primed: false,
            start_prior: None,
            start_req: None,
            start_grid: None,
            start_offset: 0,
            spot_wait: None,
            start_answer: None,
            last_page: None,
            trim,
            delta: DeltaPrev::default(),
            delta_saved: 0,
            delta_stamp: 0,
            session_seen: false,
            route_switched: false,
            render_by_trim: None,
            render_out_away: None,
            dead_out: None,
            render_ended: false,
            late_deepens: Vec::new(),
            pic: None,
            posted: [None; MAX_BACKENDS],
            reap: Vec::new(),
            rng: seed | 1,
            last_report_ns: 0,
            last_map_probe_ns: 0,
            late_max_ns: 0,
            tick_run_max_ns: 0,
            late_allowed0,
            holder_late0,
            lateness_told: false,
            render_dry: None,
            map_probe: None,
            drv_pub: u64::MAX,
            clock_stop: None,
            clock_stops: 0,
            clock_restart_ns: 0,
            clock_pub: (u64::MAX, 0, 0, 0),
            clock_ran: false,
            clock_last_run: None,
            clock_stop_exact: None,
            vblanks: std::collections::VecDeque::new(),
            vblank_pub: u64::MAX,
            rings: crate::render::RingMaker::start(),
            reaper: {
                let (tx, rx) = std::sync::mpsc::channel::<Reaped>();
                std::thread::Builder::new()
                    .name("yse-reaper".into())
                    .spawn(move || {
                        // its unmapping never on the core's CPU at its priority
                        crate::log::off_the_tick();
                        for r in rx {
                            drop(r)
                        }
                    })
                    .expect("the reaper thread");
                tx
            },
            late_over: 0,
            last_woke: 0,
            ticks: 0,
            renderer,
            advertised_vs: false,
            advertised_beside: false,
            beside_let_go: [None; MAX_BACKENDS],
            vs: None,
            vs_stop: 0,
            vs_gate: None,
            vs_place: None,
        };
        e.beat();
        let mut e = e;
        // the driver's picture starts, for δ_drv: always (it is reported at
        // info level, so a measurement never depends on a debug config)
        {
            let path = std::env::var("YSE_PIC_PROBE").unwrap_or_else(|_| "/sys/class/video/pic_probe".into());
            e.pic = Some(crate::picprobe::spawn(path));
        }
        e.delta_load();
        log!("attached to the holder (session {} bytes)", e.sess_map.len);
        Ok(e)
    }

    /// δ_prev as the last boot left it (`delta_file`): taken where the session has none for a
    /// mode. Versioned: a file of another version, or that does not read whole, is ignored.
    fn delta_load_file(&mut self) {
        let Some(path) = self.cfg.delta_file.clone() else { return };
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                log!("δ_prev file {}: none yet (written at the first settle learned)", path.display());
                return;
            }
            Err(e) => {
                log!("δ_prev file {}: not read ({e}): ignored", path.display());
                return;
            }
        };
        let mut lines = text.lines();
        if lines.next() != Some(DELTA_FILE_HEADER) {
            log!("{}: not a δ_prev file of this version: ignored", path.display());
            return;
        }
        let mut got = Vec::new();
        for l in lines {
            let mut w = l.split_whitespace();
            let (Some(m), Some(d), None) = (w.next(), w.next(), w.next()) else {
                log!("{}: a line that does not read ({l:?}): the file ignored", path.display());
                return;
            };
            let (Ok(m), Ok(d)) = (m.parse::<u32>(), d.parse::<f64>()) else {
                log!("{}: a line that does not read ({l:?}): the file ignored", path.display());
                return;
            };
            if !d.is_finite() {
                log!("{}: a delta not finite: the file ignored", path.display());
                return;
            }
            got.push((m, d));
        }
        for (m, d) in &got {
            if !self.delta.entries().any(|(k, _)| k == *m) {
                self.delta.set(*m, *d);
            }
        }
        log!("δ_prev from {}: {:?}", path.display(), got.iter().map(|(m, d)| (*m, d / 1e6)).collect::<Vec<_>>());
    }

    /// δ_prev as an earlier core left it in the session
    fn delta_load(&mut self) {
        let sess = self.sess;
        let t: Option<[DeltaEntry; DELTA_MODES]> = seq_read(unsafe { &(*sess).delta_seq }, || rd!(sess, delta_prev));
        let Some(t) = t else {
            log!("delta_prev in the session: no consistent read, starting from none");
            return;
        };
        for x in t.iter().filter(|x| x.stamp != 0) {
            self.delta.set(x.mode, x.delta_ns);
            self.delta_stamp = self.delta_stamp.max(x.stamp);
        }
        if self.delta.changes > 0 {
            log!("delta_prev from the session: {:?}", t.iter().filter(|x| x.stamp != 0).map(|x| (x.mode, x.delta_ns / 1e6)).collect::<Vec<_>>());
        }
        // the session's first (a restarted core's, newer), then the last boot's for the rest
        self.delta_load_file();
        // what came from the file goes into the session at the next save
        self.delta_saved = if self.delta.entries().count() as u64 == t.iter().filter(|x| x.stamp != 0).count() as u64 { self.delta.changes } else { 0 };
    }

    /// δ_prev into the session after a change (newest stamp; the oldest mode goes when full)
    fn delta_save(&mut self) {
        if self.delta.changes == self.delta_saved {
            return;
        }
        self.delta_saved = self.delta.changes;
        let sess = self.sess;
        let mut t: [DeltaEntry; DELTA_MODES] = rd!(sess, delta_prev);
        for (mode, d) in self.delta.entries().collect::<Vec<_>>() {
            if let Some(x) = t.iter_mut().find(|x| x.stamp != 0 && x.mode == mode) {
                if x.delta_ns != d {
                    self.delta_stamp += 1;
                    *x = DeltaEntry { mode, stamp: self.delta_stamp, delta_ns: d };
                }
                continue;
            }
            self.delta_stamp += 1;
            let k = (0..DELTA_MODES).min_by_key(|&k| t[k].stamp).unwrap();
            t[k] = DeltaEntry { mode, stamp: self.delta_stamp, delta_ns: d };
        }
        seq_write(unsafe { &(*sess).delta_seq }, || wr!(sess, t, delta_prev));
        // and on the box's storage, whole (temp and rename, the log's thread), for the next boot
        if let Some(path) = self.cfg.delta_file.clone() {
            let mut body = format!("{DELTA_FILE_HEADER}\n");
            for (m, d) in self.delta.entries() {
                body += &format!("{m} {d}\n");
            }
            crate::log::write_file_said(path, body);
        }
    }

    fn be(&self, i: usize) -> *mut Backend {
        unsafe { std::ptr::addr_of_mut!((*self.sess).be[i]) }
    }

    fn slot(&self, s: usize) -> &StreamSlot {
        unsafe { &(*self.sess).streams[s] }
    }

    fn beat(&self) {
        unsafe { (*self.sess).core_beat_ns.store(now_raw_ns(), Ordering::Release) };
    }

    fn rand(&mut self) -> u64 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        self.rng
    }

    /// The engine's pipeline target (core ring + DMA), the frames that must be
    /// in it when the core looks: until the core looks again (its tick and
    /// its measured lateness) the holder must find frames at every one of its
    /// ticks (a tick and its lateness), so the target is the sum of the two
    /// intervals. A bitstream moves whole bursts, so it sits between this and
    /// one burst more.
    fn target_frames(cfg: &Config, rate: u32) -> u64 {
        let ns = cfg.tick_ns + cfg.core_late_ns + cfg.holder_tick_ns + cfg.holder_late_ns;
        (ns * rate as u64).div_ceil(1_000_000_000)
    }

    /// a backend request and its acknowledgement (beating while waiting)
    fn request(&self, i: usize, op: u32) -> Result<(), i32> {
        let be = self.be(i);
        wr!(be, op, req_op);
        let seq = unsafe { (*be).req_seq.load(Ordering::Relaxed) }.wrapping_add(1);
        unsafe { (*be).req_seq.store(seq, Ordering::Release) };
        let t0 = now_raw_ns();
        while unsafe { (*be).ack_seq.load(Ordering::Acquire) } != seq {
            self.beat();
            if now_raw_ns() - t0 > 3_000_000_000 {
                log!("backend {i}: no answer to request {op}");
                return Err(-libc::ETIMEDOUT);
            }
            std::thread::sleep(std::time::Duration::from_micros(200));
        }
        match rd!(be, status) {
            0 => Ok(()),
            e => Err(e),
        }
    }

    /// post a request; answered at the holder's next tick (or, for an OPEN,
    /// when its worker is done). One at a time per backend: the caller checks `busy`.
    fn post(&mut self, i: usize, op: u32) {
        debug_assert!(self.posted[i].is_none());
        let be = self.be(i);
        wr!(be, op, req_op);
        let seq = unsafe { (*be).req_seq.load(Ordering::Relaxed) }.wrapping_add(1);
        unsafe { (*be).req_seq.store(seq, Ordering::Release) };
        self.posted[i] = Some(Posted { op, seq, t0: now_raw_ns(), warned: false });
    }

    fn busy(&self, i: usize) -> bool {
        self.posted[i].is_some()
    }

    /// the answer to backend i's posted request, once there (it is then taken)
    fn answered(&mut self, i: usize) -> Option<Result<(), i32>> {
        let p = self.posted[i]?;
        let be = self.be(i);
        if unsafe { (*be).ack_seq.load(Ordering::Acquire) } != p.seq {
            if !p.warned && now_raw_ns() - p.t0 > 3_000_000_000 {
                log!("backend {i}: no answer to request {} for 3 s", p.op);
                self.posted[i] = Some(Posted { warned: true, ..p });
            }
            return None;
        }
        self.posted[i] = None;
        Some(match rd!(be, status) {
            0 => Ok(()),
            e => Err(e),
        })
    }

    /// Backend `i` given to stream slot `s` (opened, reused, taken over): the one place its
    /// stream_slot is written, so no record of an HDMI copy's let-go backend outlives the
    /// backend's next owner (`beside_let_go`)
    fn set_stream_slot(&mut self, i: usize, s: usize) {
        wr!(self.be(i), s as u32, stream_slot);
        self.beside_let_go[i] = None;
    }

    /// close backend i when nothing is pending on it, else once it is answered
    fn close_later(&mut self, i: usize) {
        if self.busy(i) {
            if !self.reap.contains(&i) {
                self.reap.push(i);
            }
        } else {
            self.post(i, op::CLOSE);
        }
    }

    /// answers nobody waits for (CLOSE, SETPAD), and the closes they hold back
    fn reap_answers(&mut self) {
        let mut waited: Vec<usize> = self.streams.values().flat_map(|c| c.placing.map(|p| p.0).into_iter().chain(c.switching.map(|w| w.0))).collect();
        waited.extend(self.map_probe.as_ref().map(|m| m.be));
        for i in 0..MAX_BACKENDS {
            if waited.contains(&i) {
                continue;
            }
            if let Some(Err(e)) = self.answered(i) {
                log!("backend {i}: request failed ({e})");
            }
            if !self.busy(i)
                && let Some(k) = self.reap.iter().position(|&r| r == i)
            {
                self.reap.remove(k);
                if matches!(self.hstate(i), bstate::PREPARED | bstate::RUNNING) && self.carriers(i).is_none() {
                    self.post(i, op::CLOSE);
                }
            }
        }
    }

    /// the advertised capabilities: what the configured PCMs offer, in the formats the core handles
    /// A card may offer no channel maps at the start (the AML card's TDM PCM
    /// has none before its first prepare; the holder's probe configures a PCM
    /// that offers none once and asks again, so it offers them from the
    /// start), and with none advertised Kodi sends 5.1/7.1 in ALSA's order to
    /// a card that plays FL FR LFE FC RL RR.... While none are advertised
    /// and nothing plays, the card is asked again every MAP_PROBE_NS; a
    /// probe that finds maps is published (the next open takes them), one
    /// that finds none changes nothing.
    fn reprobe_maps(&mut self, now: u64) {
        // one in progress: its answers are taken as they come, never waited for
        // (a probe opens the card in the holder: milliseconds, and the core's
        // tick never waits on the holder)
        if let Some(mut mp) = self.map_probe.take() {
            match self.answered(mp.be) {
                None => {
                    self.map_probe = Some(mp);
                    return;
                }
                Some(r) => {
                    let name = mp.names[mp.at].clone();
                    if r.is_ok() {
                        let p: Probe = rd!(self.be(mp.be), probe);
                        Self::merge_probe(&mut mp.caps, &p, &name);
                    }
                    mp.at += 1;
                    if mp.at < mp.names.len() {
                        let be = self.be(mp.be);
                        wr!(be, name_bytes(&mp.names[mp.at]), pcm);
                        self.post(mp.be, op::PROBE);
                        self.map_probe = Some(mp);
                    } else {
                        self.finish_caps(mp.caps, true);
                    }
                    return;
                }
            }
        }
        // the card's maps, not the advertised ones (the renderer's while it renders)
        if rd!(self.sess, card_caps.valid) == 0 || rd!(self.sess, card_caps.chmaps_n) != 0 || !self.streams.is_empty() {
            return;
        }
        if now.saturating_sub(self.last_map_probe_ns) < MAP_PROBE_NS {
            return;
        }
        // a backend open (a carrier held after a film, one opening for the
        // next) holds the card: a probe there only fails ("probe of ...
        // failed" at each film's start on the box)
        if (0..MAX_BACKENDS).any(|i| matches!(self.hstate(i), bstate::PREPARED | bstate::RUNNING) || self.busy(i)) {
            return;
        }
        self.last_map_probe_ns = now;
        let names = self.probe_names();
        let Some(be) = (0..MAX_BACKENDS).find(|&i| !self.busy(i)) else { return };
        if names.is_empty() {
            return;
        }
        let b = self.be(be);
        wr!(b, name_bytes(&names[0]), pcm);
        self.post(be, op::PROBE);
        let caps = Caps { ch_min: u32::MAX, ..Caps::default() };
        self.map_probe = Some(MapProbe { be, names, at: 0, caps });
    }

    fn probe_names(&self) -> Vec<String> {
        [self.cfg.pcms.hdmi.clone(), self.cfg.pcms.surround71.clone()].into_iter().flatten().collect()
    }

    fn probe_caps(&mut self) {
        self.probe_caps_into(false);
    }

    /// at start, before the first tick (nothing plays yet): the card's
    /// capabilities, each PCM probed in turn
    fn probe_caps_into(&mut self, again: bool) {
        if !again && rd!(self.sess, caps.valid) != 0 {
            // a core restarted under a live holder: the session advertises
            // already, the engine's device is ready as it is. Without this
            // systemd waited for READY=1 for ever and killed the core every
            // 10 s (on the box: any yse-core restart, the trim switch's too).
            // What the card offers is kept in the session too: advertised again
            // from it (the core before may have left the renderer's there)
            if rd!(self.sess, card_caps.valid) == 0 {
                let c: Caps = rd!(self.sess, caps);
                wr!(self.sess, c, card_caps);
            }
            self.advertise();
            crate::notify::ready();
            return;
        }
        let mut caps = Caps { ch_min: u32::MAX, ..Caps::default() };
        let names = self.probe_names();
        let Some(free) = (0..MAX_BACKENDS).find(|&i| self.hstate(i) != bstate::PREPARED && self.hstate(i) != bstate::RUNNING) else {
            log!("no backend slot free to probe in");
            return;
        };
        for name in names {
            let be = self.be(free);
            wr!(be, name_bytes(&name), pcm);
            if self.request(free, op::PROBE).is_err() {
                continue;
            }
            let p: Probe = rd!(be, probe);
            Self::merge_probe(&mut caps, &p, &name);
        }
        self.finish_caps(caps, again);
    }

    /// one PCM's probe into the capabilities gathered so far
    fn merge_probe(caps: &mut Caps, p: &Probe, name: &str) {
        if p.ok == 0 {
            log!("probe of {name} failed");
            return;
        }
        for &f in &p.formats[..p.formats_n as usize] {
            if sample_bytes(f).is_some() && !caps.formats[..caps.formats_n as usize].contains(&f) {
                caps.formats[caps.formats_n as usize] = f;
                caps.formats_n += 1;
            }
        }
        for &r in &p.rates[..p.rates_n as usize] {
            if !caps.rates[..caps.rates_n as usize].contains(&r) {
                caps.rates[caps.rates_n as usize] = r;
                caps.rates_n += 1;
            }
        }
        caps.ch_min = caps.ch_min.min(p.ch_min);
        caps.ch_max = caps.ch_max.max(p.ch_max);
        for m in &p.chmaps[..p.chmaps_n as usize] {
            if (caps.chmaps_n as usize) < caps.chmaps.len() && !caps.chmaps[..caps.chmaps_n as usize].contains(m) {
                caps.chmaps[caps.chmaps_n as usize] = *m;
                caps.chmaps_n += 1;
            }
        }
    }

    /// what was gathered, advertised (a re-probe that found no channel maps
    /// leaves what is advertised as it is)
    fn finish_caps(&mut self, mut caps: Caps, again: bool) {
        caps.rates[..caps.rates_n as usize].sort();
        if caps.formats_n == 0 || caps.rates_n == 0 {
            if !again {
                log!("no usable backend capabilities");
            }
            return;
        }
        if again && caps.chmaps_n == 0 {
            return; // still none: what is advertised stands
        }
        caps.valid = 1;
        log!(
            "the card offers formats {:?}, rates {:?}, channels {}..{}, {} channel maps",
            &caps.formats[..caps.formats_n as usize],
            &caps.rates[..caps.rates_n as usize],
            caps.ch_min,
            caps.ch_max,
            caps.chmaps_n
        );
        self.set_card_caps(caps);
        // the engine's device is the engine's from now on: units after it go
        crate::notify::ready();
    }

    /// The channel map a stream plays with: the one its player set, else the
    /// one the plugin told it (the advertised map for its channel count; ALSA
    /// skips a set_chmap equal to the map it was told, so a player asking for
    /// that one sets nothing). A backend always opens with it, so the card
    /// plays the channels where the player put them, whatever map it held.
    /// The renderer's own output falls back to the card's maps (it never
    /// goes to the renderer), a player's stream to the advertised ones.
    fn stream_chmap(&self, st: *mut Stream, role: u32) -> (u32, [u32; MAX_CH]) {
        let set = (rd!(st, chmap_n), rd!(st, chmap));
        if set.0 != 0 {
            return set;
        }
        let ch = rd!(st, channels);
        let caps: Caps = if role == role::RENDER { rd!(self.sess, card_caps) } else { rd!(self.sess, caps) };
        for m in &caps.chmaps[..caps.chmaps_n as usize] {
            if m.n == ch {
                return (m.n, m.pos);
            }
        }
        set
    }

    fn hstate(&self, i: usize) -> u32 {
        unsafe { (*self.be(i)).hstate.load(Ordering::Acquire) }
    }

    fn class_of(&self, i: usize) -> (String, i32, u32, u32, u32, u32) {
        let be = self.be(i);
        (name_str(&rd!(be, pcm)), rd!(be, format), rd!(be, rate), rd!(be, channels), rd!(be, codec), rd!(be, iec))
    }

    /// the stream backend i carries: its route's, or its HDMI copy's (engine/beside.rs: never a
    /// held carrier another placement may close or take)
    fn carriers(&self, i: usize) -> Option<usize> {
        (0..MAX_STREAMS).find(|&s| self.slot(s).used.load(Ordering::Acquire) != 0 && self.slot(s).backend.load(Ordering::Acquire) == i as u32).or_else(|| self.beside_on(i))
    }

    /// write the pad pattern for a backend into the half not in use
    fn write_pad(&self, i: usize, pump: &Pump) {
        let be = self.be(i);
        let fb = pump.fb;
        let iec_on = pump.iec;
        // the holder pads with what Kodi writes: its pause chunk for the
        // session, or, before the codec rate is known, one chunk-tail burst
        let (slot, rep, pattern) = if iec_on {
            let rep = pump.pause_rep();
            let pattern = match &pump.chunk {
                Some(c) => c.clone(),
                None => {
                    let mut v = vec![0u8; rep * fb];
                    iec::pause_run(&mut v, rep, fb, rep, 0);
                    v
                }
            };
            (pump.slot_frames().max(1) as u32, rep as u32, pattern)
        } else {
            (0, 0, Vec::new())
        };
        let base = rd!(be, ring_off) + YSE_RING_BYTES as u64;
        let cur = rd!(be, pad_off);
        let off = if cur == base { base + YSE_PAD_HALF as u64 } else { base };
        if !pattern.is_empty() && pattern.len() <= YSE_PAD_HALF as usize {
            unsafe { std::ptr::copy_nonoverlapping(pattern.as_ptr(), self.sess_map.ptr.add(off as usize), pattern.len()) };
        }
        wr!(be, slot, slot_frames);
        wr!(be, rep, pause_rep_frames);
        wr!(be, (pattern.len() / fb.max(1)) as u32, pad_frames);
        wr!(be, off, pad_off);
    }

    /// post the open of a backend of this class for stream slot s, following
    /// `prev` (a route change); None while held carriers are still closing
    /// (the same hw device is busy until they are) or no slot is free
    fn open_backend(&mut self, class: &RouteClass, s: usize, fb: usize, chmap: (u32, [u32; MAX_CH]), prev: Option<usize>, pump: &Pump) -> Option<usize> {
        let live: Vec<usize> = (0..MAX_BACKENDS).filter(|&i| matches!(self.hstate(i), bstate::PREPARED | bstate::RUNNING)).collect();
        // a backend of another class carrying no stream is a held carrier: it goes
        let mut closing = false;
        for &i in &live {
            if Some(i) != prev && self.carriers(i).is_none() && !self.followed(i) {
                if !self.busy(i) {
                    self.post(i, op::CLOSE);
                }
                closing = true;
            }
        }
        if closing || (0..MAX_BACKENDS).any(|i| self.posted[i].is_some_and(|p| p.op == op::CLOSE)) {
            return None;
        }
        let i = (0..MAX_BACKENDS).find(|&i| !self.busy(i) && !matches!(self.hstate(i), bstate::PREPARED | bstate::RUNNING))?;
        let be = self.be(i);
        let rate = class.rate;
        let period = (rate * self.cfg.period_ms / 1000).max(64);
        wr!(be, name_bytes(&class.pcm), pcm);
        wr!(be, class.format, format);
        wr!(be, rate, rate);
        wr!(be, class.channels, channels);
        wr!(be, fb as u32, frame_bytes);
        wr!(be, period, period_frames);
        wr!(be, period * self.cfg.periods, buffer_frames);
        // both within the DMA buffer: a pipeline longer than it keeps the rest in
        // the core ring (a start fill past it would never be reached)
        let dma = (period * self.cfg.periods) as u64;
        wr!(be, Self::start_frames(&self.cfg, rate, dma), start_frames);
        wr!(be, ((self.cfg.holder_tick_ns + self.cfg.holder_late_ns) * rate as u64).div_ceil(1_000_000_000).min(dma) as u32, low_frames);
        wr!(be, class.codec, codec);
        wr!(be, class.iec as u32, iec);
        self.set_stream_slot(i, s);
        wr!(be, prev.map(|p| p as u32).unwrap_or(u32::MAX), prev_backend);
        let fifo = self.cfg.fifo_by_role.iter().find(|(r, _)| *r == class.role).map(|x| x.1).unwrap_or(self.cfg.fifo_frames);
        wr!(be, fifo, fifo_frames_cfg);
        wr!(be, if class.iec { 0 } else { chmap.0 }, chmap_n);
        wr!(be, chmap.1, chmap);
        // the card's controls before the prepare (Kodi's pre-open step), and
        // the channel status its hdmi device carries (the card's alsa hook)
        let mut ctls = [Ctl::default(); MAX_CTLS];
        for (k, (name, v)) in class.controls.iter().take(MAX_CTLS).enumerate() {
            let n = name.as_bytes();
            ctls[k].name[..n.len().min(CTL_NAME - 1)].copy_from_slice(&n[..n.len().min(CTL_NAME - 1)]);
            ctls[k].value = *v;
        }
        wr!(be, class.controls.len().min(MAX_CTLS) as u32, ctl_n);
        wr!(be, ctls, ctl);
        let aes = self.streams.get(&s).map(|c| rd!(c.st, aes)).unwrap_or([0; 4]);
        wr!(be, aes, aes);
        wr!(be, (class.role == Role::Hdmi && aes != [0; 4]) as u32, aes_set);
        wr!(be, (YSE_RING_BYTES as usize / fb) as u32, ring_frames);
        seq_write(unsafe { &(*be).cseq }, || {
            wr!(be, 0u64, core_w);
            wr!(be, 0u64, place_at);
            wr!(be, 0u32, write_closed);
            wr!(be, (!class.iec) as u32, any_boundary);
        });
        self.write_pad(i, pump);
        self.post(i, op::OPEN);
        if self.cfg.verbose {
            log!("backend {i}: opening {} {} Hz x {} codec {} (after {:?})", class.pcm, rate, class.channels, class.codec, prev);
        }
        Some(i)
    }

    /// `fault_drop_after_close`: the stream's next latch a DROP held. Up to 50 ms while its slot
    /// is used (a PCM's close drops, then its socket closes and the holder lets the stream go
    /// within that: a drop that is no close goes on after it), then, the slot let go, until the
    /// holder has closed its backend
    fn drop_held(&mut self, s: usize) -> bool {
        let used = self.slot(s).used.load(Ordering::Acquire) != 0;
        let c = &self.streams[&s];
        let (Some(p), Some(o)) = (c.pump.as_ref(), c.out.as_ref()) else { return false };
        let inp = c.input();
        let drop = inp.latch_seq() != p.latch_done && inp.latch(p.latch_done.wrapping_add(1)).kind == latch::DROP;
        let i = (o.be as usize - self.be(0) as usize) / std::mem::size_of::<Backend>();
        let open = matches!(self.hstate(i), bstate::PREPARED | bstate::RUNNING);
        let now = now_raw_ns();
        let c = self.streams.get_mut(&s).unwrap();
        if !drop {
            c.drop_held_ns = 0;
            return false;
        }
        if c.drop_held_ns == 0 {
            c.drop_held_ns = now;
        }
        if used {
            return now - c.drop_held_ns < 50_000_000;
        }
        if !open {
            log!("stream {s}: fault: its DROP applied after backend {i} closed ({:.1} ms held)", (now - c.drop_held_ns) as f64 / 1e6);
            c.drop_held_ns = 0;
        }
        open
    }

    /// a backend another one follows (a route change still playing out), when that one carries a stream
    fn followed(&self, i: usize) -> bool {
        (0..MAX_BACKENDS).any(|k| {
            k != i && matches!(self.hstate(k), bstate::PREPARED | bstate::RUNNING) && rd!(self.be(k), prev_backend) == i as u32
                && self.carriers(k).is_some()
        })
    }

    fn route_for(&self, c: &Ctx, override_role: Option<Role>) -> Option<RouteClass> {
        let f = c.format();
        match route::route(self.cfg.family, &self.cfg.pcms, &f) {
            Ok(mut r) => {
                if let Some(role) = override_role {
                    r.pcm = self.cfg.pcms.get(role)?.to_string();
                    r.role = role;
                }
                Some(r)
            }
            Err(e) => {
                log!("stream {}: no route ({e:?})", c.slot);
                None
            }
        }
    }

    /// the stream's backend: its own (a restart), one of its class still
    /// running (the carrier is kept: no reopen), or a new one. Posted to the
    /// holder and finished in a later tick: None until then.
    fn place(&mut self, s: usize) -> Option<usize> {
        if let Some((i, cur)) = self.streams.get(&s)?.placing {
            let r = self.answered(i)?;
            self.streams.get_mut(&s).unwrap().placing = None;
            if let Err(e) = r {
                log!("stream {s}: backend {i} not placed ({e})");
                self.streams.get_mut(&s).unwrap().retry_ns = now_raw_ns() + 100_000_000;
                return None;
            }
            // the holder resets this at an attach: a new stream in the slot is not ours to route
            if self.slot(s).backend.compare_exchange(cur, i as u32, Ordering::AcqRel, Ordering::Acquire).is_err() {
                self.close_later(i);
                return None;
            }
            return Some(i);
        }
        if now_raw_ns() < self.streams[&s].retry_ns {
            return None;
        }
        let c = self.streams.get(&s)?;
        let cur = self.slot(s).backend.load(Ordering::Acquire);
        if (cur as usize) < MAX_BACKENDS && matches!(self.hstate(cur as usize), bstate::PREPARED | bstate::RUNNING) {
            return Some(cur as usize);
        }
        let class = self.route_for(c, None)?;
        let fb = rd!(c.st, frame_bytes) as usize;
        let chmap = self.stream_chmap(c.st, c.role);
        let key = (class.pcm.clone(), class.format, class.rate, class.channels, class.codec, class.iec as u32);
        // one still playing out what a stream before left in it (write-closed)
        // included: the holder does not close it before this stream's frames
        // are there (ASSIGN)
        let reuse = (0..MAX_BACKENDS).find(|&i| {
            !self.busy(i) && matches!(self.hstate(i), bstate::PREPARED | bstate::RUNNING) && self.class_of(i) == key && self.carriers(i).is_none()
                && (class.iec || rd!(self.be(i), chmap_n) == chmap.0 && rd!(self.be(i), chmap) == chmap.1)
        });
        let pump = Pump::new(fb, class.iec, class.format, class.channels as usize, class.rate, class.codec);
        let i = match reuse {
            Some(i) => {
                self.set_stream_slot(i, s);
                wr!(self.be(i), u32::MAX, prev_backend);
                self.post(i, op::ASSIGN);
                if self.cfg.verbose {
                    log!("stream {s}: continues on backend {i} (same route class, carrier kept)");
                }
                i
            }
            None => self.open_backend(&class, s, fb, chmap, None, &pump)?,
        };
        self.streams.get_mut(&s).unwrap().placing = Some((i, cur));
        None
    }

    fn take_stream(&mut self, slot: usize, id: u32, mut fds: Vec<OwnedFd>) {
        if fds.len() != 2 {
            return;
        }
        let evfd = fds.pop().unwrap();
        let map = match Map::new(fds.pop().unwrap(), true) {
            Ok(m) => m,
            Err(e) => {
                log!("stream {slot}: map: {e}");
                return;
            }
        };
        let st = map.at::<Stream>(0);
        if rd!(st, magic) != STREAM_MAGIC || rd!(st, map_len) as usize != map.len {
            log!("stream {slot}: bad page");
            return;
        }
        let ring_off = rd!(st, ring_off) as usize;
        let ring = unsafe { map.ptr.add(ring_off) };
        if self.cfg.verbose {
            log!(
                "stream {slot} (id {id}): {} Hz x {}, format {}, iec {}, codec {}, ring {}, period {}",
                rd!(st, rate),
                rd!(st, channels),
                rd!(st, format),
                rd!(st, iec),
                rd!(st, codec),
                rd!(st, ring_frames),
                rd!(st, period_frames)
            );
        }
        let next_switch_ns = self.next_switch();
        // The player writes its page before it opens its stream (Kodi at its start, the rig's
        // client before its open), and the landing takes its display mode's δ_prev from it:
        // looked for again now, not at the next 200 ms retry. A stream that landed in the
        // window between the page's creation and that retry (the rig, a core started 124 ms
        // before its client) landed with the mode unknown, δ_prev 0, 25 ms off its picture
        self.page_tried_ns = 0;
        self.streams.insert(
            slot,
            Ctx { slot, id, _map: Some(map), st, ring, evfd, pump: None, out: None, claim_asked: false, landing: Landing::new(Settle::default()), next_switch_ns, cut_seen_ns: 0, last_applied: 0, placing: None, switching: None, retry_ns: 0, start_wait_ns: 0, start_wait_said: false, test_switched: 0, rout: None, role: rd!(st, role), born_ns: now_raw_ns(), stops_at_land: self.clock_stops, soft: None, soft_stop: 0, keep_fill: Default::default(), hist_from: 0, hist_cuts: u64::MAX, start_answer: None, vs_soft: false, fill_wait_ns: 0, trace: ReadTrace::default(), left: false, pre: None, shadow: None, no_mbb: false, reland_want: false, drop_held_ns: 0, idle_since: 0, idle_said: false, off_since: 0, off_said: false, beside: None },
        );
    }

    fn next_switch(&mut self) -> u64 {
        match self.cfg.switch_every_ms {
            Some((a, b)) => now_raw_ns() + (a + self.rand() % (b - a + 1)) * 1_000_000,
            None => u64::MAX,
        }
    }

    fn messages(&mut self) -> io::Result<()> {
        while let Some((m, fds)) = recv_msg(self.sock.as_raw_fd(), 0)? {
            match m.kind {
                msg::STREAM => self.take_stream(m.a as usize, m.b as u32, fds),
                msg::STREAM_GONE => {
                    if let Some(c) = self.streams.get(&(m.a as usize))
                        && c.id == m.b as u32
                    {
                        let mut c = self.streams.remove(&(m.a as usize)).unwrap();
                        // the renderer's own output gone (its process too if its renderer is
                        // seen lost this tick: `fast_takeover`)
                        if c.role == role::RENDER && c.soft.is_none() && !c.left && c.out.is_some() {
                            self.dead_out = Some((self.slot(m.a as usize).backend.load(Ordering::Acquire) as usize, self.ticks));
                        }
                        // closed soft-held: what was held never plays
                        c.vs_soft = false;
                        if c.soft.take().is_some()
                            && let (Some(p), Some(out)) = (c.pump.as_mut(), c.out.as_mut())
                        {
                            out.commit(p.c_e, p.generation, p.latch_applied, Some(out.written()), p.hide_shift);
                            post_hold(out.be, false, now_raw_ns(), 0);
                            kick(self.sock.as_raw_fd());
                            log!("stream {} closed soft-held: what was held is cut", c.slot);
                        }
                        if let (Some(ro), Some(r)) = (&c.rout, &self.renderer) {
                            ro.close();
                            // a pause hold on it ends with it (engine/vshold.rs: the
                            // renderer's held output is cut at the next tick)
                            if ro.vs.is_some() {
                                r.send_resume(c.slot as u32, c.id, now_raw_ns(), 0, true);
                            }
                            r.send_gone(c.slot as u32, c.id);
                        }
                        // its HDMI copy (engine/beside.rs): the stream ended, it plays out what it
                        // holds and closes
                        if let Some(b) = c.beside.take() {
                            self.beside_gone(c.slot, b);
                        }
                        // a backend opened for it that never started holds no carrier: it goes,
                        // and so does one still opening or being assigned for it
                        for i in c.placing.map(|p| p.0).into_iter().chain(c.switching.map(|w| w.0)) {
                            self.close_later(i);
                        }
                        for i in 0..MAX_BACKENDS {
                            if rd!(self.be(i), stream_slot) == m.a as u32
                                && self.hstate(i) == bstate::PREPARED
                                && self.carriers(i).is_none()
                            {
                                self.close_later(i);
                            }
                        }
                        if let Some(p) = &c.pump
                            && self.cfg.verbose
                        {
                            log!("stream {} gone: {:?}", c.slot, p.stats);
                        }
                        // its render ring (3 s of the stream's format: 9.2 MB for 7.1 at
                        // 192 kHz) and its page unmapped off the tick, by the reaper, as
                        // off_land's ring already was (Y5); nothing of `c` reads them after
                        if let Some(ro) = c.rout.take() {
                            let _ = self.reaper.send(Reaped::Render(ro));
                        }
                        if let Some(m) = c._map.take() {
                            let _ = self.reaper.send(Reaped::Map(m));
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// the stream changes backend mid-play (the Virtual Sound switch's route
    /// change): the new backend's open is posted; `switch_finish` moves the
    /// stream once it is open, so the old one plays on meanwhile
    fn switch_route(&mut self, s: usize) {
        let Some(c) = self.streams.get(&s) else { return };
        // soft-held: the held frames are this backend's to place; the switch waits
        if c.switching.is_some() || c.placing.is_some() || c.soft.is_some() {
            return;
        }
        let Some(pump) = &c.pump else { return };
        let Some(out) = &c.out else { return };
        // nor is one posted then (as the renderer route's reconcile)
        if pump.pending_fill.is_some() {
            return;
        }
        let cur = self.slot(s).backend.load(Ordering::Acquire) as usize;
        let role = if name_str(&rd!(out.be, pcm)) == self.cfg.pcms.hdmi.clone().unwrap_or_default() { Role::Surround71 } else { Role::Hdmi };
        let Some(class) = self.route_for(c, Some(role)) else { return };
        if (0..MAX_BACKENDS).filter(|&i| !self.busy(i) && !matches!(self.hstate(i), bstate::PREPARED | bstate::RUNNING)).count() == 0 {
            return; // the chain of backends still playing out is full: next time
        }
        let fb = pump.fb;
        let chmap = self.stream_chmap(c.st, c.role);
        let mut pc = Pump::new(fb, pump.iec, pump.format, pump.channels, pump.rate, pump.codec);
        pc.pc = pump.pc;
        let Some(i) = self.open_backend(&class, s, fb, chmap, Some(cur), &pc) else { return };
        self.streams.get_mut(&s).unwrap().switching = Some((i, cur));
    }

    /// a posted route change answered: the old backend takes no more frames
    /// after what is committed (a unit boundary), the new one continues there
    fn switch_finish(&mut self, s: usize) {
        let Some((i, cur)) = self.streams.get(&s).and_then(|c| c.switching) else { return };
        // a GEN or FLUSH latch between its halves (the cut asked of the backend
        // the stream is on, the fill measured there next): the stream moves
        // once it is done, or the fill is measured on a backend never cut
        if self.streams[&s].pump.as_ref().is_some_and(|p| p.pending_fill.is_some()) {
            return;
        }
        let Some(r) = self.answered(i) else { return };
        self.streams.get_mut(&s).unwrap().switching = None;
        if let Err(e) = r {
            log!("stream {s}: route change to backend {i} failed ({e})");
            return;
        }
        let fb = self.streams[&s].pump.as_ref().map(|p| p.fb).unwrap_or(0);
        let Some(old_be) = self.streams[&s].out.as_ref().map(|o| o.be) else {
            self.close_later(i);
            return;
        };
        let id = self.streams[&s].id;
        if self.slot(s).id != id || self.slot(s).backend.load(Ordering::Acquire) as usize != cur {
            // the stream went or moved while the backend opened: it carries nothing
            self.close_later(i);
            return;
        }
        seq_write(unsafe { &(*old_be).cseq }, || wr!(old_be, 1u32, write_closed));
        let mut o = BeOut::new(self.sess_map.ptr, self.be(i), fb);
        {
            let pump = self.streams[&s].pump.as_ref().unwrap();
            o.commit(pump.c_e, pump.generation, pump.latch_applied, None, pump.hide_shift);
        }
        if self.slot(s).backend.compare_exchange(cur as u32, i as u32, Ordering::AcqRel, Ordering::Acquire).is_err() {
            seq_write(unsafe { &(*old_be).cseq }, || wr!(old_be, 0u32, write_closed));
            self.close_later(i);
            return;
        }
        self.streams.get_mut(&s).unwrap().out = Some(o);
        self.trim_route(i);
        if self.cfg.verbose {
            log!("stream {s}: route change backend {cur} -> {i}");
        }
    }

    fn service(&mut self, s: usize, now: u64) {
        let owner = {
            let c = &self.streams[&s];
            unsafe { (*c.st).owner.load(Ordering::Acquire) }
        };
        if owner != owner::CORE {
            self.streams.get_mut(&s).unwrap().pump = None;
            let generation = unsafe { (*self.streams[&s].st).generation.load(Ordering::Acquire) };
            if generation == 0 {
                return; // route once the player prepared (its channel map is set by then)
            }
            if self.streams[&s].claim_asked {
                return;
            }
            // the renderer route needs no backend; any other a placed one. The renderer's own
            // output while a player waits for it direct in its format: none either (it is taken
            // at that player's clock, engine/mbb.rs); in another format the player switches as
            // before and the output is placed
            let mbb = if self.streams[&s].role == role::RENDER { self.shadow_for(s) } else { None };
            if let Some(Err(p)) = mbb {
                self.cancel_pre(p, "the renderer's output is in another format");
                self.streams.get_mut(&p).unwrap().no_mbb = true;
                self.to_render(p, now);
            }
            if !self.wants_render(s) && !matches!(mbb, Some(Ok(_))) {
                let Some(i) = self.place(s) else { return };
                self.trim_route(i);
            }
            self.slot(s).owner_req.store(1, Ordering::Release);
            self.streams.get_mut(&s).unwrap().claim_asked = true;
            return;
        }
        if self.streams[&s].left {
            return self.service_left(s);
        }
        if fault_drop_after_close() && self.drop_held(s) {
            return;
        }
        if self.streams[&s].shadow.is_some() {
            return self.service_shadow(s, now);
        }
        if self.streams[&s].role == role::RENDER
            && self.streams[&s].pump.is_none()
            && (self.slot(s).backend.load(Ordering::Acquire) as usize) >= MAX_BACKENDS
            && let Some(Ok(p)) = self.shadow_for(s)
        {
            return self.start_shadow(s, p, now);
        }
        if self.streams[&s].role == role::RENDER && (self.render_out_drops(s) || self.render_out_ends(s)) {
            return;
        }
        if self.streams[&s].pump.is_none() {
            let routed = (self.slot(s).backend.load(Ordering::Acquire) as usize) < MAX_BACKENDS;
            if !routed && self.wants_render(s) {
                self.start_render(s, now);
            } else if routed || self.place_claimed(s) {
                self.start_pump(s);
                if test_switch_at_claim() && self.streams[&s].pump.is_some() {
                    // wanted from the claim on, posted at the first tick that allows one
                    self.streams.get_mut(&s).unwrap().test_switched |= 16;
                }
            }
        }
        self.reconcile(s, now);
        if self.streams[&s].pre.is_some() && self.service_pre(s, now) {
            return;
        }
        if self.streams[&s].rout.is_some() {
            return self.service_render(s, now);
        }
        let page = self.last_page;
        let clock_stop = self.clock_stop;
        let clock_restart = self.clock_restart_ns;
        let kick_fd = self.sock.as_raw_fd();
        // what a release takes to land at the most: a core and a holder tick
        // and the lateness each is allowed (the floor's pipeline target)
        let release_ns = self.cfg.tick_ns + self.cfg.core_late_ns + self.cfg.holder_tick_ns + self.cfg.holder_late_ns;
        let start_req = self.start_req.filter(|r| r.1 == crate::shm::start::UNPAUSE);
        let start_blank = self.start_blank(start_req.map_or(0, |r| r.0));
        let grid = self.grid();
        let session_end = page.is_some_and(|p| !p.session_active);
        let trace_n = self.cfg.trace_reads;
        let be_idx = self.slot(s).backend.load(Ordering::Acquire);
        let c = self.streams.get_mut(&s).unwrap();
        let rate = rd!(c.st, rate);
        let mode = page.map(|p| p.display_mode).unwrap_or(Landing::MODE_UNKNOWN);
        // the renderer's own output carries the player's content already landed on
        // the renderer route: nothing more is hidden in it, and its residual is not the
        // trim's (the renderer route's is, measured from the renderer's mapping)
        let render_out = c.role == role::RENDER;
        let hide = if render_out { 0 } else { Landing::target_frames(&self.delta, mode, 0, rate) };
        unsafe { (*c.st).hide_next.store(hide, Ordering::Release) };
        let mut inp = c.input();
        let stp = c.st;
        let (Some(pump), Some(out)) = (c.pump.as_mut(), c.out.as_mut()) else { return };
        inp.carrier_running = unsafe { (*out.be).hstate.load(Ordering::Acquire) } == bstate::RUNNING
            && unsafe { (*stp).ack_gen.load(Ordering::Acquire) } == pump.generation;
        let period = rd!(c.st, period_frames) as u64;
        let mut target = Self::target_frames(&self.cfg, rate);
        target = c.keep_fill.target(target, pump.stats.cuts);
        // the soft hold: the clock stopped while this stream played
        let ps = inp.state();
        if c.soft.is_none()
            && let Some((t_stop, _, _)) = clock_stop
            && t_stop != c.soft_stop
            && t_stop >= c.born_ns
            && pump.rd > 0
            && c.switching.is_none()
            // the player's streams only: the renderer's own output carries
            // what was landed already (on the box, Virtual Sound's output
            // was held at a seek's clock stop)
            && c.role != role::RENDER
            && (ps == state::RUNNING || ps == state::PAUSED)
        {
            c.soft_stop = t_stop;
            c.soft = Some(Soft { t_stop, paced: crate::pump::PacedHold::new(now, pump.stats.cuts) });
            post_hold(out.be, true, t_stop, (release_ns * rate as u64).div_ceil(1_000_000_000) as u32);
            kick(kick_fd);
            log!("stream {s}: held at the clock's stop, {:.1} ms after it", now.saturating_sub(t_stop) as f64 / 1e6);
        }
        // the engine's history: this stream's core frames since its last cut
        if pump.stats.cuts != c.hist_cuts {
            c.hist_cuts = pump.stats.cuts;
            c.hist_from = out.written();
        }
        // the timed start, un-pause: the sound goes on from the first held
        // frame (the sample the pause stopped at), nothing played again; the
        // release is placed on the display's grid and the player's clock is
        // told when to read its stop (at_ns, the release itself)
        if c.soft.is_some()
            && !c.vs_soft
            && let Some((seq, _)) = start_req
            && c.start_answer.is_none()
        {
            let be = out.be;
            let acted = unsafe { (*be).hold_done.load(Ordering::Acquire) == (*be).hold_seq.load(Ordering::Acquire) };
            if acted {
                // the release later by less than a refresh so the clock's stop
                // lands on the display's grid (the hold longer by that, under
                // the carrier: nothing cut, no gap inside the programme)
                let mut t_p = now + release_ns;
                if let (Some(g), Some(p)) = grid {
                    t_p += Self::to_grid(t_p, g, p);
                }
                post_hold_replay(be, false, t_p, 0, 0);
                kick(kick_fd);
                c.soft = None;
                c.start_answer = Some(crate::shm::StartAnswer { leadin: 0, at_ns: t_p as i64, leadin_ms: 0, ..start_blank });
                log!("stream {s}: timed start {seq}: un-pause, nothing replayed: the first held frame from the release in {:.1} ms, where the clock reads its stop", (t_p - now) as f64 / 1e6);
            }
        }
        if let Some(h) = c.soft {
            // released: the clock runs again, the player drains, its session ended
            // (the renderer's output under the renderer route's pause hold: by it)
            let release = if c.vs_soft {
                None
            } else if session_end {
                Some(("the session ended", now))
            } else if clock_stop.is_none_or(|(t, _, _)| t != h.t_stop) {
                Some(("the clock restarted", if clock_stop.is_none() { clock_restart } else { now }))
            } else if ps == state::DRAINING {
                Some(("the player drains", now))
            } else {
                None
            };
            if let Some((why, t)) = release {
                if session_end {
                    // what was held goes with the session
                    out.commit(pump.c_e, pump.generation, pump.latch_applied, Some(out.written()), pump.hide_shift);
                    pump.stats.cuts += 1;
                }
                post_hold(out.be, false, t, 0);
                kick(kick_fd);
                c.soft = None;
                log!("stream {s}: released, {why} ({:.1} ms after it)", now.saturating_sub(t) as f64 / 1e6);
            } else {
                // the player's pointer moves at the real-time rate: what the output would have
                // taken since the hold (or its last cut) goes into the core ring; verified silence
                // past it is dropped at that pace, the player's content never is (the hold ends)
                let mut h = h;
                match h.paced.step(now, rate, period, target, &mut c.keep_fill, pump, &inp, out) {
                    crate::pump::Paced::Take(t) => {
                        target = t;
                        c.soft = Some(h);
                    }
                    crate::pump::Paced::Overflowed(t) => {
                        log!(
                            "stream {s}: SOFT HOLD OVERFLOW: the clock stopped {:.0} ms ago and no pause came; the player's content does not fit the core ring: the hold ends and it plays from the hold point (nothing dropped)",
                            (now - h.t_stop) as f64 / 1e6
                        );
                        post_hold(out.be, false, now, 0);
                        kick(kick_fd);
                        c.soft = None;
                        c.vs_soft = false;
                        target = t;
                    }
                    // (a soft hold ends at its overflow: never met)
                    crate::pump::Paced::Over(t) => {
                        target = t;
                        c.soft = None;
                    }
                }
            }
        }
        // a promise the holder can still cut back to: a holder tick and its
        // cut margin ahead of the driver point, else the plugin makes
        // a new one from the timeline it reads
        wr!(stp, crate::shm::promise_frames(self.cfg.holder_tick_ns, rate), promise_keep);
        let before_applied = pump.latch_applied;
        let traced = (trace_n > 0).then(|| (pump.rd, inp.wpos(), out.fill(), out.core_w - unsafe { (*out.be).core_r.load(Ordering::Acquire) }));
        let rd_before = pump.rd;
        let step = pump.step(&inp, out, target);
        // A running stream on a backend whose frames wait and of which nothing is taken for a
        // second, its core ring under the target: its state said once, as the plugin's stall
        // bound fires a second later (on the box 12-09, with Virtual Sound off, 121 of 129 timed
        // starts on a backend were followed by nothing taken for 2.2 s, the plugin's EPIPE, and
        // nothing in this log). (A ring over the target is the stream playing what the core
        // holds: a soft hold's release plays out what it held first)
        if pump.rd != rd_before || inp.wpos() <= pump.rd || inp.state() != state::RUNNING || out.fill() >= target {
            (c.idle_since, c.idle_said) = (0, false);
        } else if c.idle_since == 0 {
            c.idle_since = now;
        } else if !c.idle_said && now - c.idle_since > IDLE_SAY_NS {
            c.idle_said = true;
            let be = unsafe { &*out.be };
            log!(
                "DEFECT stream {s}: nothing taken for {:.0} ms on backend {be_idx}, {} frames waiting: latches {}/{} (applied {}), a fill pending {:?}, soft-held {}{}, a start answer {}, its carrier running {} (backend state {}, ack_gen {} of {}), the core ring {} of the target {target} (room {})",
                (now - c.idle_since) as f64 / 1e6,
                inp.wpos() - pump.rd,
                pump.latch_done,
                inp.latch_seq(),
                pump.latch_applied,
                pump.pending_fill.map(|(d, l)| (d, l.kind, l.wpos)),
                c.soft.is_some(),
                if c.vs_soft { " (Virtual Sound's)" } else { "" },
                c.start_answer.is_some(),
                inp.carrier_running,
                be.hstate.load(Ordering::Acquire),
                unsafe { (*stp).ack_gen.load(Ordering::Acquire) },
                pump.generation,
                out.fill(),
                out.room()
            );
        }
        if let Some((rd0, w0, fill0, ring0)) = traced {
            let t = now_raw_ns();
            let took = pump.rd - rd0;
            let be = unsafe { &*out.be };
            let (pads, pad_total, xruns) = (be.pads.load(Ordering::Acquire), be.pad_total.load(Ordering::Acquire), be.xruns.load(Ordering::Acquire));
            let who = if render_out { "the renderer's output" } else { "a player's" };
            let base = Self::target_frames(&self.cfg, rate);
            if took > trace_n {
                let (hw, hw_ns) = hw_pair(out.be);
                log!(
                    "trace {} raw {t}: stream {s} ({who}) on backend {be_idx}: {took} frames read in one tick, of {} unread in its ring ({} left); the pipeline {fill0} of the target {target} (the core ring {ring0}, the DMA {}), the holder's pointer {hw} {:.3} ms old",
                    wall_ms(),
                    w0 - rd0,
                    inp.wpos().saturating_sub(pump.rd),
                    fill0.saturating_sub(ring0),
                    if hw_ns == 0 { 0.0 } else { t.saturating_sub(hw_ns) as f64 / 1e6 }
                );
            }
            let be_key = be_idx as u64;
            if c.trace.be != be_key || c.trace.target == 0 {
                log!("trace {} raw {t}: stream {s} ({who}) on backend {be_idx}: the target {target} (the tick's {base})", wall_ms());
            } else {
                if target != c.trace.target {
                    let why = if c.soft.is_some() {
                        "the soft hold's real-time pace"
                    } else if c.keep_fill.is_kept() {
                        "the fill a soft hold's overflow kept"
                    } else {
                        "a core tick's lateness"
                    };
                    log!("trace {} raw {t}: stream {s} ({who}): the target {} to {target} ({why}; the tick's {base})", wall_ms(), c.trace.target);
                }
                if pad_total != c.trace.pad_total || pads != c.trace.pads {
                    log!("trace {} raw {t}: stream {s} ({who}): its backend's holder padded {} frames ({} units)", wall_ms(), pad_total - c.trace.pad_total, pads - c.trace.pads);
                }
                if xruns != c.trace.xruns {
                    log!("trace {} raw {t}: stream {s} ({who}): its backend ran dry {} time(s)", wall_ms(), xruns - c.trace.xruns);
                }
            }
            c.trace = ReadTrace { target, be: be_key, pads, pad_total, xruns };
        }
        let st = c.st;
        unsafe {
            (*st).rpos.store(pump.rd, Ordering::Release);
            (*st).latch_done.store(pump.latch_done, Ordering::Release);
        }
        let _ = step.ack_gen;
        let _ = before_applied;
        if let Some(p) = page
            && !render_out
        {
            c.landing.sample(&mut self.delta, now, &p, self.trim.as_mut());
        }
        // the second half of a GEN or FLUSH latch: once the holder cut and
        // published after it, the frames ahead of the boundary are measured and
        // real frames make up what the floor needs (the told delay
        // is exact and never under one period + 2 ms once a period is written)
        // the safety net: a landing's second half that waits for its cut
        // longer than any cut takes is a defect (said as one); it finishes on
        // the floor alone, so the player's prepare is acknowledged and nothing
        // waits for ever behind it. Said with the cuts asked of its backend last
        // (`cutlog`: when each was asked, its cut_from against what was written,
        // the holder's state then): which one the holder did not do, and when
        if pump.pending_fill.is_some() {
            if c.fill_wait_ns == 0 {
                c.fill_wait_ns = now;
            } else if now - c.fill_wait_ns > FILL_WAIT_DEFECT_NS {
                let be = out.be;
                log!(
                    "DEFECT stream {s}: a landing waited {:.0} ms for its cut (cut_seq {} done {}, backend state {}, cut seen {}): finished on the floor alone; the cuts asked of its backend last: {}",
                    (now - c.fill_wait_ns) as f64 / 1e6,
                    rd!(be, cut_seq),
                    unsafe { (*be).cut_done.load(Ordering::Acquire) },
                    unsafe { (*be).hstate.load(Ordering::Acquire) },
                    c.cut_seen_ns != 0,
                    crate::cutlog::said(be as *const u8, now_raw_ns())
                );
                let target_ns = self.cfg.tick_ns + self.cfg.core_late_ns + self.cfg.holder_tick_ns + self.cfg.holder_late_ns;
                pump.finish_fill(((FLOOR_MARGIN_NS + target_ns) * rate as u64).div_ceil(1_000_000_000), out);
                c.cut_seen_ns = 0;
                c.fill_wait_ns = 0;
            }
        } else {
            c.fill_wait_ns = 0;
        }
        if pump.pending_fill.is_some() {
            let be = out.be;
            let cut_done = unsafe { (*be).cut_done.load(Ordering::Acquire) } == rd!(be, cut_seq);
            if cut_done && c.cut_seen_ns == 0 {
                c.cut_seen_ns = now_raw_ns();
            }
            if let Some(tl) = crate::timeline::Snapshot::read(unsafe { &*st })
                && c.cut_seen_ns != 0
                && tl.pub_ns > c.cut_seen_ns
            {
                let t = now_raw_ns();
                let ahead = (tl.e as f64 - tl.x_at(t)).max(0.0);
                // the floor's 2 ms; while the backend runs, also the pipeline
                // target: the player's first frames are in within a core and a
                // holder tick and their lateness, and the promise told at this
                // fill must still be ahead of the driver point then, by the
                // holder's cut margin (the carrier holds the same)
                let target_ns = self.cfg.tick_ns + self.cfg.core_late_ns + self.cfg.holder_tick_ns + self.cfg.holder_late_ns;
                let ns = FLOOR_MARGIN_NS + if tl.running { target_ns } else { 0 };
                let need = (ns as f64 * rate as f64 / 1e9 - ahead).ceil().max(0.0) as u64;
                pump.finish_fill(need, out);
                c.cut_seen_ns = 0;
                if self.cfg.verbose && need > 0 {
                    log!("stream {s}: {need} frames to the floor (ahead {ahead:.0})");
                }
            }
        }
        // acknowledge the plugin's generation once the pump is on it and the
        // holder published its timeline: the first delay after prepare is exact.
        // In the tick that made up the floor, not the next one: the floor
        // covers until the core takes the player's first frames, a tick later
        let g = unsafe { (*st).generation.load(Ordering::Acquire) };
        if unsafe { (*st).ack_gen.load(Ordering::Acquire) } != g
            && pump.generation == g
            && pump.pending_fill.is_none()
            && crate::timeline::Snapshot::read(unsafe { &*st }).is_some_and(|t| t.generation == g)
        {
            unsafe { (*st).ack_gen.store(g, Ordering::Release) };
            c.test_switched |= if test_switch_at("ack") { 2 } else { 0 };
        }
        // a landing latch went out (now or in its second half): this generation's H is fixed now
        if pump.latch_applied != c.last_applied {
            c.last_applied = pump.latch_applied;
            let l = inp.latch(pump.latch_applied);
            // (a SPOT is the timed start's carrier ahead of the first frame: no landing)
            if l.kind != latch::DROP && l.kind != latch::SPOT {
                // a generation without a flush in the same display mode is
                // Kodi's pause, resume or trick play: the picture's δ after it
                // is that speed change's (on the box +20.7 ms after a resume,
                // the driver's picture start moving with it), never the next
                // film's landing. A seek (its flush) and a new display mode learn
                let same_mode = match c.landing.phase {
                    crate::landing::Phase::Landed { mode: m, .. } | crate::landing::Phase::Settled { mode: m, .. } => m == mode,
                    crate::landing::Phase::Idle => false,
                };
                // A LAND with no clock stop since the landing is the player's clock starting
                // (Kodi's generation at a film's start, its clock running after the sink opened):
                // the δ after it is the film's and is learned. On the box (batch8) every film
                // start had one, and no δ was ever learned in a boot: all ~50 landings at 0
                // (counted from the last landing, a cut or a new mode, never from a LAND: a pause's
                // own generation applied after its clock stop was counted must not hide the stop
                // from the resume's)
                let speed_change = l.kind == latch::LAND && same_mode && self.clock_stops != c.stops_at_land;
                if l.kind == latch::LAND && same_mode {
                    // the plugin keeps H at a LAND in the same display mode
                    c.landing.landed_keeping(&self.delta, mode, !self.route_switched && !speed_change);
                } else {
                    c.stops_at_land = self.clock_stops;
                    c.landing.landed_learning(&self.delta, mode, !self.route_switched);
                }
                // the renderer's own output (started again after its underrun): the content it
                // carries was landed on the renderer route, whose correction goes on (its
                // backend reopened, the kernel's reset comes with `trim_route`)
                if !render_out {
                    self.trim.reset();
                }
            }
        }
        let r = pump.rd;
        let notified = unsafe { (*st).notified.load(Ordering::Relaxed) };
        if r.wrapping_sub(notified) >= period / 2 || r < notified {
            unsafe { (*st).notified.store(r, Ordering::Relaxed) };
            let one = 1u64;
            let t = now_raw_ns();
            unsafe { libc::write(c.evfd.as_raw_fd(), &one as *const u64 as *const libc::c_void, 8) };
            notify_trace(s, r, t);
        }
        let pad_dirty = std::mem::replace(&mut pump.pad_dirty, false);
        let be_i = self.slot(s).backend.load(Ordering::Acquire) as usize;
        if pad_dirty && be_i < MAX_BACKENDS {
            if self.busy(be_i) {
                // the holder still reads the other half: next tick
                self.streams.get_mut(&s).unwrap().pump.as_mut().unwrap().pad_dirty = true;
            } else {
                let c = &self.streams[&s];
                self.write_pad(be_i, c.pump.as_ref().unwrap());
                self.post(be_i, op::SETPAD);
            }
        }
        self.switch_finish(s);
        // the test points: right after the acknowledgement (bit 2 set there), at the first client frames
        let ts = self.streams[&s].test_switched;
        let rd = self.streams[&s].pump.as_ref().map_or(0, |p| p.rd);
        if ts & 16 != 0 && ts & 32 == 0 {
            self.switch_route(s);
            if self.streams[&s].switching.is_some() {
                self.streams.get_mut(&s).unwrap().test_switched |= 32;
            }
        } else if ts & 2 != 0 && ts & 4 == 0 {
            self.streams.get_mut(&s).unwrap().test_switched |= 4;
            self.switch_route(s);
        } else if test_switch_at("data") && ts & 8 == 0 && rd > 0 {
            self.streams.get_mut(&s).unwrap().test_switched |= 8;
            self.switch_route(s);
        } else if test_switch_at("drained") && ts & 64 == 0 && rd > 0 && {
            // draining, everything the player wrote taken: the backend left
            // holds all that remains, the new one gets nothing
            let st = self.streams[&s].st;
            unsafe { (*st).state.load(Ordering::Acquire) == state::DRAINING && (*st).wpos.load(Ordering::Acquire) == rd }
        } {
            self.streams.get_mut(&s).unwrap().test_switched |= 64;
            self.switch_route(s);
        }
        if now >= self.streams[&s].next_switch_ns {
            self.switch_route(s);
            let n = self.next_switch();
            self.streams.get_mut(&s).unwrap().next_switch_ns = n;
        }
    }

    /// What each stream the core takes is waited on for, on purpose (`Stream::core_waits`,
    /// yse_shm.h): the player's plugin bounds a stream nothing reads only while it is 0.
    /// Written every tick from the state the streams' service left, so a wait that ends
    /// is 0 at the same tick
    fn publish_waits(&self) {
        for c in self.streams.values() {
            let mut w = 0;
            // the renderer route held until the renderer's latency is measured: no content
            // taken meanwhile (`service_render`), for as long as the renderer takes to say
            // when it plays (on the box 3.0 s at a Virtual Sound On)
            if c.rout.as_ref().is_some_and(|r| r.hold.is_some()) {
                w |= crate::shm::wait::RENDER_LATENCY;
            }
            let st = unsafe { &*c.st };
            if st.core_waits.load(Ordering::Relaxed) != w {
                st.core_waits.store(w, Ordering::Release);
            }
        }
    }

    /// the holder handed the stream over: continue where it is
    fn start_pump(&mut self, s: usize) {
        let be_i = self.slot(s).backend.load(Ordering::Acquire) as usize;
        if be_i >= MAX_BACKENDS {
            return;
        }
        let be = self.be(be_i);
        let c = self.streams.get_mut(&s).unwrap();
        let f = c.format();
        let fb = rd!(c.st, frame_bytes) as usize;
        let codec_v = if f.iec { f.codec } else if f.channels > 2 { codec::MULTI_CHANNEL_LPCM } else { codec::STEREO_PCM };
        // where the holder left the stream, consistent, or not yet: the pump
        // starts at the next tick (defaults would put the live generation's
        // latches behind it and tell c_e 0)
        let Some((c_e, generation, applied, shift)) = seq_read(unsafe { &(*be).cseq }, || (rd!(be, c_e), rd!(be, c_gen), rd!(be, latch_applied), rd!(be, hide_shift)))
        else {
            let now = now_raw_ns();
            if c.start_wait_ns == 0 {
                c.start_wait_ns = now;
            } else if now - c.start_wait_ns > 1_000_000_000 && !c.start_wait_said {
                c.start_wait_said = true;
                log!("stream {s}: backend {be_i}'s state not readable for 1 s: still waiting to take it");
            }
            return;
        };
        c.start_wait_ns = 0;
        c.start_wait_said = false;
        let mut p = Pump::new(fb, f.iec, f.format, f.channels as usize, f.rate, codec_v);
        p.rd = unsafe { (*c.st).rpos.load(Ordering::Acquire) };
        p.c_e = c_e;
        p.generation = generation;
        p.latch_done = unsafe { (*c.st).latch_done.load(Ordering::Acquire) };
        p.latch_applied = applied;
        // the live re-lands' shift in force where the holder left it (a core restarted
        // mid-stream): the told delay goes on counting it until the next landing
        p.hide_shift = shift;
        let mut out = BeOut::new(self.sess_map.ptr, be, fb);
        // insertions the holder left pending (it does not land): before the first audible sample
        let inp = c.input();
        let mut sum = 0i64;
        let mut q = applied.wrapping_add(1);
        while (p.latch_done.wrapping_sub(q) as i32) >= 0 {
            sum += inp.latch(q).insert;
            q = q.wrapping_add(1);
        }
        let resuming = p.rd > 0 && matches!(inp.state(), state::RUNNING | state::DRAINING);
        // the outstanding insertions, and the floor for a fresh stream, go in
        // through the same second half as a GEN latch, before the first sample
        out.commit(p.c_e, p.generation, p.latch_applied, None, p.hide_shift);
        p.pending_fill = Some((p.latch_done, Latch { kind: latch::GEN, generation: p.generation, wpos: p.rd, hide: 0, insert: sum, ..Default::default() }));
        if sum != 0 {
            c.stops_at_land = self.clock_stops;
            c.landing.landed_learning(&self.delta, self.last_page.map(|p| p.display_mode).unwrap_or(Landing::MODE_UNKNOWN), !self.route_switched);
            self.trim.reset();
        }
        if resuming && !f.iec {
            // the player played on while the holder carried it: its frames from here, at the
            // level they have (nothing faded in: the volume is the user's)
            log!("stream {s}: taken back at client frame {}", p.rd);
        } else if resuming {
            p.resync = true;
            log!("stream {s}: taken back at client frame {} (bitstream resumes at the next burst)", p.rd);
        }
        c.pump = Some(p);
        c.out = Some(out);
        c.claim_asked = false;
        c.cut_seen_ns = 0;
        c.last_applied = applied;
    }

    /// The lead the backends hold, from the lateness allowed now (it only grows): their start
    /// fill (the pipeline target) and the low water a carrier is padded under, rewritten on each
    /// backend in use; the holder reads them every tick. Not the start fill of a backend an HDMI
    /// copy plays on: the holder pads that one up to it whenever its core ring is empty, so the
    /// copy raises it itself once its frames are committed over it (`BeOut::follow_start`), as a
    /// stream's output does after the tick's writes (`starts_follow`: a bitstream is padded with
    /// pause bursts up to it below its low water). Raised here,
    /// the holder's next tick before the copy's write padded the copy up to it: silence in the
    /// programme, the copy that much further off its instant (the rig: a 15 ms tick, 5 ms past
    /// the lead, padded 5 ms, then 6 ms more for the lead it grew, 12 ms for the speed to walk out)
    fn relead(&mut self) {
        for i in 0..MAX_BACKENDS {
            if !matches!(self.hstate(i), bstate::PREPARED | bstate::RUNNING) {
                continue;
            }
            let be = self.be(i);
            let rate = rd!(be, rate);
            let dma = rd!(be, buffer_frames) as u64;
            if self.beside_on(i).is_none() && !self.streams.values().any(|c| c.out.as_ref().is_some_and(|o| o.be == be)) {
                wr!(be, Self::start_frames(&self.cfg, rate, dma), start_frames);
            }
            wr!(be, ((self.cfg.holder_tick_ns + self.cfg.holder_late_ns) * rate as u64).div_ceil(1_000_000_000).min(dma) as u32, low_frames);
        }
        if fault_relead_slow() {
            let t0 = now_raw_ns();
            std::thread::sleep(std::time::Duration::from_nanos(RELEAD_SLOW_TICKS * self.cfg.holder_tick_ns));
            log!("fault: the tick slept {:.3} ms after the lead grew ({RELEAD_SLOW_TICKS} holder ticks)", (now_raw_ns() - t0) as f64 / 1e6);
        }
    }

    /// After the tick's writes: each stream output's start fill to the lead's, once its frames
    /// committed reach it (`BeOut::follow_start`; `relead` leaves them to this)
    fn starts_follow(&self) {
        for c in self.streams.values() {
            let Some(out) = c.out.as_ref() else { continue };
            let start = Self::start_frames(&self.cfg, rd!(out.be, rate), rd!(out.be, buffer_frames) as u64);
            if let Some(was) = out.follow_start(start) {
                log!("stream {}: the holder's start fill {was} -> {start} frames, the frames committed over it", c.slot);
            }
        }
    }

    /// a backend's start fill: the pipeline target, within its DMA buffer (a pipeline longer than
    /// it keeps the rest in the core ring: a start fill past it would never be reached)
    pub(super) fn start_frames(cfg: &Config, rate: u32, dma: u64) -> u32 {
        Self::target_frames(cfg, rate).min(dma) as u32
    }

    /// The player's session open and its clock standing (`yse_render.stood`), on every render
    /// ring, from the page as it is now: a ring the player opens while paused has nothing
    /// written, as a sink kept open after a stop does, and only this tells the renderer which
    /// (the box 12-10, soak14: 13 rings opened inside Kodi's pauses handed the output to the
    /// TV's input). The page itself, not the clock's stop the core tracks (`clock_track`, which
    /// needs the clock to have run in the session): opened paused and not started yet, the
    /// player's stream waits for its clock all the same
    ///
    /// And the player's session itself (`yse_render.session`), said once a page is read: content
    /// on a ring with no session open is the player's own sounds (a menu's click), which a
    /// renderer with another input playing keeps that input for (binaurald took every click as
    /// the player's stream and closed the TV's input for it: about 60 cuts a minute in the TV's
    /// programme while the menus were used, the box 12-11)
    fn publish_stood(&self) {
        for c in self.streams.values() {
            if let Some(ro) = c.rout.as_ref() {
                say_page(ro, self.last_page);
            }
        }
    }

    /// The floor the renderer's output keeps (`yse_render.floor_us`), on every render ring:
    /// past its driver point at a write it holds the FIFO of the backend it plays on and the
    /// pipeline target (a core and a holder tick and the worst lateness of each measured), so
    /// the DMA has its frames before it runs dry. Only grows (the target does)
    fn publish_floor(&self) {
        let Some(out) = self.streams.values().find(|c| c.role == role::RENDER).and_then(|c| c.out.as_ref()) else { return };
        let be = out.be;
        let rate = rd!(be, rate).max(1) as f64;
        let m = unsafe { (*be).fifo_live_mframes.load(Ordering::Acquire) };
        let fifo = if m != 0 { m as f64 / 1000.0 } else { rd!(be, fifo_frames) as f64 };
        let target_ns = self.cfg.tick_ns + self.cfg.core_late_ns + self.cfg.holder_tick_ns + self.cfg.holder_late_ns;
        let floor_us = (fifo * 1e6 / rate + target_ns as f64 / 1e3).ceil() as u32;
        for c in self.streams.values() {
            if let Some(ro) = c.rout.as_ref() {
                ro.set_floor_us(floor_us);
            }
        }
    }

    /// The holder's silence fill under the renderer's own output (its DMA ran dry under it):
    /// every frame the renderer plays after it is heard that much later, so each renderer
    /// route's mapping steps by it, told to their fits as a step (`RenderOut::output_gap`).
    /// Told as it shows in the mapping, not when the holder counts it: a holder late past what
    /// its DMA holds leaves the timeline it published running past `x_end` (the last frame on
    /// the backend), where the renderer's told delay stands still while the time runs on, so
    /// its mapping moves by the run dry before the holder wakes to count it (`dry_frames`).
    /// On the rig, a holder tick 9 ms late (loaded): 0.69 ms shown, then more than
    /// `FIT_JUMP_NS`, then 4 ms later the count (267 frames); the fit had taken the first as
    /// a sample and restarted on the second as a new latency, its drift lost and the count
    /// told against the new line, and the told delay was 1.95 frames off 3 s later. What is
    /// told is the count since the renderer's output came, plus the run dry the timeline shows
    /// now (its driver point past `x_end` at the nominal rate); a count that turns out under
    /// what was shown is told back (the told gap signed). Called at the tick's start and again
    /// right before each read of a mapping, so what is told is never behind what it shows
    fn render_out_gaps(&mut self) {
        let Some((i, st)) = self.streams.values().find(|c| c.role == role::RENDER).and_then(|c| c.out.as_ref().map(|o| (o, c.st))).map(|(o, st)| {
            let base = unsafe { std::ptr::addr_of!((*self.sess).be) } as usize;
            ((o.be as usize - base) / std::mem::size_of::<Backend>(), st)
        }) else {
            self.render_dry = None;
            return;
        };
        let frames = unsafe { (*self.sess).dry_frames[i].load(Ordering::Acquire) };
        let showing = crate::timeline::Snapshot::read(unsafe { &*st }).map_or(0.0, |t| Self::dry_showing(&t, now_raw_ns()));
        let Some((_, base, told)) = self.render_dry.filter(|l| l.0 == i) else {
            // what ran dry before is in the mapping the fits already have
            self.render_dry = Some((i, frames, showing));
            return;
        };
        let shown = frames.saturating_sub(base) as f64 + showing;
        self.render_dry = Some((i, base, shown));
        let d = shown - told;
        if d != 0.0 {
            for c in self.streams.values_mut() {
                if let Some(ro) = c.rout.as_mut() {
                    ro.output_gap(d * ro.npf);
                }
            }
        }
    }

    /// The run dry a timeline shows at `t`, frames: its driver point at the nominal rate past
    /// `x_end` (the last frame on the backend: past it only the hardware's silence fill plays),
    /// which the holder has not counted yet (counting it, it publishes the timeline again)
    fn dry_showing(t: &crate::timeline::Snapshot, now: u64) -> f64 {
        if !t.running || t.ns_per_frame <= 0.0 || t.x_end == i64::MAX || now <= t.t0_ns {
            return 0.0;
        }
        (t.x0 as f64 + (now - t.t0_ns) as f64 / t.ns_per_frame - t.x_end as f64).max(0.0)
    }

    /// the backend the renderer's own output (role RENDER) plays on, and
    /// whether the clock trim reaches it: the renderer route's clock master
    /// when it plays through the engine (None: its output is a device of its
    /// own, a USB DAC)
    pub(super) fn render_out_reach(&self) -> Option<bool> {
        let hdmi = self.cfg.pcms.hdmi.as_deref().unwrap_or_default();
        let c = self.streams.values().find(|c| c.role == role::RENDER && c.out.is_some())?;
        let be = c.out.as_ref()?.be;
        let role = if name_is(&rd!(be, pcm), hdmi) { Role::Hdmi } else { Role::Surround71 };
        Some(crate::trim::reaches(self.cfg.family, role))
    }

    /// the trim follows the backend the stream is on: reached or not, from nominal
    fn trim_route(&mut self, i: usize) {
        let hdmi = self.cfg.pcms.hdmi.as_deref().unwrap_or_default();
        let role = if name_is(&rd!(self.be(i), pcm), hdmi) { Role::Hdmi } else { Role::Surround71 };
        self.trim.route(crate::trim::reaches(self.cfg.family, role));
    }

    /// a held carrier ends with the player session (page), never on a timer
    /// The renderer route's programme has ended: a player stream on it drained (draining, all
    /// its frames taken, released to the renderer and read by it), and none plays since. It
    /// stays ended through the drained stream's stop, prepare (nothing written) and close, and
    /// with no stream on the route; a stream on it running, paused, or prepared with frames
    /// written (a new programme) is not the end, nor a seek's drop and prepare from playing (it
    /// was not ended then). The holder then says the renderer's output running
    /// dry as the programme's end, not as a defect: the rig (12-06), the vs_pause deepen tests'
    /// stand-in, which writes what it reads, read the player's last frame (168000 of 168000),
    /// every frame of it played, and its output ran dry after the last one, a DEFECT in every run
    fn publish_render_input_ended(&mut self) {
        for c in self.streams.values().filter(|c| c.rout.is_some()) {
            let inp = c.input();
            match inp.state() {
                state::DRAINING => {
                    let (Some(p), Some(ro)) = (c.pump.as_ref(), c.rout.as_ref()) else {
                        self.render_ended = false;
                        break;
                    };
                    let drained = p.rd == inp.wpos() && ro.released() == ro.core_w && ro.read_pos() >= ro.released();
                    // one still draining holds the programme open
                    self.render_ended = drained;
                    if !drained {
                        break;
                    }
                }
                // stopped, closed, or prepared again with nothing written (the drained
                // player's prepare after its drain, the rig 12-06 under load: the next dry run
                // said as a DEFECT): no programme since
                state::SETUP | state::CLOSED => {}
                state::PREPARED if inp.wpos() == 0 => {}
                _ => {
                    self.render_ended = false;
                    break;
                }
            }
        }
        unsafe { (*self.sess).render_input_ended.store(self.render_ended as u32, Ordering::Release) };
    }

    fn carriers_housekeeping(&mut self) {
        let Some(p) = self.last_page else { return };
        if p.session_active {
            self.session_seen = true;
            return;
        }
        if std::mem::replace(&mut self.session_seen, false) {
            // the session's end: the clock back to nominal
            self.trim.reset();
            self.route_switched = false;
            // and the lead back to what is configured: the next session's grows only from what
            // happens while it plays (the holder's measure of it starts again too)
            if (self.cfg.core_late_ns, self.cfg.holder_late_ns) != (self.late_allowed0, self.holder_late0) {
                log!(
                    "the player session ended: the lead back to its configured {:.3} ms (was {:.3})",
                    (self.cfg.tick_ns + self.late_allowed0 + self.cfg.holder_tick_ns + self.holder_late0) as f64 / 1e6,
                    (self.cfg.tick_ns + self.cfg.core_late_ns + self.cfg.holder_tick_ns + self.cfg.holder_late_ns) as f64 / 1e6
                );
                (self.cfg.core_late_ns, self.cfg.holder_late_ns) = (self.late_allowed0, self.holder_late0);
                self.relead();
            }
            unsafe { (*self.sess).core_late_play_ns.store(0, Ordering::Relaxed) };
            unsafe { (*self.sess).late_play_reset.fetch_add(1, Ordering::Release) };
        }
        for i in 0..MAX_BACKENDS {
            if !self.busy(i) && matches!(self.hstate(i), bstate::PREPARED | bstate::RUNNING) && self.carriers(i).is_none() && !self.followed(i) {
                self.post(i, op::CLOSE);
                if self.cfg.verbose {
                    log!("backend {i}: player session over, carrier released");
                }
            }
        }
    }

    fn read_page(&mut self, now: u64) {
        if self.page.is_none()
            && let Some(path) = &self.cfg.page
                && now - self.page_tried_ns > 200_000_000
            {
                self.page_tried_ns = now;
                self.page = Page::open(path);
            }
        if let Some(p) = &self.page {
            self.last_page = p.read().or(self.last_page);
            if let Some(q) = self.last_page
                && q.pub_count != self.vblank_pub
                && q.picture.t_vblank_mono_ns != 0
                && q.picture.clock_speed > 0.0
            {
                self.vblank_pub = q.pub_count;
                let v = (q.picture.t_vblank_mono_ns - q.picture.pair_mono_ns + q.picture.pair_raw_ns) as f64;
                if self.vblanks.back().is_none_or(|&b| v > b) {
                    self.vblanks.push_back(v);
                    if self.vblanks.len() > 24 {
                        self.vblanks.pop_front();
                    }
                }
            }
            if let Some((seq, _, _, _, _)) = p.start()
                && !self.start_primed
            {
                // a fresh core (a restart) sees the player's last request: one
                // already answered is not answered again (on the box a restarted
                // core said "timed start 21" for a request of minutes before)
                self.start_primed = true;
                if seq != 0 && self.start_prior == Some(seq) {
                    self.start_seen = seq;
                    log!("timed start {seq}: answered before this core started: not taken again");
                }
            }
            if let Some((seq, kind, _frame, grid, offset)) = p.start()
                && seq != 0
                && seq != self.start_seen
            {
                self.start_seen = seq;
                self.start_req = Some((seq, kind));
                self.start_grid = grid;
                self.start_offset = offset;
            }
        }
        self.clock_track();
    }

    /// the display's refresh period from the last pictures' vblanks: the
    /// largest period every interval is a whole number of (3:2 pulldown's 33
    /// and 50 ms give 16.7); None without enough pictures
    fn refresh_ns(&self) -> Option<f64> {
        // the vblank gaps in an array (24 vblanks kept: 23 gaps), no Vec on the tick (Y6)
        let mut a = [0f64; 24];
        let mut n = 0;
        for x in self.vblanks.iter().zip(self.vblanks.iter().skip(1)).map(|(a, b)| b - a).filter(|&x| x > 2e6 && x < 200e6) {
            if n < a.len() {
                a[n] = x;
                n += 1;
            }
        }
        let d = &a[..n];
        if d.len() < 4 {
            return None;
        }
        let min = d.iter().cloned().fold(f64::MAX, f64::min);
        (1..=6).map(|k| min / k as f64).find(|&p| p > 3e6 && d.iter().all(|&x| (x / p - (x / p).round()).abs() * p < 0.6e6))
    }

    /// the timed start's anchor on the display's grid: the first instant at
    /// or after `at` the stopped clock's instant is a whole number of
    /// refreshes before (Kodi puts the clock's stop on at_ns; off the grid,
    /// the picture's phase moves by the remainder: +14 to -18 ms on 29d)
    fn on_grid(&self, at: u64) -> u64 {
        match self.grid() {
            (Some(g), Some(p)) => at + Self::to_grid(at, g, p),
            _ => at,
        }
    }

    /// the grid the anchor lands on: the player's (page proto 3: its genlock
    /// phase, seeks and starts included), else the stopped clock's instant
    /// and the refresh the pictures show
    fn grid(&self) -> (Option<u64>, Option<f64>) {
        match self.start_grid {
            Some((g, p)) => (Some(g.max(0) as u64), Some(p as f64)),
            None => (self.clock_stop_exact.or(self.clock_stop.map(|c| c.0)), self.refresh_ns()),
        }
    }

    /// ns from `t` to the next instant at or after it on the grid (g + k p)
    fn to_grid(t: u64, g: u64, p: f64) -> u64 {
        let d = t as f64 - g as f64;
        let rem = d.rem_euclid(p);
        if rem < 1.0 { 0 } else { (p - rem).round() as u64 }
    }

    /// the timed start's answer (yse_shm.h), written whole: tmp, then rename
    fn start_write(&self, a: &crate::shm::StartAnswer) {
        let Some(path) = &self.cfg.start_file else { return };
        let tmp = path.with_extension("tmp");
        let b = unsafe { std::slice::from_raw_parts(a as *const crate::shm::StartAnswer as *const u8, std::mem::size_of::<crate::shm::StartAnswer>()) };
        let t0 = now_raw_ns();
        if std::fs::write(&tmp, b).and_then(|_| std::fs::rename(&tmp, path)).is_err() {
            log!("the timed start's answer could not be written to {}", path.display());
        }
        // written on the tick: a file system that blocks it (not the box's
        // tmpfs /run) delays the answer and every stream with it
        let took = now_raw_ns().saturating_sub(t0);
        if took > 1_000_000 {
            log!("the timed start's answer took {:.3} ms to write to {}", took as f64 / 1e6, path.display());
        }
    }

    /// the seq of the answer file as it is (an earlier core's answer), if any
    fn answered_seq(&self) -> Option<u32> {
        let path = self.cfg.start_file.as_ref()?;
        let b = std::fs::read(path).ok()?;
        if b.len() < std::mem::size_of::<crate::shm::StartAnswer>() {
            return None;
        }
        let a: crate::shm::StartAnswer = unsafe { std::ptr::read_unaligned(b.as_ptr() as *const crate::shm::StartAnswer) };
        (a.magic == crate::shm::START_MAGIC).then_some(a.seq)
    }

    fn start_blank(&self, seq: u32) -> crate::shm::StartAnswer {
        crate::shm::StartAnswer { magic: crate::shm::START_MAGIC, proto: crate::shm::START_PROTO, seq, leadin_cfg_ms: self.cfg.lead_in_ms, ..Default::default() }
    }

    /// The timed start of a stream (SPOT: a film's start, a seek, a saved spot): the player
    /// asks with its clock stopped, before it writes the new content; the engine answers the
    /// instant its clock is to read its start value (at_ns), on the display's grid when the
    /// player gives one, and tells each player stream to play its next content start (its
    /// generation's first write, or the first after the page's flush mark) at at_ns plus the
    /// request's offset (yse_stream spot_*): the plugin puts the carrier ahead of it up to
    /// there (a SPOT latch), so nothing of the programme moves and the player fills nothing.
    /// The earliest such instant: where a frame written now goes (the stream's timeline: e
    /// less the driver point, the latches not yet in it, the next cut's H) and the player's
    /// path to its first write (`spot_margin_ns`). No player stream open: no answer, the
    /// player starts as it would
    fn spot_start(&mut self, seq: u32, now: u64) {
        // a request before the last one was answered replaces it
        if let Some(w) = self.spot_wait.take() {
            log!("timed start {}: replaced by {seq} before it was answered", w.seq);
        }
        // (the first frame before the clock's start is not one the player can be asked for: its
        // clock reads the start value at at_ns, before which it shows nothing; played from the
        // clock's start, and said)
        if self.start_offset < 0 {
            log!("timed start {seq}: its offset {:.3} ms is before the clock's start: the first frame at the clock's start", self.start_offset as f64 / 1e6);
        }
        let offset = self.start_offset.max(0) as u64;
        let mut ready = 0u64;
        let mut takers = [0usize; crate::shm::MAX_STREAMS];
        let mut n = 0;
        let mut on_renderer = 0;
        let mut kept = 0;
        for (&s, c) in self.streams.iter_mut() {
            if c.role != role::PLAYER || n == takers.len() {
                continue;
            }
            let st = unsafe { &*c.st };
            let ps = st.state.load(Ordering::Acquire);
            if !matches!(ps, state::PREPARED | state::RUNNING | state::PAUSED) {
                continue;
            }
            takers[n] = s;
            n += 1;
            // On the renderer route the renderer plays from where its latency puts it, known
            // only once it reads again after a cut: the core cuts the stream now (what it
            // held goes, the renderer starts over) and answers once that latency is measured
            // (`spot_wait_tick`); the player's own cut before its first frame then cuts
            // nothing more (`Pump::precut`)
            if Self::spot_precut(s, c) {
                on_renderer += 1;
                kept += c.rout.as_ref().is_some_and(|r| r.kept_cut) as usize;
                continue;
            }
            // where a frame written now goes: the timeline (e less the driver point), the
            // latches not yet in it, and the H the next cut lands (the player's sink may
            // start its content with one: its prepare after the stream ran dry, or the
            // page's flush mark)
            let mut ahead = 0.0;
            let mut npf = 1e9 / rd!(c.st, rate).max(1) as f64;
            if let Some(tl) = crate::timeline::Snapshot::read(st) {
                let inp = c.input();
                let mut pending = 0i64;
                let mut q = tl.latch_applied.wrapping_add(1);
                while (inp.latch_seq().wrapping_sub(q) as i32) >= 0 {
                    pending += inp.latch(q).insert;
                    q = q.wrapping_add(1);
                }
                ahead = (tl.e as f64 - tl.x_at(now)).max(0.0) + pending.max(0) as f64;
                npf = tl.ns_per_frame;
            }
            ahead += st.hide_next.load(Ordering::Acquire).max(0) as f64;
            ready = ready.max(now + (ahead * npf) as u64 + self.cfg.spot_margin_ns);
        }
        if n == 0 {
            log!("timed start {seq}: a start with no player stream open on the engine: no answer, the player starts as it would");
            return;
        }
        let w = SpotWait { seq, since: now, offset, direct_ready: ready, takers, n };
        if on_renderer > 0 && kept == on_renderer {
            log!("timed start {seq}: a start on the renderer route: cut there, the renderer keeping its latency: answered once the cut's hold is in place");
            self.spot_wait = Some(w);
            return;
        }
        if on_renderer > 0 {
            log!("timed start {seq}: a start on the renderer route: cut there, answered once the renderer's latency is measured again");
            self.spot_wait = Some(w);
            return;
        }
        self.spot_answer(w, ready, now);
    }

    /// The core's cut of a player stream on the renderer route for a timed start: as the
    /// player's FLUSH at its client frame now, what it had written and not released goes,
    /// the renderer starts over and lands the H in force; the hold that follows the cut is
    /// the timed start's (`Hold::spot`). False for a stream not on the renderer route
    fn spot_precut(s: usize, c: &mut Ctx) -> bool {
        let inp = c.input();
        let (Some(pump), Some(ro)) = (c.pump.as_mut(), c.rout.as_mut()) else { return false };
        if ro.orphan {
            return false;
        }
        if !pump.precut {
            let w = inp.wpos();
            let h = inp.latch(pump.latch_applied).hide;
            pump.skip_to = None;
            if w > pump.rd {
                pump.apply_insert(-((w - pump.rd) as i64), ro);
            }
            pump.rd = pump.rd.max(w);
            pump.c_e = pump.rd;
            pump.hide_shift = 0;
            crate::pump::Output::commit(ro, pump.c_e, pump.generation, pump.latch_applied, Some(crate::pump::Output::written(ro)), 0);
            pump.stats.cuts += 1;
            pump.pending_fill = Some((pump.latch_done, Latch { kind: latch::FLUSH, generation: pump.generation, wpos: pump.rd, hide: h, insert: h, ..Default::default() }));
            pump.precut = true;
            // a seek's hold still waiting for its content (a renderer keeping its latency: fed
            // silence while Kodi caches) gives way to the timed start's own, made after this cut
            if ro.hold.is_some_and(|h| !h.spot) {
                ro.end_hold_for_latch();
            }
            if ro.kept_cut {
                log!("stream {s}: the timed start's cut at client frame {}: the renderer keeps its latency", pump.rd);
            } else {
                log!("stream {s}: the timed start's cut at client frame {}: the renderer starts over", pump.rd);
            }
        }
        pump.spot_answered = false;
        true
    }

    /// A SPOT waiting for the renderer route: answered once every renderer-route player
    /// stream's hold has the renderer's latency measured again; given up (no answer, the
    /// player starts as it would) past the player's wait for an answer
    fn spot_wait_tick(&mut self, now: u64) {
        let Some(w) = self.spot_wait else { return };
        let mut ready = w.direct_ready;
        let mut measured = true;
        for &s in &w.takers[..w.n] {
            let Some(c) = self.streams.get(&s) else { continue };
            let (Some(pump), Some(ro)) = (c.pump.as_ref(), c.rout.as_ref()) else { continue };
            if !pump.precut {
                continue;
            }
            match (ro.hold, ro.landing_off().filter(|_| !ro.cut_blocks())) {
                // the next frame written to the ring is heard at off + k npf
                (Some(h), Some(off)) if h.spot => {
                    let heard = (off + ro.core_w as f64 * ro.npf).max(now as f64) as u64;
                    ready = ready.max(heard + self.cfg.spot_margin_ns);
                }
                _ => measured = false,
            }
        }
        let wait_ns = self.cfg.lead_in_ms as u64 * 1_000_000;
        if !measured {
            if now.saturating_sub(w.since) + self.cfg.spot_margin_ns > wait_ns {
                log!(
                    "DEFECT timed start {}: the renderer's latency not measured again within {:.0} ms of the request: no answer, the player starts as it would",
                    w.seq,
                    now.saturating_sub(w.since) as f64 / 1e6
                );
                // (its cut's hold made or not yet: one made after this from the cut it asked is no
                // timed start's either, never waiting for an answer that does not come: on the box
                // 12-09 01:07 a hold made 1.5 s later as one held Kodi's write 22 s)
                for &s in &w.takers[..w.n] {
                    if let Some(c) = self.streams.get_mut(&s)
                        && let (Some(pump), Some(ro)) = (c.pump.as_mut(), c.rout.as_mut())
                    {
                        pump.precut = false;
                        if let Some(h) = ro.hold.as_mut() {
                            h.spot = false;
                        }
                    }
                }
                self.spot_wait = None;
            }
            return;
        }
        self.spot_wait = None;
        self.spot_answer(w, ready, now);
    }

    /// The SPOT's answer: the clock's start instant no earlier than every stream's `ready`,
    /// on the player's grid; every taker told its next content start plays at it plus the
    /// offset (the renderer route's hold put on it)
    fn spot_answer(&mut self, w: SpotWait, ready: u64, now: u64) {
        let (seq, offset) = (w.seq, w.offset);
        // the clock's start instant: the first frame `offset` after it, on the player's grid
        let earliest = ready.saturating_sub(offset).max(now);
        let at = match self.start_grid {
            Some((g, p)) => earliest + Self::to_grid(earliest, g.max(0) as u64, p as f64),
            None => earliest,
        };
        let first = at + offset;
        for &s in &w.takers[..w.n] {
            let Some(c) = self.streams.get_mut(&s) else { continue };
            let st = c.st;
            let inp = c.input();
            if let (Some(pump), Some(ro)) = (c.pump.as_mut(), c.rout.as_mut())
                && pump.precut
                && let Some(h) = ro.hold.as_mut()
            {
                // told as heard: the H hidden (the plugin's told delay is H less than heard)
                let hide = inp.latch(pump.latch_applied).hide.max(0) as f64;
                h.t0 = (first as f64 + hide * ro.npf) as u64;
                h.c_sw = pump.c_e;
                h.applied = pump.latch_applied;
                pump.spot_answered = true;
            }
            // (a seqlock, as the cut records: 0 while the fields change, the request's seq once
            // they are whole; the plugin reads the seq again after them, `spot_armed`)
            unsafe {
                (*st).spot_seq.store(0, Ordering::Relaxed);
                std::sync::atomic::fence(Ordering::Release);
                std::ptr::write_volatile(&mut (*st).spot_pub_ns, now);
                std::ptr::write_volatile(&mut (*st).spot_at_ns, first as i64);
                (*st).spot_seq.store(seq, Ordering::Release);
            }
        }
        let a = crate::shm::StartAnswer { at_ns: at as i64, ..self.start_blank(seq) };
        self.start_write(&a);
        log!(
            "timed start {seq}: a start: the clock's start in {:.2} ms{}, the first frame {:.2} ms after it, for {} stream(s) (where a frame goes now, and {:.1} ms for the player's first write; asked {:.1} ms ago)",
            (at - now) as f64 / 1e6,
            std::fmt::from_fn(|f| match self.start_grid {
                Some((_, p)) => write!(f, " (on the display's grid, refresh {:.3} ms)", p as f64 / 1e6),
                None => Ok(()),
            }),
            offset as f64 / 1e6,
            w.n,
            self.cfg.spot_margin_ns as f64 / 1e6,
            now.saturating_sub(w.since) as f64 / 1e6
        );
    }

    /// after the streams' service: a request no held stream took is answered
    /// with no lead-in, its anchor now (the player un-pauses as it would)
    fn start_finish(&mut self, now: u64) {
        self.spot_wait_tick(now);
        let taken = self.streams.values_mut().find_map(|c| c.start_answer.take());
        if let Some(a) = taken.or(self.start_answer.take()) {
            self.start_write(&a);
        } else if let Some((seq, kind)) = self.start_req {
            if kind == crate::shm::start::UNPAUSE {
                let at = self.on_grid(now);
                let a = crate::shm::StartAnswer { at_ns: at as i64, ..self.start_blank(seq) };
                self.start_write(&a);
                match self.grid() {
                    (Some(g), Some(p)) => log!(
                        "timed start {seq}: un-pause with no stream held: no lead-in, at the display's next refresh: +{:.2} ms (grid {g}, refresh {:.3} ms)",
                        (at - now) as f64 / 1e6,
                        p / 1e6
                    ),
                    _ => log!("timed start {seq}: un-pause with no stream held: no lead-in, now (no display grid known)"),
                }
            } else if kind == crate::shm::start::SPOT {
                self.spot_start(seq, now);
            } else {
                log!("timed start {seq}: kind {kind} not taken: no answer, the player starts as it would");
            }
        }
        self.start_req = None;
    }

    /// the clock's stop and restart, as the page's publishes show them: a
    /// stop is a publish with speed 0 (Kodi's SetSpeed: its clock's frozen
    /// value and the instant), a restart the next publish with a speed, its
    /// instant taken back from the clock it read to where it left the frozen
    /// value (a restart's own publish or a later frame's give the same)
    fn clock_track(&mut self) {
        let Some(p) = self.last_page else { return };
        let c = p.picture;
        let key = (p.pub_count, p.generation, c.clock_raw_ns, c.clock_speed.to_bits());
        if key == self.clock_pub {
            return;
        }
        self.clock_pub = key;
        if !p.session_active {
            self.clock_stop = None;
            self.clock_ran = false;
            return;
        }
        if c.clock_speed == 0.0 && c.clock_raw_ns > 0 {
            if self.clock_stop.is_none() && self.clock_ran {
                self.clock_stop = Some((c.clock_raw_ns as u64, c.clock_us, p.generation));
                self.clock_stops += 1;
                // where the stopped value lay on the running clock (the
                // display's phase the timed start must keep)
                self.clock_stop_exact = self.clock_last_run.map(|(raw, us, sp)| (raw as f64 + (c.clock_us - us) as f64 * 1000.0 / sp).max(0.0) as u64);
                if self.cfg.verbose {
                    log!("the player's clock stopped at {} (clock {} us)", c.clock_raw_ns, c.clock_us);
                }
            }
        } else if c.clock_speed > 0.0 && c.clock_raw_ns > 0 {
            self.clock_ran = true;
            self.clock_last_run = Some((c.clock_raw_ns, c.clock_us, c.clock_speed));
            if let Some((t0, f, g)) = self.clock_stop.take() {
                // Kodi's SetSpeed publish (the generation moved) stamps the
                // restart itself. A frame's publish only reads the clock, so
                // the restart is taken back from where it left the frozen
                // value: not across a seek, whose clock jumped (on the box the
                // releases after a seek landed 203 to 320 ms late)
                let raw = c.clock_raw_ns as f64;
                let t = if p.generation != g { raw } else { raw - (c.clock_us - f) as f64 * 1000.0 / c.clock_speed };
                self.clock_restart_ns = t.clamp(t0 as f64, raw) as u64;
                if self.cfg.verbose {
                    log!("the player's clock restarted at {} ({:.3} ms stopped)", self.clock_restart_ns, (self.clock_restart_ns - t0) as f64 / 1e6);
                }
            }
        }
    }

    /// δ_drv: the driver's start of the latest frame on screen against the
    /// instant Kodi's clock reaches its pts (picprobe), beside Kodi's δ
    fn report_delta_drv(&mut self) {
        let (Some(pic), Some(p)) = (&self.pic, &self.last_page) else { return };
        // only from a page Kodi published since the last report, with its
        // clock running: in a pause the picture is frozen against a clock
        // that moves on (+10178 and +30990 ms logged on the box)
        if p.picture.clock_speed <= 0.0 || p.pub_count == self.drv_pub {
            return;
        }
        self.drv_pub = p.pub_count;
        let Some((t_pic, pts90)) = pic.lock().ok().and_then(|g| *g) else { return };
        let c = &p.picture;
        if let Some(d) = crate::picprobe::delta_drv_ns(t_pic, pts90, c.clock_raw_ns, c.clock_us, c.clock_speed) {
            let us = crate::picprobe::kodi_us(pts90, c.clock_us);
            // the page's clock sample and the picture's start with it (raw ns): a value
            // far off (-1708 ms on the box, in a timed start's lead-in) is read from them
            let at = format!(
                "the page's clock {} us at {} raw, speed {:.3}, that stamp {:.1} ms before now; the picture started at {} raw",
                c.clock_us,
                c.clock_raw_ns,
                c.clock_speed,
                (now_raw_ns() as f64 - c.clock_raw_ns as f64) / 1e6,
                t_pic
            );
            match c.delta_ns() {
                Some(k) => log!("delta_drv {:.3} ms (driver picture start of pts {us} us against Kodi's clock); Kodi's delta {:.3} ms, difference {:.3} ms; {at}", d / 1e6, k / 1e6, (d - k) / 1e6),
                None => log!("delta_drv {:.3} ms (driver picture start of pts {us} us against Kodi's clock); {at}", d / 1e6),
            }
        }
    }

    /// the renderer route's correction, as the last residual left it
    fn report_render(&self, c: &Ctx) {
        let (Some(ro), Some(r)) = (c.rout.as_ref(), c.landing.last_residual_ns) else { return };
        let d = ro.displacement_ns().unwrap_or(0.0);
        let by = if self.render_by_trim == Some(true) && self.trim.active() {
            let (rate, drift) = self.trim.state();
            format!("the clock trim: its output's clock {:+.1} ppm, the kernel at {:+.1} ppm", -drift * 1e6, rate * 1e6)
        } else if c.beside.as_ref().is_some_and(|b| b.asks_rate()) {
            let (applied, drift) = ro.speed.state();
            format!("the renderer's rate, the HDMI copy's to ask: its output's clock {:+.1} ppm, applied {:+.1} ppm", -drift * 1e6, applied * 1e6)
        } else {
            let (applied, drift) = ro.speed.state();
            format!("the renderer's rate: its output's clock {:+.1} ppm, asked {:+.1} ppm, applied {:+.1} ppm", -drift * 1e6, ro.speed.ask * 1e6, applied * 1e6)
        };
        log!("stream {}: renderer route: the picture's residual {:+.3} ms, the audio displaced {:+.3} ms, the lead left {:+.3} ms; by {by}", c.slot, r / 1e6, d / 1e6, (r - d) / 1e6);
    }

    /// The ticks' lateness histograms and the holder's defects, while streams play (and
    /// once more when they stop), to the log and the status file beside the renderer's
    fn report_lateness(&mut self) {
        let playing = !self.streams.is_empty();
        if !playing && !std::mem::take(&mut self.lateness_told) {
            return;
        }
        self.lateness_told = playing;
        let s = unsafe { &*self.sess };
        let line = |name: &str, l: &crate::shm::Lat| format!("{name}: {}", l.summary());
        let lines = [line("holder lateness", &s.holder_late), line("holder run", &s.holder_run), line("core lateness", &s.core_late), line("core run", &s.core_run)];
        let mut defects = String::new();
        for i in 0..MAX_BACKENDS {
            let (de, df, cf) = (s.dry_events[i].load(Ordering::Relaxed), s.dry_frames[i].load(Ordering::Relaxed), s.cover_frames[i].load(Ordering::Relaxed));
            if de + cf > 0 {
                defects += &format!("; backend {i}: ran dry {de} time(s), {df} frames, {cf} frames carried for a gone core");
            }
        }
        let lead_ms = (self.cfg.tick_ns + self.cfg.core_late_ns + self.cfg.holder_tick_ns + self.cfg.holder_late_ns) as f64 / 1e6;
        let base_ms = (self.cfg.tick_ns + self.late_allowed0 + self.cfg.holder_tick_ns + self.holder_late0) as f64 / 1e6;
        log!("lead {lead_ms:.3} ms ({:+.3} ms over the configured {base_ms:.3}); {}{}", lead_ms - base_ms, lines.join("; "), if defects.is_empty() { "; no defects".to_string() } else { defects.clone() });
        if let Some(dir) = self.cfg.renderer_file.as_ref().and_then(|f| f.parent()) {
            let body = format!(
                "{{\"lead_ms\": {lead_ms:.3}, \"lead_added_ms\": {:.3}, \"holder_late\": \"{}\", \"holder_run\": \"{}\", \"core_late\": \"{}\", \"core_run\": \"{}\", \"defects\": \"{}\"}}\n",
                lead_ms - base_ms,
                s.holder_late.summary(),
                s.holder_run.summary(),
                s.core_late.summary(),
                s.core_run.summary(),
                defects.trim_start_matches("; ")
            );
            crate::log::write_file_later(dir.join("lateness"), body);
        }
    }

    fn report(&mut self, now: u64) {
        // not verbose: δ_drv and each stream's landing (the settled δ) every
        // INFO_REPORT_NS, at info level
        if !self.cfg.verbose {
            if now - self.last_report_ns < INFO_REPORT_NS {
                return;
            }
            self.last_report_ns = now;
            self.report_delta_drv();
            self.report_lateness();
            for c in self.streams.values() {
                if c.pump.is_some() {
                    match c.landing.phase {
                        Phase::Idle => {}
                        Phase::Landed { delta_used_ns, .. } => log!("stream {}: landed with delta_prev {:.3} ms", c.slot, delta_used_ns / 1e6),
                        Phase::Settled { delta_ns, delta_used_ns, .. } => log!("stream {}: settled at delta {:.3} ms (landed with delta_prev {:.3} ms)", c.slot, delta_ns / 1e6, delta_used_ns / 1e6),
                    }
                    self.report_render(c);
                }
            }
            return;
        }
        if now - self.last_report_ns < 1_000_000_000 {
            return;
        }
        self.last_report_ns = now;
        self.report_delta_drv();
        self.report_lateness();
        log!(
            "tick lateness: max {:.3} ms over {} ticks, {} over the allowed {:.3} ms; a tick ran at most {:.3} ms; the target allows for {:.3} ms",
            self.late_max_ns as f64 / 1e6,
            self.ticks,
            self.late_over,
            self.late_allowed0 as f64 / 1e6,
            self.tick_run_max_ns as f64 / 1e6,
            self.cfg.core_late_ns as f64 / 1e6
        );
        for c in self.streams.values() {
            if let Some(p) = &c.pump {
                let ph = match c.landing.phase {
                    Phase::Idle => "idle".to_string(),
                    Phase::Landed { delta_used_ns, .. } => format!("landed with delta_prev {:.3} ms", delta_used_ns / 1e6),
                    Phase::Settled { delta_ns, .. } => format!("settled at delta {:.3} ms", delta_ns / 1e6),
                };
                log!("stream {}: rd {} c_e {} generation {} latches {} {}, {:?}", c.slot, p.rd, p.c_e, p.generation, p.latch_applied, ph, p.stats);
                if let Some(ro) = &c.rout {
                    let heard = ro.heard_at(now);
                    log!(
                        "stream {}: renderer route: written {} released {} read {} heard {:?} (fit {:?}, cut pending {}), held {:?} frames",
                        c.slot,
                        ro.core_w,
                        ro.released(),
                        ro.read_pos(),
                        heard.map(|x| x.round()),
                        ro.fit,
                        ro.cut_pending,
                        heard.map(|x| (ro.core_w as f64 - x).round())
                    );
                }
                self.report_render(c);
            }
        }
    }

    pub fn run(&mut self) -> io::Result<()> {
        self.probe_caps();
        // the timed start's configured lead-in, before any request
        if self.cfg.start_file.is_some() {
            // what an earlier core answered, read before the blank replaces it
            self.start_prior = self.answered_seq();
            self.start_write(&self.start_blank(0));
        }
        let mut next = now_mono_ns();
        loop {
            if QUIT.load(Ordering::Relaxed) {
                log!("exit (SIGTERM)");
                return Ok(());
            }
            let woke = now_mono_ns();
            // lateness as the frames see it: how much longer than a tick since
            // the last tick started (a tick preempted midway, then a schedule
            // that skips ahead, shows here and not against `next`)
            let late = if self.last_woke == 0 { 0 } else { (woke - self.last_woke).saturating_sub(self.cfg.tick_ns) }.max(woke.saturating_sub(next));
            self.last_woke = woke;
            self.ticks += 1;
            self.late_max_ns = self.late_max_ns.max(late);
            if late > self.late_allowed0 {
                self.late_over += 1;
            }
            // The pipeline target allows for the core's lateness: never less
            // than measured while streams play. A tick later than allowed ran
            // the DMA dry (the holder's carrier played ahead of frames already
            // told); from here the target covers it
            // SAFETY: the session is mapped for the engine's life; the core is the only writer
            unsafe { (*self.sess).core_late.add(late) };
            // the lead is sized from what happens while a stream plays (a player's or the
            // renderer's, running): never a tick at the boot or with nothing playing
            let playing = self.streams.values().any(|c| c.input().state() == state::RUNNING);
            // and a pause hold's release (the holder's hold_margin): its worst while playing
            // SAFETY: as above
            if playing && late > unsafe { (*self.sess).core_late_play_ns.load(Ordering::Relaxed) } {
                unsafe { (*self.sess).core_late_play_ns.store(late, Ordering::Relaxed) };
            }
            if late > self.cfg.core_late_ns && playing {
                log!(
                    "a tick {:.3} ms late (the slowest tick's own work so far {:.3} ms): the pipeline target now allows for it, {:.3} ms",
                    late as f64 / 1e6,
                    self.tick_run_max_ns as f64 / 1e6,
                    (self.cfg.tick_ns + late + self.cfg.holder_tick_ns + self.cfg.holder_late_ns) as f64 / 1e6
                );
                self.cfg.core_late_ns = late;
                self.relead();
            }
            // the holder's lateness likewise: the DMA lasts from one of its copies to the next,
            // a tick and its lateness; the lead allows for the worst it measured, never less
            let holder_late = unsafe { (*self.sess).holder_late_play_ns.load(Ordering::Relaxed) };
            if holder_late > self.cfg.holder_late_ns && playing {
                log!(
                    "the holder ticked {:.3} ms late: the pipeline target now allows for it, {:.3} ms",
                    holder_late as f64 / 1e6,
                    (self.cfg.tick_ns + self.cfg.core_late_ns + self.cfg.holder_tick_ns + holder_late) as f64 / 1e6
                );
                self.cfg.holder_late_ns = holder_late;
                self.relead();
            }
            let now = now_raw_ns();
            self.beat();
            self.messages()?;
            let mut deepens = Vec::new();
            deepens.extend(self.renderer_events());
            // a renderer gone with its output (its BYE and its close together, or killed): its
            // players' streams take the output's backend over now, from its last committed
            // frame, not a placement later (its BYE or its socket's end seen within two ticks of
            // its stream's, or the output closed for itself: a reopen)
            if let Some((i, t)) = self.dead_out {
                if self.renderer_gone() {
                    self.dead_out = None;
                    self.fast_takeover(i, now);
                } else if self.ticks > t + 2 {
                    self.dead_out = None;
                }
            }
            deepens.append(&mut self.late_deepens);
            for (s, id, frames) in deepens {
                self.vs_deepen(s, id, frames);
            }
            // Virtual Sound On or Off: what the device advertises follows
            if self.advertised_vs != self.renders() || self.advertised_beside != self.beside() {
                self.advertise();
            }
            self.read_page(now);
            self.render_out_gaps();
            self.vs_hold(now);
            // the slots served this tick, in an array (no Vec on the tick: Y6)
            let mut slots = [0usize; MAX_STREAMS];
            let mut n = 0;
            for &s in self.streams.keys().take(MAX_STREAMS) {
                slots[n] = s;
                n += 1;
            }
            for &s in &slots[..n] {
                self.service(s, now);
            }
            self.starts_follow();
            self.publish_waits();
            self.vs_deepen_tick();
            self.publish_render_input_ended();
            self.start_finish(now);
            self.delta_save();
            self.reap_answers();
            self.carriers_housekeeping();
            self.report(now);
            self.reprobe_maps(now);
            self.publish_floor();
            self.publish_stood();
            let ran = now_mono_ns().saturating_sub(woke);
            unsafe { (*self.sess).core_run.add(ran) };
            self.tick_run_max_ns = self.tick_run_max_ns.max(ran);
            if ran > self.cfg.tick_ns && self.cfg.verbose {
                log!("a tick ran {:.3} ms", ran as f64 / 1e6);
            }
            next += self.cfg.tick_ns;
            let m = now_mono_ns();
            if next < m {
                next = m; // late: do not catch up in a burst
            }
            let ts = libc::timespec { tv_sec: (next / 1_000_000_000) as i64, tv_nsec: (next % 1_000_000_000) as i64 };
            unsafe { libc::clock_nanosleep(libc::CLOCK_MONOTONIC, libc::TIMER_ABSTIME, &ts, std::ptr::null_mut()) };
        }
    }
}

impl Pump {
    /// an insertion (> 0) or a drop (< 0) applied at the current point,
    /// before anything audible (the outstanding landings of a takeover)
    /// n frames of the stream's silence (pause bursts for a bitstream), the
    /// player's content untouched
    pub fn write_silence(&self, n: usize, out: &mut dyn Output) {
        let mut b = vec![0u8; n * self.fb];
        if self.iec {
            iec::kodi_pause_run(&mut b, n, self.fb, self.pause_rep(), self.chunk.as_deref());
        }
        out.write(&b);
    }

    pub fn apply_insert(&mut self, n: i64, out: &mut dyn Output) {
        if n > 0 {
            self.write_silence(n as usize, out);
            self.stats.inserted_frames += n as u64;
        } else {
            self.drop_more((-n) as u64);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The run dry a timeline shows before the holder counts it: none while its driver point
    /// is short of `x_end`, then the frames its nominal rate has run past it; none on a
    /// timeline that stands or has no end
    #[test]
    fn a_timeline_past_its_last_frame_on_the_backend_shows_the_run_dry() {
        let t = crate::timeline::Snapshot { running: true, x0: 1000, t0_ns: 1_000_000_000, ns_per_frame: 1e9 / 48000.0, x_end: 1480, ..Default::default() };
        assert_eq!(Engine::dry_showing(&t, 1_000_000_000), 0.0);
        assert_eq!(Engine::dry_showing(&t, 1_010_000_000), 0.0, "10 ms: 480 frames, at x_end");
        assert!((Engine::dry_showing(&t, 1_014_000_000) - 192.0).abs() < 1e-6, "4 ms past it");
        assert_eq!(Engine::dry_showing(&crate::timeline::Snapshot { running: false, ..t }, 1_014_000_000), 0.0);
        assert_eq!(Engine::dry_showing(&crate::timeline::Snapshot { x_end: i64::MAX, ..t }, 1_014_000_000), 0.0);
    }

    /// A pointer sequence left odd (a holder killed between
    /// its two increments) never holds the core: the fill comes back, from
    /// the last consistent reading
    #[test]
    fn an_odd_pointer_sequence_does_not_hold_the_core() {
        let mut be: Box<Backend> = Box::new(unsafe { std::mem::zeroed() });
        be.hw_total.store(1000, Ordering::Relaxed);
        be.hw_core_end.store(1500, Ordering::Relaxed);
        let out = BeOut { be: &mut *be, ring: std::ptr::null_mut(), ring_frames: 4096, fb: 4, core_w: 0, rate: 48000, hw_last: std::cell::Cell::new((0, 0)), perm: None };
        assert_eq!(out.fill(), 500); // ns 0: stopped, the pointer as read
        be.hw_seq.store(7, Ordering::Relaxed);
        be.hw_total.store(1400, Ordering::Relaxed);
        let t0 = std::time::Instant::now();
        assert_eq!(out.fill(), 500, "the last consistent pointer, not the one being written");
        assert!(t0.elapsed() < std::time::Duration::from_millis(5));
    }
}

// the renderer route (Virtual Sound): after the macros above, which it uses
mod beside;
mod mbb;
mod reland;
mod vs;
mod vscaps;
pub(crate) mod vshold;

/// What the player's page says on a render ring (`yse_render.stood`, `yse_render.session`):
/// every tick (`publish_stood`), and on a ring as it is given its stream, so its first words
/// are the page's, never 0 until the next tick (an unsaid session read as an older core's).
pub(crate) fn say_page(ro: &crate::render::RenderOut, page: Option<crate::page::Sample>) {
    ro.set_stood(page.is_some_and(|p| p.session_active && p.picture.clock_speed == 0.0));
    ro.set_session(page.map(|p| p.session_active));
}
