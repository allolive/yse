// SPDX-License-Identifier: GPL-2.0-or-later
//! The renderer link (Virtual Sound, yse_shm.h): the renderer's socket and
//! file, and the render ring a player stream goes to while it renders.
//!
//! - The renderer connects while it renders: that is Virtual
//!   Sound On. Its HELLO says which bitstreams it decodes, the one global
//!   Virtual Sound offset, how much content it wants released ahead at a
//!   start, and its latency before it measures one. BYE, or the socket
//!   closing (it exited or died), is Virtual Sound Off.
//! - The renderer's file (/run/yse/renderer) tells the player which
//!   bitstreams to send it whatever its passthrough settings say (the seam's
//!   patches 04/05): codecs first, then the generation (release).
//! - A render ring is the pump's output on the renderer route: what would
//!   have gone to a backend. The renderer reads it like a capture, up to
//!   `rel`. `rel` runs at the renderer's own output clock: from the first
//!   mapping on, the content it holds (released and not yet heard) is held
//!   where it was then, so it never drifts and needs no rate loop. Before a
//!   mapping, `rel` runs at the nominal rate from the start, as a capture's
//!   period clock does.
//! - The mapping (content frame k leaves the renderer's output at t_k) is
//!   fitted with the nominal slope over a window, so the told delay does not
//!   carry the jitter of the renderer's per-read accounting.

use std::collections::VecDeque;
use std::fs::OpenOptions;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::sync::atomic::Ordering;

use crate::shm::*;

macro_rules! log {
    ($($a:tt)*) => { $crate::log::line_args(format_args!("core: {}", format_args!($($a)*))) };
}

// ---- the socket -----------------------------------------------------------------

fn sockaddr(path: &str) -> (libc::sockaddr_un, libc::socklen_t) {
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
    (sa, len)
}

fn listen_seqpacket(path: &str) -> io::Result<OwnedFd> {
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    if !path.starts_with('@') {
        let _ = std::fs::remove_file(path);
    }
    let (sa, len) = sockaddr(path);
    if unsafe { libc::bind(fd.as_raw_fd(), &sa as *const _ as *const libc::sockaddr, len) } < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::listen(fd.as_raw_fd(), 2) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

fn send_rmsg(fd: RawFd, m: &RMsg, pass: Option<RawFd>) -> io::Result<()> {
    let mut iov = libc::iovec { iov_base: m as *const RMsg as *mut libc::c_void, iov_len: std::mem::size_of::<RMsg>() };
    let mut h: libc::msghdr = unsafe { std::mem::zeroed() };
    h.msg_iov = &mut iov;
    h.msg_iovlen = 1;
    let mut cbuf = [0u64; 4];
    if let Some(f) = pass {
        h.msg_control = cbuf.as_mut_ptr() as *mut libc::c_void;
        h.msg_controllen = unsafe { libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) } as _;
        unsafe {
            let c = libc::CMSG_FIRSTHDR(&h);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) as _;
            std::ptr::write_unaligned(libc::CMSG_DATA(c) as *mut RawFd, f);
        }
    }
    let n = unsafe { libc::sendmsg(fd, &h, libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT) };
    if n != std::mem::size_of::<RMsg>() as isize {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Ok(None): nothing waiting; Err: the peer is gone
fn recv_rmsg(fd: RawFd) -> io::Result<Option<RMsg>> {
    let mut m = RMsg::default();
    let n = unsafe { libc::recv(fd, &mut m as *mut RMsg as *mut libc::c_void, std::mem::size_of::<RMsg>(), libc::MSG_DONTWAIT) };
    if n == 0 {
        return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "renderer closed"));
    }
    if n < 0 {
        let e = io::Error::last_os_error();
        return if e.kind() == io::ErrorKind::WouldBlock { Ok(None) } else { Err(e) };
    }
    // a proto-4 renderer is taken and renders as before it (no live re-land: yse_shm.h)
    if n as usize != std::mem::size_of::<RMsg>() || !(PROTO_RENDERER_MIN..=PROTO).contains(&m.proto) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("a renderer message refused: {n} bytes, type {}, proto {} (taken: {} bytes, proto {PROTO_RENDERER_MIN} to {PROTO})", m.kind, m.proto, std::mem::size_of::<RMsg>()),
        ));
    }
    Ok(Some(m))
}

// ---- the renderer ----------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// it renders now (Virtual Sound On)
    Attached,
    /// it stopped rendering (BYE: Virtual Sound Off)
    Detached,
    /// its socket went without a BYE (it died): Virtual Sound stays on, its
    /// streams play direct until it is back (On again, make before break) or
    /// Virtual Sound is turned off (a BYE, from the add-on if the renderer
    /// cannot say it)
    Lost,
    /// a renderer said HELLO again after it was lost: its streams go to it
    Returned,
    /// new codecs, offset, lead or latency
    Changed,
    /// a SET changed the Virtual Sound offset (ns, before and after): a stream on the renderer
    /// route re-lands live (engine/reland.rs) when the renderer speaks proto 5
    Offset { from: i64, to: i64 },
    /// in the pause hold, the renderer asks `frames` more of a player
    /// stream's content released ahead of what it plays (YSE_RMSG_DEEPEN:
    /// its input made deeper in place); answered with what is granted
    Deepen { slot: u32, id: u32, frames: u64 },
}

pub struct Renderer {
    listen: OwnedFd,
    conn: Option<OwnedFd>,
    pub attached: bool,
    /// attached, and its socket gone without a BYE (see Event::Lost)
    pub lost: bool,
    pub codecs: u32,
    pub vs_offset_ns: i64,
    pub lead_ns: i64,
    pub declared_ns: i64,
    /// it takes PAUSE and RESUME (HELLO's rflag::PAUSES): the renderer route's
    /// pause hold is made for it only
    pub pauses: bool,
    /// it keeps its latency across a cut, PCM or bitstream (HELLO's rflag::KEEPS, `Render::cut_skip`)
    pub keeps: bool,
    /// HDMI plays alongside it (HELLO's rflag::BESIDE: its output is not the HDMI): the player is
    /// offered the card's capabilities and told no codec, and its streams play on the card too
    /// (engine/beside.rs)
    pub beside: bool,
    /// the proto its HELLO said (PROTO_RENDERER_MIN..=PROTO): its messages and rings carry it
    pub proto: u32,
    file: Option<crate::shm::Map>,
}

impl Renderer {
    /// listen on `sock`; the file at `file` is created (or kept, with its
    /// generation) and said empty: no renderer is attached to a fresh core
    pub fn new(sock: &str, file: Option<&Path>) -> io::Result<Renderer> {
        let listen = listen_seqpacket(sock)?;
        let file = match file {
            Some(p) => match open_file(p) {
                Ok(m) => Some(m),
                Err(e) => {
                    log!("renderer file {}: {e}", p.display());
                    None
                }
            },
            None => None,
        };
        let r = Renderer { listen, conn: None, attached: false, lost: false, codecs: 0, vs_offset_ns: 0, lead_ns: 0, declared_ns: 0, pauses: false, keeps: false, beside: false, proto: PROTO, file };
        r.publish_file(0);
        Ok(r)
    }

    fn publish_file(&self, codecs: u32) {
        let Some(m) = &self.file else { return };
        let f = m.at::<RendererFile>(0);
        unsafe {
            if (*f).codecs.load(Ordering::Acquire) == codecs && (*f).magic == RENDERER_MAGIC {
                return;
            }
            (*f).codecs.store(codecs, Ordering::Relaxed);
            (*f).generation.fetch_add(1, Ordering::Release);
        }
    }

    /// The session's advertised capabilities changed for the renderer: a
    /// player that opened the device before has the old ones (Kodi reopens)
    pub fn caps_moved(&self) {
        let Some(m) = &self.file else { return };
        let f = m.at::<RendererFile>(0);
        unsafe { (*f).caps_generation.fetch_add(1, Ordering::Release) };
    }

    /// accept, read: what changed since the last call
    pub fn poll(&mut self) -> Vec<Event> {
        let mut ev = Vec::new();
        loop {
            let fd = unsafe { libc::accept4(self.listen.as_raw_fd(), std::ptr::null_mut(), std::ptr::null_mut(), libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK) };
            if fd < 0 {
                break;
            }
            let fd = unsafe { OwnedFd::from_raw_fd(fd) };
            if self.conn.is_some() {
                // one renderer at a time: a second one is refused
                log!("a second renderer refused");
                drop(fd);
                continue;
            }
            self.conn = Some(fd);
        }
        while let Some(c) = &self.conn {
            match recv_rmsg(c.as_raw_fd()) {
                Ok(None) => break,
                Ok(Some(m)) => match m.kind {
                    rmsg::HELLO | rmsg::SET => {
                        let was = self.attached;
                        let back = self.lost;
                        let from = self.vs_offset_ns;
                        self.lost = false;
                        self.proto = m.proto;
                        self.codecs = m.codecs;
                        self.vs_offset_ns = m.vs_offset_ns;
                        self.lead_ns = m.lead_ns.max(0);
                        self.declared_ns = m.declared_ns.max(0);
                        self.pauses = m.flags & rflag::PAUSES != 0;
                        self.keeps = m.flags & rflag::KEEPS != 0;
                        let beside = m.flags & rflag::BESIDE != 0;
                        if beside != self.beside || !was {
                            log!("renderer: HDMI {}", if beside { "plays alongside it, as with Virtual Sound off" } else { "left alone (its output may be the HDMI)" });
                        }
                        self.beside = beside;
                        self.attached = true;
                        self.publish_file(self.said_codecs());
                        log!(
                            "renderer {}: codecs {:#x}, Virtual Sound offset {:.1} ms, lead {:.1} ms, latency {:.1} ms{}",
                            if was { "changed" } else { "attached" },
                            self.codecs,
                            self.vs_offset_ns as f64 / 1e6,
                            self.lead_ns as f64 / 1e6,
                            self.declared_ns as f64 / 1e6,
                            if self.pauses { ", it pauses" } else { ", no pause hold" }
                        );
                        if self.keeps {
                            log!("renderer: it keeps its latency across a cut: a seek's start answered at once, its fit kept");
                        }
                        ev.push(if was { Event::Changed } else { Event::Attached });
                        // the user's lip-sync change: a SET, attached, its offset moved. Nothing
                        // else re-lands (a HELLO, a renderer back after it was lost: the offset
                        // goes in at the next landing, as before)
                        if was && !back && m.kind == rmsg::SET && m.vs_offset_ns != from {
                            ev.push(Event::Offset { from, to: m.vs_offset_ns });
                        }
                        if back {
                            log!("renderer back: its streams go to it again");
                            ev.push(Event::Returned);
                        }
                    }
                    rmsg::DEEPEN if self.attached => {
                        ev.push(Event::Deepen { slot: m.slot, id: m.id, frames: m.lead_ns.max(0) as u64 });
                    }
                    rmsg::BYE => {
                        if self.attached {
                            ev.push(Event::Detached);
                        }
                        self.detach("it stopped rendering");
                        self.conn = None;
                    }
                    _ => {}
                },
                Err(e) => {
                    self.conn = None;
                    // (one this engine does not take: said whoever sent it, a BYE of the add-on's
                    // for a lost renderer too, which it would otherwise drop with no word)
                    if e.kind() == io::ErrorKind::InvalidData {
                        log!("{e}: its connection dropped");
                    }
                    if self.attached && !self.lost {
                        // died: no BYE. Today's Virtual Sound went silent until its
                        // daemon was back; so does this, never the bitstream direct
                        self.lost = true;
                        log!("renderer lost ({e}): Virtual Sound stays on, its streams play direct until it is back or turned off");
                        ev.push(Event::Lost);
                    } else if !self.attached {
                        self.detach(&format!("{e}"));
                    }
                }
            }
        }
        ev
    }

    fn detach(&mut self, why: &str) {
        if self.attached {
            log!("renderer detached ({why})");
        }
        self.attached = false;
        self.lost = false;
        self.codecs = 0;
        self.pauses = false;
        self.keeps = false;
        self.beside = false;
        self.publish_file(0);
    }

    /// What the renderer's file tells the player it takes whatever its passthrough settings say:
    /// the codecs it decodes, none while HDMI plays alongside it (the player then sends what it
    /// sends the card with no renderer, so the HDMI gets the format it gets with Virtual Sound off)
    pub fn said_codecs(&self) -> u32 {
        if self.beside { 0 } else { self.codecs }
    }

    /// a stream's bitstream codec, or PCM, renders
    pub fn renders(&self, iec: bool, codec: u32) -> bool {
        self.attached && (!iec || (codec < 32 && self.codecs & (1 << codec) != 0))
    }

    /// a message in the proto the renderer speaks
    fn msg(&self, kind: u32) -> RMsg {
        RMsg { proto: self.proto, ..RMsg::new(kind) }
    }

    pub fn send_stream(&self, slot: u32, id: u32, fd: RawFd) -> bool {
        let Some(c) = &self.conn else { return false };
        let m = RMsg { slot, id, ..self.msg(rmsg::STREAM) };
        send_rmsg(c.as_raw_fd(), &m, Some(fd)).is_ok()
    }

    /// the pause hold: the clock stopped at `t_stop`; the renderer freezes
    pub fn send_pause(&self, slot: u32, id: u32, t_stop: u64) -> bool {
        let Some(c) = &self.conn else { return false };
        let m = RMsg { slot, id, vs_offset_ns: t_stop as i64, ..self.msg(rmsg::PAUSE) };
        send_rmsg(c.as_raw_fd(), &m, None).is_ok()
    }

    /// the pause hold is over: the held output plays again at `t` (its
    /// content moved by `shift` ns), or it was cut
    pub fn send_resume(&self, slot: u32, id: u32, t: u64, shift: i64, cut: bool) {
        if let Some(c) = &self.conn {
            let m = RMsg { slot, id, flags: if cut { rflag::CUT } else { 0 }, vs_offset_ns: t as i64, lead_ns: shift, ..self.msg(rmsg::RESUME) };
            let _ = send_rmsg(c.as_raw_fd(), &m, None);
        }
    }

    /// the answer to a DEEPEN: `frames` granted (0: refused), the release they take `rel` to
    pub fn send_deepen(&self, slot: u32, id: u32, frames: u64, rel_to: u64) {
        if let Some(c) = &self.conn {
            let m = RMsg { slot, id, lead_ns: frames as i64, vs_offset_ns: rel_to as i64, ..self.msg(rmsg::DEEPEN) };
            let _ = send_rmsg(c.as_raw_fd(), &m, None);
        }
    }

    pub fn send_gone(&self, slot: u32, id: u32) {
        if let Some(c) = &self.conn {
            let m = RMsg { slot, id, ..self.msg(rmsg::GONE) };
            let _ = send_rmsg(c.as_raw_fd(), &m, None);
        }
    }
}

fn open_file(p: &Path) -> io::Result<crate::shm::Map> {
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let f = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(p)?;
    use std::os::unix::fs::PermissionsExt;
    let _ = f.set_permissions(std::fs::Permissions::from_mode(0o644));
    let size = std::mem::size_of::<RendererFile>() as u64;
    if f.metadata()?.len() < size {
        f.set_len(size)?;
    }
    let m = crate::shm::Map::new(OwnedFd::from(f), true)?;
    let r = m.at::<RendererFile>(0);
    unsafe {
        if (*r).magic != RENDERER_MAGIC || (*r).proto != RENDERER_PROTO {
            (*r).codecs.store(0, Ordering::Relaxed);
            (*r).caps_generation.store(0, Ordering::Relaxed);
            (*r).proto = RENDERER_PROTO;
            std::sync::atomic::fence(Ordering::Release);
            (*r).magic = RENDERER_MAGIC;
        }
    }
    Ok(m)
}

// ---- the render ring --------------------------------------------------------------

/// a held switch's state reported this often while it lasts (`hold_report`)
pub const HOLD_REPORT_NS: u64 = 1_000_000_000;

/// What the mapping gave while a switch to the renderer is held, for the
/// once-a-second report of why it still is (`RenderOut::hold_report`). On the
/// box a hold lasted 3.0 s past the renderer's first read (0.5 s at another
/// On), and nothing said which condition of `landing_off` was not met
#[derive(Clone, Copy, Debug, Default)]
struct HoldDiag {
    since: u64,
    next: u64,
    /// the fit's epoch when the hold's first sample came: its restarts since
    epoch: u64,
    samples: u64,
    running: u64,
    /// the latest sample's arrival
    last: u64,
    /// the smallest gap between two consecutive running offsets (a pair
    /// within SETTLED_NS settles)
    min_gap_ns: Option<f64>,
}

/// A switch to the renderer held until its latency is measured: the player
/// was told its next frame (client frame `c_sw`, the first after the old
/// backend's last) plays at `t0`; the renderer is fed silence until its
/// mapping says when the next ring frame is heard, and the content then
/// starts with the frame told for that instant (frames told for earlier ones
/// dropped, or silence for the difference). Its declared latency is never
/// counted on (on a backend of its own it starts later than on the one the
/// stream left), exactly as a normal start lands from the real delay.
#[derive(Clone, Copy, Debug)]
pub struct Hold {
    pub t0: u64,
    pub c_sw: u64,
    /// the latch applied at the switch: another one ends the hold
    pub applied: u32,
    /// the player woken once every frame it wrote was told played (its
    /// plugin then says the underrun to a write waiting for room)
    pub woke: bool,
    /// a timed start's (SPOT): kept across the player's cut-free latches, its promise
    /// the instant answered once the renderer's latency is measured, landed only once
    /// the player's first frame is there
    pub spot: bool,
    /// when it began (CLOCK_MONOTONIC_RAW): how long its renderer has had to say when it plays
    /// (`unmeasured`)
    pub since: u64,
    /// when it was made (`since` may be the start of the hold it took the place of)
    pub made: u64,
    /// the player's stream paused from this instant while held: the told line stands there
    /// (`publish_held`, the paced drops) until it resumes, and then goes on with t0 later by
    /// the time it stood. A device's output does not play on while its player is paused; told
    /// so, the frames told for the pause were taken as played and dropped at the resume (review
    /// F4). Not on a timed start's hold before its answer, whose promise the answer sets
    pub stood: Option<u64>,
}

/// A hold for the renderer's latency (`Hold`) whose renderer's mapping stopped: no sample for
/// this long after one came in the hold (or in the hold it took the place of, `hold_since`)
/// ends it, the content going on unmeasured, said as a DEFECT. The core's own net for a
/// renderer that does not answer (a cut it leaves untaken, FILL_WAIT_DEFECT_NS; the plugin's
/// CORE_CUT_NET_NS).
///
/// What the hold's bounds are for. The hold waits for when the renderer plays, to land the
/// content on it; it never holds the player: the frames it is told played are taken at that
/// pace all the hold long (`service_render`), its write waiting no longer than on a device. So
/// no bound here stands between the player and its own deadlines (Kodi: a flush given up after
/// 2 s, AddPackets after its delay and 2 s); before that pace (yse b8184c1) the player's write
/// waited the whole hold (the box 12-09: Kodi's write held 22 to 113 s, every Kodi action
/// swallowed meanwhile; soak15 12-11: 77 holds of 6 s, Kodi's AddPackets timing out and its
/// flushes failing in every one). What a hold that does not land costs is the content told
/// played meanwhile, unheard: the bounds end it once the renderer has shown it will not say.
///
/// The bounds are a defect net only: past one, the renderer is not working as it should, and
/// what follows is said as a DEFECT. Their values are not derived. This one has no measured
/// basis: no gap between two samples of a running mapping inside a hold has been measured on
/// the box. How a hold should end is open (the redesign is Olivier's decision); the values stand
/// until then
pub const HOLD_MAP_GAP_NS: u64 = 2_000_000_000;

/// YSE_CORE_FAULT=hold-unbounded (tests): the hold's bounds off and nothing of the player's
/// taken in it (`service_render`: its frames told played taken at that pace), the core's word
/// that it waits (core_waits) kept for as long as the hold: the plugin's own bound on that word
/// (YSE_CORE_WAIT_MOST_NS) is what ends the player's wait
pub(crate) fn fault_hold_unbounded() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::engine::core_fault() == Some("hold-unbounded"))
}

/// A hold whose renderer has published no mapping at all since it began (or since the hold it
/// took the place of began, across a cut the renderer keeps; from the renderer's acknowledgement
/// of a cut it does not keep) ends after this, as `HOLD_MAP_GAP_NS`: a defect net only, as it is.
/// What it rests on, measured: a renderer's first mapping comes once its output plays, after its
/// decoder's start; on the box 12-09, of 573 holds measured, p99 1.29 s, the longest two with
/// no sample before the measurement 2.96 s (a timed start's restart) and 4.87 s (a Virtual
/// Sound On); 3.0 s at an On earlier (stall_bound.rs). The value is the longest seen and a
/// second: the second is not derived
pub const HOLD_FIRST_MAP_NS: u64 = 6_000_000_000;

/// The pause hold on the renderer route (yse_shm.h, YSE_RMSG_PAUSE): the
/// player's clock stopped at `t_stop` while this ring played. The renderer
/// is frozen and its output held by the holder; the ring releases nothing
/// more, the player's frames are taken at the real-time pace into it and
/// kept unreleased, and the player is told its delay on the stopped clock:
/// from the content frame that was at the renderer's driver point at the
/// stop. At the release everything the renderer's timing is read from (the
/// release clock, the mapping's fit, what it holds) moves by the time the
/// clock stood (`unpause`), so the renderer's output follows its held
/// frames and the content keeps its place on the player's clock.
#[derive(Clone, Copy, Debug)]
pub struct Paused {
    pub t_stop: u64,
    /// the content frame at the renderer's driver point at the stop (fractional)
    pub x_stop: f64,
    /// the player's frames taken at the real-time pace and kept unreleased (its overflow ends
    /// the hold; a cut since it began, `since_cuts`, ends it too)
    pub paced: crate::pump::PacedHold,
    /// frames granted to the renderer's DEEPEN in this hold (`RenderOut::deepen`)
    pub deepen: u64,
    /// a DEEPEN asked and not taken yet: the player has not written that much
    /// past the release (taken once it has, refused once it writes no more)
    pub deepen_ask: u64,
    /// the grant said to the renderer (all of it released): from then on it
    /// stands; before, the hold's end withdraws it (`RenderOut::withdraw`)
    pub deepen_told: bool,
    /// what the release puts before the renderer output's first held frame past what was heard
    /// after the stop (the holder's hold_pad, yse_shm.h), ns: every frame of the player's is
    /// heard that much later after the restart, and is told so while stopped
    pub pad_ns: f64,
}

/// The ring's release waiting for the player's clock to run: its release clock never started
/// (a stream opened, or a cut taken, while the clock stood) and no pause hold holds it, so
/// nothing of the player's content is released until the clock runs (`release_running`;
/// released under a stopped clock, content the clock has not reached plays). A hold as the
/// pause hold's: the player's frames are taken at the real-time pace into the ring and kept
/// unreleased, less the silence dropped at that pace with the ring full; content that does
/// not fit ends it, released from the hold point. Before, it was no hold: the core took the
/// ring's target and then nothing, said nothing, and the player's plugin bounded it as a stall
/// (the box 12-10, Kodi's sink reopened at an HDMI mode switch with its player paused, AC-3 to
/// the renderer: "the engine took nothing from this stream for 2.2 s", an xrun)
#[derive(Clone, Copy, Debug)]
pub struct Stood {
    /// the clock's stop it waits on
    pub t_stop: u64,
    /// the player's frames taken at the real-time pace and kept unreleased (its overflow
    /// releases from the hold point)
    pub paced: crate::pump::PacedHold,
}

/// the renderer's mapping, fitted with the nominal slope
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Fit {
    /// t (ns) at which content frame 0 would leave: t(k) = off + k * npf,
    /// as of the instant t_ref
    pub off: f64,
    pub running: bool,
    /// the offset's drift, ns per ns: the renderer's output clock against the
    /// nominal rate (the card's ppm). A mean alone lags a drifting offset by
    /// half its window (30 ppm over a 2.5 s window: 1.8 frames, the told
    /// delay that much long on the renderer route)
    pub slope: f64,
    pub t_ref: f64,
}

impl Fit {
    /// the offset at the instant t
    pub fn off_at(&self, t: f64) -> f64 {
        self.off + self.slope * (t - self.t_ref)
    }
}

/// The rate a late release's displacement is owed back at: 500 ppm (binaurald's warp::OWED),
/// about 0.9 cent, under pitch discrimination
pub const OWED: f64 = 500e-6;
// (an ask while something is owed is never none: `owed_ask` tells a renderer that plays no rate
// by it)
const _: () = assert!(crate::trim::RENDER_BUDGET < OWED);

pub struct RenderOut {
    map: crate::shm::Map,
    /// the memfd, kept to pass to a renderer
    memfd: OwnedFd,
    hdr: *mut Render,
    ring: *mut u8,
    pub ring_frames: u64,
    pub fb: usize,
    pub rate: u32,
    pub npf: f64,
    pub core_w: u64,
    rel: u64,
    /// the release clock, from the first content on: (when it last moved, where to, fractional)
    clock: Option<(u64, f64)>,
    /// its rate against the nominal (the renderer's output clock against CLOCK_MONOTONIC_RAW)
    pub eps: f64,
    eps_i: f64,
    /// what the renderer holds (read, not yet heard), frames: smoothed, and
    /// where it settled, which the release clock holds it at
    held: Option<f64>,
    held_since: u64,
    held_at: u64,
    pub held_target: Option<f64>,
    lead: u64,
    /// how far past now the release reaches (`set_release_ahead`), ns: the core's
    /// tick and its worst lateness measured, until which nothing moves `rel` again
    ahead_ns: u64,
    /// (t_k, offset, the output running) of the mapping samples in the fit
    samples: VecDeque<(f64, f64, bool)>,
    last_t_k: u64,
    /// the last fit sample's content frame, and the estimates of its instant it is the mean
    /// of (a renderer not reading tells the same frame's departure again at each publish)
    same_k: Option<(i64, f64, f64, f64)>,
    /// the frame last said told again far from its first word (`read_mapping`), said once
    stale_k: Option<i64>,
    /// the estimates merged into the fit's samples since it started: with them, what a landing
    /// counts (`landing_off`: so many mapping readings, as before, one sample or not)
    merged: usize,
    pub fit: Option<Fit>,
    /// the renderer's latency it declared for this stream, frames
    pub declared: u64,
    /// Until its mapping is there: the renderer's reads placed at the
    /// latency it declared (a read's mean frame heard that long after the
    /// read, as the renderer tells it), (t, offset, true) as the mapping's
    /// samples, and their line (`declared_fit`). Before, the driver point
    /// stood at the last read frame less the declared latency between two
    /// reads and jumped at each: the told delay sawed by a read's size (on
    /// the rig a stand-in reading 256-frame blocks: +96, +96, -160 frames
    /// at the player's 50 ms samples; the renderer reads up to 80 ms at once)
    decl: VecDeque<(f64, f64, bool)>,
    pub declared_fit: Option<Fit>,
    /// the read position and the instant it was last looked at
    decl_r: Option<(u64, u64)>,
    /// unit starts (IEC), so a replay onto a backend starts on a burst
    ub: VecDeque<u64>,
    iec: bool,
    cut_seq: u32,
    /// the release at the last cut the renderer took: the skip each cut says counts from it
    cut_base: u64,
    /// a cut not yet taken by the renderer
    pub cut_pending: bool,
    /// its renderer keeps its latency across a cut (rflag::KEEPS): set by the
    /// engine each tick from the renderer's HELLO
    pub keeps: bool,
    /// the cut pending is one the renderer keeps its latency across (`commit`): its fit was
    /// moved by the cut's skip and stands; only its mappings wait for the renderer to take it
    pub kept_cut: bool,
    /// its renderer was lost: what is released counts as read (the player's
    /// frames go on at the output clock, nobody hears them)
    pub orphan: bool,
    /// a switch held until the renderer's latency is measured
    pub hold: Option<Hold>,
    /// what the mapping gave while a switch is held (`hold_report`)
    hold_diag: Option<HoldDiag>,
    /// the start of a hold a latch or a timed start's cut ended (`end_hold_for_latch`), while
    /// the cut that ended it is still to make its own hold: that hold takes its place, and
    /// the record of what the mapping gave in it (`unmeasured`). None once a sample came with
    /// no hold, or the cut is done with no hold made
    pub hold_carry: Option<u64>,
    /// the last cut was one the renderer keeps its latency across (`commit`): its mapping goes
    /// on through it, and a hold made for it goes on with the record of the one it replaced
    /// (`hold_since`). A cut not kept starts the renderer over: its record starts over at the
    /// cut's acknowledgement
    last_cut_kept: bool,
    /// Off: the backend the stream goes to is placed and fed silence until it
    /// runs; the replay then starts from the content frame the renderer would
    /// have played when the backend's next frame plays (measured, not assumed)
    pub off_hold: bool,
    /// Off onto the renderer's own output backend, taken over in the same format (make before
    /// break): the replay continues it with no gap, so its first frame is the nearest one
    pub takeover: bool,
    /// the pause hold (Paused)
    pub vs: Option<Paused>,
    /// the release waiting for the player's clock to run (Stood)
    pub stood: Option<Stood>,
    /// From the pause hold until its release has taken effect, the
    /// renderer's mappings are not read: one it published while its output
    /// was held (its delay counted on the stopped clock) or before the
    /// release was placed is no instant of the real clock. Then only one it
    /// publishes after the mapping sequence it had then (`open_mapping`).
    pub map_blocked: bool,
    map_after_seq: Option<u32>,
    /// proto 6: the instant of the RESUME whose word on where the renderer's held output went
    /// on is awaited (`take_resumed`): the last release's, until its word is taken or a cut
    /// not kept ends it
    resume_t: Option<i64>,
    /// the last running mapping sample's offset, and the latest that agreed
    /// with the one before it (a just-started output's first reading can be
    /// a tick off what it settles to): what a held switch lands on
    last_running_off: Option<f64>,
    last_running_t: f64,
    pub settled_off: Option<f64>,
    /// the commit the timeline counts with
    pub c_e: u64,
    pub generation: u32,
    pub applied: u32,
    /// the fit started over (a cut, a new latency): bumped each time, and why the last time
    /// (`line`)
    fit_epoch: u64,
    fit_cause: &'static str,
    /// the timing moved as a whole (`shift_timing`): each time, and why the last time (`line`)
    shifts: u64,
    shift_cause: &'static str,
    /// what they moved it by, all of them (ns, positive: later)
    shifted: f64,
    /// the audio's displacement since the landing, from the mapping (ns,
    /// positive: heard later): what the fit's offset moved by within each
    /// fit, a fit's start (a jump: a new latency, the renderer's output
    /// started again) not counted. The renderer's output clock's own drift
    /// against CLOCK_MONOTONIC_RAW, and a rate asked of it, are in it
    meter: Option<(u64, f64)>,
    disp_ns: f64,
    /// A release placed late moved the content later (`owe`): `owed` ns left to repay at
    /// `OWED` faster; what was repaid by `repay_t` (raw ns) is `repaid`, at the rate the
    /// renderer said it applied on top of the law's since (`repay_rate`), each tick's (`owed_ask`).
    /// The mapping's offsets are kept with what was repaid by the read of their frame taken
    /// back out (`repaid_by_read`: the renderer plays the rate where it reads, its output then
    /// plays what it made), so its fit (and the trim's displacement from it) stays on the output's
    /// own line and the told delay adds the repay back at each instant: told as it plays
    /// throughout, the fit's window lagging none of it
    owed: f64,
    repaid: f64,
    repay_t: f64,
    repay_rate: f64,
    /// the repay's earlier lines (repay_t, repaid, repay_rate), oldest first: what was repaid by
    /// the read of a frame read before `repay_t` (`repaid_by`), kept back to the read of the
    /// last frame the mapping told, and never further back than the read of the oldest frame
    /// the ring still holds (`owed_ask`). Made with room for a line each tick over that span
    /// (`repay_room`), off the tick; full, its two oldest lines are made one (`repay_line`):
    /// nothing allocated on the tick
    repay_past: VecDeque<(f64, f64, f64)>,
    repay_room: usize,
    /// what was repaid (ns) by the read of the frame the timeline was last told for, its
    /// player's write point (`publish_timeline`): the frames before it are heard later than the
    /// told line says by what is repaid between their reads and its (`told_repay_ns`). None: a
    /// line told with no repay in it
    told_repay: std::cell::Cell<Option<f64>>,
    /// the renderer's rate where the clock trim does not reach its output
    pub speed: crate::trim::RenderRate,
    /// a deepening still to release (`deepen`): `rel` goes up to here as the
    /// player's content comes, whatever the release clock says
    extra_to: Option<u64>,
    /// `rel` before this hold's deepenings (`withdraw` takes it back there)
    extra_from: Option<u64>,
    /// what was measured of the renderer's holding before this hold's
    /// deepenings (held, held_since, held_at, held_target): `withdraw` puts it
    /// back, nothing it measured having changed
    held_before: Option<(Option<f64>, u64, u64, Option<f64>)>,
    /// where the lead at the release clock's start takes `rel` (`release`): owed until the
    /// player's content is in the ring that far, the clock waiting there for it meanwhile
    lead_to: Option<u64>,
    /// the release clock stopped with the player's content run out, the renderer having read
    /// all of it (`release`): its lead is released again when the content comes back
    ran_out: bool,
    /// the renderer's own output ran dry (the holder's silence fill under it, counted): its
    /// mapping steps that much later (ns) from the first sample published after it. Taken into
    /// the fit whole at that sample (`read_fit`), never averaged in over its window
    out_gap_ns: f64,
    /// when a told gap began to show part of the way (`take_out_gap`)
    out_gap_since: Option<f64>,
    /// the last mapping traced (`engine::map_trace`)
    traced_map: Option<u32>,
    /// the stream's sample format and channels (the live re-land's fade)
    pub format: i32,
    pub channels: usize,
    /// the live re-lands' shift committed with the content (the timeline's hide_shift)
    pub hide_shift: i64,
    /// the ring's end when the live re-land last faded or cut it: the tail there is the
    /// fade's end already (silence after it, or nothing written since), faded again by none
    pub faded_at: Option<u64>,
    /// the newest re-land record written (yse_render.reland_seq)
    reland_seq: u32,
}

unsafe impl Send for RenderOut {}

/// The gain of frame k of a fade of n frames down to silence: the raised cosine binaurald's
/// stop ramp uses (continuity.rs `ramp_out`: 1 - raised_cosine(k + 1, n + 1)), so a cut the
/// core fades and one the renderer fades end alike; the frame after the last is at 0
pub fn fade_gain(k: u64, n: u64) -> f64 {
    0.5 + 0.5 * (std::f64::consts::PI * (k + 1) as f64 / (n + 1) as f64).cos()
}

/// one frame's samples scaled by `g`, in place, in the stream's sample format (PCM only)
pub(crate) fn scale_frame(f: &mut [u8], format: i32, g: f64) {
    match format {
        fmt::S16_LE => {
            for c in f.chunks_exact_mut(2) {
                let v = i16::from_le_bytes([c[0], c[1]]) as f64 * g;
                c.copy_from_slice(&(v.round() as i16).to_le_bytes());
            }
        }
        fmt::S32_LE => {
            for c in f.chunks_exact_mut(4) {
                let v = i32::from_le_bytes([c[0], c[1], c[2], c[3]]) as f64 * g;
                c.copy_from_slice(&(v.round() as i32).to_le_bytes());
            }
        }
        fmt::S24_LE => {
            // 24 bits in the low three bytes, sign-extended into the fourth
            for c in f.chunks_exact_mut(4) {
                let v = (i32::from_le_bytes([c[0], c[1], c[2], c[3]]) << 8) >> 8;
                c.copy_from_slice(&((v as f64 * g).round() as i32).to_le_bytes());
            }
        }
        fmt::S24_3LE => {
            for c in f.chunks_exact_mut(3) {
                let v = (i32::from_le_bytes([0, c[0], c[1], c[2]]) >> 8) as f64 * g;
                let b = ((v.round() as i32) << 8).to_le_bytes();
                c.copy_from_slice(&b[1..4]);
            }
        }
        fmt::FLOAT_LE => {
            for c in f.chunks_exact_mut(4) {
                let v = f32::from_le_bytes([c[0], c[1], c[2], c[3]]) as f64 * g;
                c.copy_from_slice(&(v as f32).to_le_bytes());
            }
        }
        _ => {}
    }
}

/// the fit's window: the mapping samples of the last FIT_WINDOW_NS, at most
/// FIT_N of them. By time, not count: a renderer publishes at its own rate
/// (the rig's stub every millisecond, the renderer at its own)
pub const FIT_WINDOW_NS: f64 = 2_500_000_000.0;
pub const FIT_N: usize = 8192;

/// what the drift's uncertainty may move the fit by across its window, in
/// frames: a tenth of the frame the told delay is exact to
pub const FIT_SLOPE_BUDGET_FRAMES: f64 = 0.1;

/// The least-squares line through (t_k, offset): the offset and its drift at
/// the samples' mean instant. The drift is a running output's clock against
/// the nominal rate, so it is fitted over the running samples only (an output
/// not started yet tells a held position, whose offset moves at the content
/// rate, no clock's). It is taken once known well enough that its
/// uncertainty moves the line by under FIT_SLOPE_BUDGET_FRAMES across the
/// window. The uncertainty is never taken under what a mapping in whole
/// frames carries, a frame's uniform rounding (npf / sqrt 12): three samples
/// on a line are no drift. Until then the mean, which lags a drifting output
/// by half its window (30 ppm over 1 s: 0.7 frame)
fn fit_line(s: &VecDeque<(f64, f64, bool)>, running: bool, npf: f64) -> Fit {
    let mean = |it: &mut dyn Iterator<Item = &(f64, f64, bool)>| {
        let (mut n, mut tm, mut om) = (0.0, 0.0, 0.0);
        for x in it {
            n += 1.0;
            tm += x.0;
            om += x.1;
        }
        (n, tm / n, om / n)
    };
    let (n, tm, om) = mean(&mut s.iter().filter(|x| x.2));
    if n >= 3.0 {
        let (mut sxx, mut sxy) = (0.0, 0.0);
        let (mut t_lo, mut t_hi) = (f64::MAX, f64::MIN);
        for &(t, o, _) in s.iter().filter(|x| x.2) {
            sxx += (t - tm) * (t - tm);
            sxy += (t - tm) * (o - om);
            t_lo = t_lo.min(t);
            t_hi = t_hi.max(t);
        }
        if sxx > 0.0 {
            let b = sxy / sxx;
            let rss: f64 = s.iter().filter(|x| x.2).map(|&(t, o, _)| (o - om - b * (t - tm)).powi(2)).sum();
            let sigma = (rss / (n - 2.0)).sqrt().max(npf / 12f64.sqrt());
            let se = sigma / sxx.sqrt();
            if se * (t_hi - t_lo) / 2.0 < FIT_SLOPE_BUDGET_FRAMES * npf {
                return Fit { off: om, running, slope: b, t_ref: tm };
            }
        }
    }
    let (_, tm, om) = mean(&mut s.iter());
    Fit { off: om, running, slope: 0.0, t_ref: tm }
}

/// what the renderer holds is taken as settled this long after it starts playing
pub const HELD_SETTLE_NS: u64 = 2_000_000_000;
/// the release clock walks a holding error out over this long, within this rate
pub const HELD_TAU_S: f64 = 10.0;
pub const HELD_PPM: f64 = 500.0;
/// What the renderer's line stands on (`RenderOut::line`)
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct RLine {
    /// its mapping's fit: its epoch and why it last started over; None: its declared latency
    pub fit: Option<(u64, &'static str)>,
    /// its timing's moves as a whole, and why the last one
    pub shifts: (u64, &'static str),
}

/// a mapping this far off the fit is a new latency (a route change in the renderer): the fit restarts
pub const FIT_JUMP_NS: f64 = 1_000_000.0;
/// two running mapping samples this close: the renderer's latency, settled
pub const SETTLED_NS: f64 = 100_000.0;
/// offsets in the fit before a landing reads it
pub const LAND_SAMPLES: usize = 16;

impl RenderOut {
    /// a ring of `seconds` of the stream's format
    #[allow(clippy::too_many_arguments)]
    pub fn new(fmt: &crate::route::StreamFormat, fb: usize, slot: u32, id: u32, lead_ns: i64, declared_ns: i64, proto: u32, tick_ns: u64) -> io::Result<RenderOut> {
        let ring_frames = (fmt.rate as u64 * 3).max(4096);
        // (the repay's lines over the reads of the frames the ring holds: one a tick, `owed_ask`,
        // and the line those start from)
        let repay_room = (ring_frames as u128 * 1_000_000_000 / fmt.rate.max(1) as u128).div_ceil(tick_ns.max(1) as u128) as usize + 1;
        let hdr_len = std::mem::size_of::<Render>().next_multiple_of(4096);
        let len = hdr_len + ring_frames as usize * fb;
        let name = std::ffi::CString::new("yse-render").unwrap();
        let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        if unsafe { libc::ftruncate(fd.as_raw_fd(), len as libc::off_t) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let memfd = fd.try_clone()?;
        let map = crate::shm::Map::new(fd, true)?;
        let hdr = map.at::<Render>(0);
        let rate = fmt.rate;
        let declared = (declared_ns.max(0) as u128 * rate as u128 / 1_000_000_000) as u64;
        unsafe {
            // the renderer's own proto: a proto-4 renderer finds the ring it knows
            (*hdr).proto = proto;
            (*hdr).rate = rate;
            (*hdr).channels = fmt.channels;
            (*hdr).format = fmt.format;
            (*hdr).frame_bytes = fb as u32;
            (*hdr).iec = fmt.iec as u32;
            (*hdr).codec = fmt.codec;
            (*hdr).ring_frames = ring_frames as u32;
            (*hdr).slot = slot;
            (*hdr).stream_id = id;
            (*hdr).ring_off = hdr_len as u64;
            (*hdr).map_len = len as u64;
            (*hdr).declared_ns = declared_ns;
            std::sync::atomic::fence(Ordering::Release);
            (*hdr).magic = RENDER_MAGIC;
        }
        let ring = unsafe { map.ptr.add(hdr_len) };
        let lead = (lead_ns.max(0) as u128 * rate as u128 / 1_000_000_000) as u64;
        Ok(RenderOut {
            map,
            memfd,
            hdr,
            ring,
            ring_frames,
            fb,
            rate,
            npf: 1e9 / rate as f64,
            core_w: 0,
            rel: 0,
            clock: None,
            eps: 0.0,
            eps_i: 0.0,
            held: None,
            held_since: 0,
            held_at: 0,
            held_target: None,
            lead,
            ahead_ns: 0,
            samples: VecDeque::new(),
            last_t_k: 0,
            same_k: None,
            stale_k: None,
            merged: 0,
            fit: None,
            declared,
            decl: VecDeque::new(),
            declared_fit: None,
            decl_r: None,
            ub: VecDeque::new(),
            iec: fmt.iec,
            cut_seq: 0,
            cut_base: 0,
            cut_pending: false,
            keeps: false,
            kept_cut: false,
            orphan: false,
            hold: None,
            hold_diag: None,
            hold_carry: None,
            last_cut_kept: false,
            off_hold: false,
            takeover: false,
            vs: None,
            stood: None,
            map_blocked: false,
            map_after_seq: None,
            resume_t: None,
            last_running_off: None,
            last_running_t: 0.0,
            settled_off: None,
            c_e: 0,
            generation: 0,
            applied: 0,
            fit_epoch: 0,
            fit_cause: "",
            shifts: 0,
            shift_cause: "",
            shifted: 0.0,
            meter: None,
            disp_ns: 0.0,
            owed: 0.0,
            repaid: 0.0,
            repay_t: 0.0,
            repay_rate: 0.0,
            repay_past: VecDeque::with_capacity(repay_room),
            repay_room,
            told_repay: std::cell::Cell::new(None),
            speed: crate::trim::RenderRate::default(),
            extra_to: None,
            extra_from: None,
            held_before: None,
            lead_to: None,
            ran_out: false,
            out_gap_ns: 0.0,
            out_gap_since: None,
            traced_map: None,
            format: fmt.format,
            channels: fmt.channels as usize,
            hide_shift: 0,
            faded_at: None,
            reland_seq: 0,
        })
    }

    /// The ring's last `n` frames (the newest content, not released: the caller makes sure)
    /// faded down to silence, in place (PCM only)
    pub fn fade_tail(&mut self, n: u64) {
        let n = n.min(self.core_w);
        for k in 0..n {
            let pos = ((self.core_w - n + k) % self.ring_frames) as usize;
            // SAFETY: pos < ring_frames: the frame lies inside the mapped ring
            let f = unsafe { std::slice::from_raw_parts_mut(self.ring.add(pos * self.fb), self.fb) };
            scale_frame(f, self.format, fade_gain(k, n));
        }
        self.faded_at = Some(self.core_w);
    }

    /// The record of re-land `seq` (yse_shm.h `yse_reland`) is still to be read: its mark is
    /// not behind the renderer's reads. A record is overwritten 16 later only once it is not
    pub fn reland_slot_free(&self) -> bool {
        let next = self.reland_seq.wrapping_add(1);
        if (next as usize) <= RELANDS {
            return true;
        }
        let old = self.h().reland[next as usize % RELANDS];
        old.mark <= self.read_pos() || self.orphan
    }

    /// A re-land record (yse_shm.h): written whole, then `reland_seq` (release); before any
    /// frame from `mark` on is released. True if it overwrote one the renderer had not
    /// reached (said as a defect by the caller)
    pub fn write_reland(&mut self, mark: u64, count: i64, vs_offset_ns: i64, kind: u32) -> bool {
        let lost = !self.reland_slot_free();
        let seq = self.reland_seq.wrapping_add(1);
        let rec = Reland { mark, count, vs_offset_ns, kind, _r: 0 };
        // SAFETY: the header lives as long as the mapping; the record's slot is the core's
        // to write (the renderer reads it after the sequence)
        unsafe { std::ptr::write_volatile(std::ptr::addr_of_mut!((*self.hdr).reland[seq as usize % RELANDS]), rec) };
        self.h().reland_seq.store(seq, Ordering::Release);
        self.reland_seq = seq;
        lost
    }

    /// everything written released (tests)
    #[cfg(test)]
    pub fn release_all_for_test(&mut self) {
        self.rel = self.core_w;
        self.h().rel.store(self.rel, Ordering::Release);
    }

    /// the newest re-land record written (its sequence and itself)
    pub fn last_reland(&self) -> Option<(u32, Reland)> {
        (self.reland_seq != 0).then(|| (self.reland_seq, self.h().reland[self.reland_seq as usize % RELANDS]))
    }

    /// every page of the mapping touched by a write of what it holds (the header kept), so
    /// none faults in later on the tick (`RingMaker`); nobody else maps it yet
    fn prefault(&self) {
        let mut off = 0;
        while off < self.map.len {
            unsafe {
                let p = self.map.ptr.add(off);
                std::ptr::write_volatile(p, std::ptr::read_volatile(p));
            }
            off += 4096;
        }
    }

    /// the memfd to pass to the renderer
    pub fn raw_fd(&self) -> RawFd {
        self.memfd.as_raw_fd()
    }

    #[allow(dead_code)]
    fn mapped(&self) -> usize {
        self.map.len
    }

    /// its header's address: the ring's own name in `cutlog`
    pub fn hdr_addr(&self) -> *const u8 {
        self.hdr as *const u8
    }

    fn h(&self) -> &Render {
        unsafe { &*self.hdr }
    }

    /// content frames released to the renderer
    pub fn released(&self) -> u64 {
        self.rel
    }

    /// content frames the renderer has read
    pub fn read_pos(&self) -> u64 {
        self.h().r.load(Ordering::Acquire)
    }

    /// the content frame at the renderer's output driver point at t (fractional), from the fit:
    /// told on at the nominal rate to the frames it reads, so while a repay is under way the
    /// frames it read and has not played out are told repaid as it read them (the frame playing
    /// at t is that much behind it: the repay's rate times the output's latency)
    pub fn heard_at(&self, t: u64) -> Option<f64> {
        let f = self.fit?;
        Some((t as f64 - f.off_at(t as f64) + self.repaid_at(t as f64)) / self.npf)
    }

    /// What the renderer's line (`told_at`) stands on: its mapping's fit (its epoch, and why it
    /// last started over), or its declared latency (None); and its timing's moves as a whole
    /// (`shift_timing`). A line that moved between two looks moved for these or, under one
    /// epoch with no move, as the fit took its samples
    /// what the moves of its timing as a whole moved its line by, all of them (ns, positive:
    /// every frame heard later; `shift_timing`)
    pub fn shifted_ns(&self) -> f64 {
        self.shifted
    }

    pub fn line(&self) -> RLine {
        RLine { fit: (self.fit.is_some() && !self.cut_blocks()).then_some((self.fit_epoch, self.fit_cause)), shifts: (self.shifts, self.shift_cause) }
    }

    /// The content frame at the renderer's driver point at t (fractional):
    /// from its mapping's fit, else from its reads at its declared latency
    /// (`declared_fit`), else its declared latency behind what it read;
    /// and whether that runs (a renderer that read nothing yet stands)
    pub fn told_at(&self, t: u64) -> (f64, bool) {
        if let (Some(f), Some(x)) = (self.fit, self.heard_at(t))
            && !self.cut_blocks()
        {
            return (x, f.running);
        }
        if let Some(f) = self.declared_fit.filter(|_| !self.cut_blocks()) {
            return ((t as f64 - f.off_at(t as f64) + self.repaid_at(t as f64)) / self.npf, true);
        }
        (self.read_pos() as f64 - self.declared as f64, false)
    }

    /// The renderer's reads since the last look, while its mapping is not
    /// there: the frames read in between, their mean frame heard the
    /// declared latency after the middle of the two looks (the core's tick:
    /// when in it the read came is not known closer), one sample of the line
    /// `told_at` reads until the mapping takes over: their mean over the
    /// mapping's window, at the nominal rate. Each sample is off by up to
    /// half a tick, and a renderer paced by its output reads in the pass
    /// after its level was reached (on the rig its passes beat with the
    /// core's ticks: a sawtooth of 40 frames over 500 ms), so the line is
    /// exact to about a tick, and the mean takes the beat out over the
    /// window; a drift is not read from such instants (the renderer's clock,
    /// tens of ppm, moves the line under a frame a second), the mapping
    /// measures it. A sample off the line by more than a tick (and the
    /// mapping's FIT_JUMP_NS) restarts it, as the mapping's fit restarts on
    /// a new latency: the renderer's own start (its output filling, its
    /// first reads heard sooner than declared), a backlog skipped (frames
    /// passed, not read)
    fn read_declared(&mut self, now: u64) {
        let r = self.read_pos();
        let last = self.decl_r.replace((r, now));
        if self.fit.is_some() || self.cut_pending {
            self.decl.clear();
            self.declared_fit = None;
            return;
        }
        let Some((r0, t0)) = last else { return };
        if r <= r0 {
            return;
        }
        let t = (t0 as f64 + now as f64) / 2.0;
        let mean = (r0 + r) as f64 / 2.0;
        // (read at t: what a repay moved by then taken back out, as the mapping's, `owe`)
        let off = t + self.declared as f64 * self.npf - mean * self.npf + self.repaid_by(t);
        self.repay_forget_before(t);
        let tick = now.saturating_sub(t0) as f64;
        if let Some(f) = self.declared_fit
            && (off - f.off_at(t)).abs() > tick.max(FIT_JUMP_NS)
        {
            self.decl.clear();
        }
        self.decl.push_back((t, off, true));
        while self.decl.len() > FIT_N || self.decl.front().is_some_and(|f| t - f.0 > FIT_WINDOW_NS) {
            self.decl.pop_front();
        }
        let n = self.decl.len() as f64;
        let (tm, om) = self.decl.iter().fold((0.0, 0.0), |a, x| (a.0 + x.0 / n, a.1 + x.1 / n));
        self.declared_fit = Some(Fit { off: om, running: true, slope: 0.0, t_ref: tm });
    }

    /// what `read_declared` placed is gone (a cut: the renderer reads on from
    /// elsewhere; a renderer back after one was lost)
    fn forget_declared(&mut self) {
        self.decl.clear();
        self.declared_fit = None;
        self.decl_r = None;
    }

    /// a cut no renderer will take (none attached, or lost): taken here, as
    /// the renderer would (its read position to the cut, acknowledged), so the
    /// landing behind it finishes and the stream can go to a backend. On the
    /// box (29d) a renderer detached before it took a prepare's cut: the
    /// landing waited for ever, the stream was never moved, nothing read it,
    /// and Kodi's sink waited in poll, its flushes and inits timing out
    pub fn cut_here(&mut self) {
        if !self.cut_pending {
            return;
        }
        let h = self.h();
        let to = h.cut_to.load(Ordering::Acquire);
        h.r.store(h.r.load(Ordering::Acquire).max(to), Ordering::Release);
        h.cut_ack.store(self.cut_seq, Ordering::Release);
        self.cut_pending = false;
        self.kept_cut = false;
        self.samples.clear();
        self.merged = 0;
        self.fit = None;
        self.forget_declared();
        self.forget_repay();
        self.hold_restart(crate::shm::now_raw_ns());
    }

    /// the mapping, read under its seqlock; the fit updated (and, until it
    /// is there, the reads at the declared latency: `read_declared`)
    pub fn read_mapping(&mut self, now: u64) {
        self.read_fit(now);
        if self.map_blocked {
            // under the pause hold its reads are a deepening's, no playing: not placed
            self.decl_r = Some((self.read_pos(), now));
        } else {
            self.read_declared(now);
        }
    }

    fn read_fit(&mut self, now: u64) {
        let h = self.hdr;
        if self.map_blocked {
            return;
        }
        if let Some(q) = self.map_after_seq {
            if unsafe { (*h).mseq.load(Ordering::Acquire) } == q {
                return;
            }
            self.map_after_seq = None;
        }
        let Some((valid, running, k, t_k)) = seq_read(unsafe { &(*h).mseq }, || unsafe {
            (std::ptr::read_volatile(&(*h).valid), std::ptr::read_volatile(&(*h).running), std::ptr::read_volatile(&(*h).k), std::ptr::read_volatile(&(*h).t_k))
        }) else {
            return;
        };
        // (each mapping's first read, its instant: YSE_CORE_MAP_TRACE, a test's; off, a load)
        if crate::engine::map_trace_on() {
            let q = unsafe { (*h).mseq.load(Ordering::Acquire) };
            if self.traced_map != Some(q) {
                self.traced_map = Some(q);
                crate::engine::map_trace(unsafe { (*h).slot }, q, crate::shm::now_raw_ns());
            }
        }
        // (read after the mapping: one the renderer published after its word comes with it)
        if let Some(d) = self.take_resumed(now) {
            crate::yse_log!(
                "renderer route: its output went on {:+.3} ms from where the release asked, it says: the ring's timing moves with it{}",
                d / 1e6,
                if d > 0.0 { ", owed back at 500 ppm" } else { "" }
            );
        }
        if self.cut_pending {
            if self.h().cut_ack.load(Ordering::Acquire) != self.cut_seq {
                return;
            }
            // the renderer took the cut: a mapping published after it counts
            self.cut_pending = false;
            self.last_t_k = t_k;
            // one it kept its latency across: the fit, moved by the cut's skip, stands
            if std::mem::take(&mut self.kept_cut) {
                return;
            }
            self.hold_restart(now);
            self.samples.clear();
            self.merged = 0;
            (self.fit_epoch, self.fit_cause) = (self.fit_epoch + 1, "a cut not kept");
            self.fit = None;
            self.forget_repay();
            self.last_t_k = t_k;
            return;
        }
        if valid == 0 || t_k == self.last_t_k {
            if let Some(f) = self.fit.as_mut() {
                f.running = running != 0 && valid != 0;
            }
            return;
        }
        self.last_t_k = t_k;
        // (what a repay moved by the read of frame k taken back out: the fit stays on the
        // output's own line, `owe`)
        let off = t_k as f64 - k as f64 * self.npf + self.repaid_by_read(k as f64, now);
        self.repay_forget_before(self.read_time(k as f64, now));
        if self.hold.is_some() {
            let epoch = self.fit_epoch;
            // (one hold's record: a hold made since the last sample starts its own)
            if self.hold_diag.is_some_and(|d| self.hold.is_some_and(|h| d.since < h.since)) {
                self.hold_diag = None;
            }
            let d = self.hold_diag.get_or_insert(HoldDiag { since: now, next: now + HOLD_REPORT_NS, epoch, ..Default::default() });
            d.samples += 1;
            d.last = now;
            if running != 0 {
                d.running += 1;
                if let Some(p) = self.last_running_off {
                    let gap = (off - p).abs();
                    d.min_gap_ns = Some(d.min_gap_ns.map_or(gap, |m: f64| m.min(gap)));
                }
            }
        } else {
            self.hold_diag = None;
            self.hold_carry = None;
        }
        // The same content frame told heard again far from where it was told before is no
        // estimate of its departure: the renderer's reads stopped (its output plays its own
        // silence) and its mapping runs on with the time. Taken, its offset grows with the time
        // it does not read: the fit restarted on it and said the next frame heard that much
        // later (the box 12-09: binaurald not reading after a kept cut, 7 samples, a timed start
        // answered 5328 ms ahead after a 4.9 s paused seek, then Kodi's 2.8 s correction)
        // (a frame found so stays so: across a cut too, which forgets its first word, the
        // renderer still telling it then)
        if running != 0
            && (self.stale_k == Some(k)
                || self.same_k.is_some_and(|(sk, _, so, n)| sk == k && (off - so / n).abs() > FIT_JUMP_NS))
        {
            let so = self.same_k.filter(|s| s.0 == k).map_or(off, |s| s.2 / s.3);
            if self.stale_k != Some(k) {
                self.stale_k = Some(k);
                crate::yse_log!(
                    "renderer route: frame {k} told heard again {:.3} ms from where it was told: its reads stopped, no sample of when it plays",
                    (off - so) / 1e6
                );
            }
            return;
        }
        if self.take_out_gap(off, t_k, running != 0) {
            return;
        }
        if running != 0 {
            let agrees = self.last_running_off.is_some_and(|p| (off - p).abs() < SETTLED_NS);
            if agrees && self.settled_off.is_none() {
                // the fit starts from the settled pair: what came before (an
                // output starting) is not its latency
                self.samples.clear();
                self.merged = 0;
                (self.fit_epoch, self.fit_cause) = (self.fit_epoch + 1, "its output settled (the fit from the settled pair)");
                self.samples.push_back((self.last_running_t, self.last_running_off.unwrap(), true));
            }
            if agrees {
                self.settled_off = Some(off);
            }
            self.last_running_off = Some(off);
            self.last_running_t = t_k as f64;
        }

        if let Some(f) = self.fit
            && (off - f.off_at(t_k as f64)).abs() > FIT_JUMP_NS
        {
            self.samples.clear();
            self.merged = 0;
            (self.fit_epoch, self.fit_cause) = (self.fit_epoch + 1, "a new latency (a mapping off the fit)");
            // the new line starts at the new latency, any gap told before it in it
            self.out_gap_ns = 0.0;
            self.out_gap_since = None;
            // a new latency: what the renderer holds is measured again from it, as after a
            // cut; the two clocks' rate it learned (eps_i) is kept, the walk toward the level
            // before (its proportional part) is not. Kept, the target the renderer settled at
            // before its latency moved (the renderer: Kodi's PCM idle on the ring, then a start
            // holding its prime) was walked back to over tens of seconds, the renderer's
            // queue with it (box pc-502: 128.9 to 112 ms, 0.42 ms a second)
            if self.held_target.is_some() || self.held.is_some() {
                (self.held, self.held_target) = (None, None);
                self.eps = self.eps_i;
            }
        }
        // One sample per content frame: a renderer whose reads stand still (its output playing
        // out its queue, as at the pause hold's release) publishes the same frame again at each
        // look, its departure estimated anew. Each was a sample of its own: hundreds of them at
        // one instant (735 in 100 ms at a deepened hold's release on the rig, 1 ms apart in
        // their noise) outweighed the 2.5 s of the window and pulled the line's drift (-2.8e-5
        // to -5.6e-6), the told delay 0.4 frame long for the window's length. The estimates of
        // one frame are one sample, their mean.
        let one = running != 0 && self.same_k.is_some_and(|(sk, ..)| sk == k) && self.samples.back().is_some_and(|b| b.2);
        if one {
            let (_, st, so, n) = self.same_k.as_mut().unwrap();
            (*st, *so, *n) = (*st + t_k as f64, *so + off, *n + 1.0);
            let (t, o) = (*st / *n, *so / *n);
            self.samples.pop_back();
            self.samples.push_back((t, o, true));
            self.merged += 1;
        } else {
            self.same_k = Some((k, t_k as f64, off, 1.0));
            self.samples.push_back((t_k as f64, off, running != 0));
        }
        while self.samples.len() > FIT_N || self.samples.front().is_some_and(|f| t_k as f64 - f.0 > FIT_WINDOW_NS) {
            self.samples.pop_front();
        }
        self.fit = Some(fit_line(&self.samples, running != 0, self.npf));
        if running != 0 {
            self.measure(t_k as f64);
            self.hold(k, t_k, now);
        }
    }

    /// The renderer's output ran dry for `ns` (the holder played its silence fill under it,
    /// `dry_frames`): every frame it plays from then on leaves that much later, so its mapping
    /// steps by it. Averaged into the fit's window as any other sample, a step under
    /// `FIT_JUMP_NS` moved the told delay over the window's 2.5 s (the rig: 35 frames dry after
    /// a holder tick 9 ms late, the told delay up to 32 frames short for 3 s). Told as it shows
    /// (`Engine::render_out_gaps`), in parts; a negative part takes back what was told over
    /// what the holder counted
    pub fn output_gap(&mut self, ns: f64) {
        if self.fit.is_some() {
            self.out_gap_ns += ns;
        }
    }

    /// The gap told (`output_gap`) taken into the fit as the mapping shows it: a running sample
    /// off the line in the gap's direction, by more than half a frame (a mapping in whole
    /// frames) and by no more than what is told and a frame, moves the line (the window, the
    /// meter's level, the settled offset) by what it shows, at most what is told; the rest
    /// stays told. A run dry counted over several ticks (the rig: a core 15 ms late, 7 runs dry,
    /// 320 frames in all) shows in the mapping in steps: each is taken as it shows, none folded
    /// into the line part of the way. A sample published before the gap (still on the old line)
    /// moves nothing (the renderer publishes at its own pace: such samples can come after the
    /// count). The line's drift is kept, and the displacement (`measure`) counts the move: the
    /// audio is heard later. What is told and never shows within the fit's window is dropped.
    /// Never leaves a sample out (false)
    fn take_out_gap(&mut self, off: f64, t_k: u64, running: bool) -> bool {
        if self.out_gap_ns == 0.0 {
            return false;
        }
        let Some(f) = self.fit else {
            self.out_gap_ns = 0.0;
            self.out_gap_since = None;
            return false;
        };
        let since = *self.out_gap_since.get_or_insert(t_k as f64);
        let dev = off - f.off_at(t_k as f64);
        let g = self.out_gap_ns;
        if !running || dev * g <= 0.0 || dev.abs() * 2.0 <= self.npf || dev.abs() > g.abs() + self.npf {
            if t_k as f64 - since > FIT_WINDOW_NS {
                self.out_gap_ns = 0.0;
                self.out_gap_since = None;
            }
            return false;
        }
        let d = if dev.abs() > g.abs() { g } else { dev };
        self.out_gap_ns = if (g - d).abs() * 2.0 < self.npf { 0.0 } else { g - d };
        if self.out_gap_ns == 0.0 {
            self.out_gap_since = None;
        }
        for x in self.samples.iter_mut() {
            x.1 += d;
        }
        if let Some((_, _, so, n)) = self.same_k.as_mut() {
            *so += d * *n;
        }
        self.last_running_off = self.last_running_off.map(|o| o + d);
        self.settled_off = self.settled_off.map(|o| o + d);
        self.fit = Some(Fit { off: f.off + d, ..f });
        false
    }

    /// The fit's offset at `t` against the last one in the same fit: what
    /// the audio moved by since (`meter`)
    fn measure(&mut self, t: f64) {
        let Some(f) = self.fit.filter(|f| f.running) else { return };
        let off = f.off_at(t);
        if let Some((ep, last)) = self.meter
            && ep == self.fit_epoch
        {
            self.disp_ns += off - last;
        }
        self.meter = Some((self.fit_epoch, off));
    }

    /// the audio's displacement since the landing (`meter`), once the mapping measured one
    pub fn displacement_ns(&self) -> Option<f64> {
        self.meter.map(|_| self.disp_ns)
    }

    /// A release that took effect `ns` later than asked (a late tick: it cannot be placed in
    /// the past): the content stands that much late on the clock; it is owed back at once,
    /// played `OWED` faster by the renderer (`owed_ask`) until repaid, as binaurald owes back
    /// a late pass (warp::OWED: 500 ppm, about 0.9 cent, under pitch discrimination)
    pub fn owe(&mut self, ns: f64, now: u64) {
        self.settle_repay(now as f64);
        self.owed += ns;
    }

    /// A release's place measured again (vshold.rs `vs_place_tick`): what it is late against
    /// the place asked went from `was` to `late` ns. The ring's timing moves by the change, as
    /// at the first measure (`release_placed`), and what is owed for it by the late part's
    /// change, max(0, late) - max(0, was): owed more, or less down to none left (what was
    /// repaid of it beyond its lateness stands told, as an early release's place does).
    /// Shifted alone, a measure later than the first was never owed back and one earlier
    /// repaid what was not late
    pub fn placed_again(&mut self, was: f64, late: f64, now: u64, why: &'static str) {
        self.shift_timing(late - was, why);
        let d = late.max(0.0) - was.max(0.0);
        if d > 0.0 {
            self.owe(d, now);
        } else if d < 0.0 {
            self.settle_repay(now as f64);
            self.owed = (self.owed + d).max(0.0);
        }
    }

    /// what was repaid since the last tick (`owed_ask`) taken off what is owed, up to it, and the
    /// repay's line carried to `t`: a change of what is owed counts from there
    fn settle_repay(&mut self, t: f64) {
        let paid = (self.repaid_at(t) - self.repaid).min(self.owed).max(0.0);
        self.owed -= paid;
        self.repay_line(t, self.repaid + paid, self.repay_rate);
    }

    /// the repay's line from `t` on: `repaid` by then, `rate` since; the line before kept for
    /// the frames read under it (`repay_past`)
    fn repay_line(&mut self, t: f64, repaid: f64, rate: f64) {
        // (a tick that leaves the line as it ran keeps it: one line for a steady repay)
        if repaid != self.repaid_at(t) || rate != self.repay_rate {
            if self.repay_past.len() >= self.repay_room {
                self.repay_merge_oldest();
            }
            self.repay_past.push_back((self.repay_t, self.repaid, self.repay_rate));
        }
        (self.repay_t, self.repaid, self.repay_rate) = (t, repaid, rate);
    }

    /// The two oldest lines made one, from the first's start to where the line after them
    /// starts: exact at both ends, straight between (a line a tick: within the tick's own
    /// change of rate there). Only when the lines kept fill their room, which a line each tick
    /// over the ring's reads does not: the lines an event adds (`owe`, `placed_again`,
    /// `rate_asked_elsewhere`) on the same ticks
    fn repay_merge_oldest(&mut self) {
        let (Some(&(t0, r0, _)), Some(&(_, _, rate1))) = (self.repay_past.front(), self.repay_past.get(1)) else { return };
        let (t2, r2) = self.repay_past.get(2).map_or((self.repay_t, self.repaid), |l| (l.0, l.1));
        let rate = if t2 > t0 { (r2 - r0) / (t2 - t0) } else { rate1 };
        self.repay_past.pop_front();
        self.repay_past[0] = (t0, r0, rate);
    }

    /// what was repaid by `t` (ns), all repays together: the last tick's, run on at the rate
    /// the renderer said it applied then
    pub fn repaid_at(&self, t: f64) -> f64 {
        self.repaid + (t - self.repay_t) * self.repay_rate
    }

    /// what was repaid by `t` (ns), `t` before the last tick as well: on the line that ran then
    fn repaid_by(&self, t: f64) -> f64 {
        if t >= self.repay_t {
            return self.repaid_at(t);
        }
        match self.repay_past.iter().rev().find(|l| l.0 <= t).or(self.repay_past.front()) {
            Some(&(t0, r0, rate)) => r0 + (t - t0) * rate,
            None => self.repaid_at(t),
        }
    }

    /// the lines no read from `t` on needs (the mapping's frames come in order, each read later)
    fn repay_forget_before(&mut self, t: f64) {
        if t >= self.repay_t {
            self.repay_past.clear();
        }
        while self.repay_past.get(1).is_some_and(|l| l.0 <= t) {
            self.repay_past.pop_front();
        }
    }

    /// What was repaid (ns) by the renderer's read of ring frame `k` (fractional): a frame it
    /// read, when it read it, back from its read position at the rate it applies; a frame it has
    /// not read yet, what the repay under way takes off the frames before it too, faster by the
    /// rate it applies for the repay, up to what is left owed
    pub fn repaid_by_read(&self, k: f64, now: u64) -> f64 {
        let t = now as f64;
        let behind = self.read_pos() as f64 - k;
        if behind > 0.0 {
            return self.repaid_by(self.read_time(k, now));
        }
        // (at the rate the renderer says it applies for it: none until it takes the ask, a
        // publish later; none ever for one outside the contract that plays no rate, its
        // content where it was and told so)
        let (r, left) = self.repay_left(now);
        self.repaid_at(t) + (-behind * self.npf * r / (1.0 + r)).min(left)
    }

    /// the repay under way at `now`: the rate the renderer applies for it, and what is left owed
    /// (ns) past what it repaid by then
    fn repay_left(&self, now: u64) -> (f64, f64) {
        let t = now as f64;
        (self.repay_rate.max(0.0), (self.owed - (self.repaid_at(t) - self.repaid)).max(0.0))
    }

    /// when the renderer read ring frame `k` (raw ns; now for one it has not read): back from
    /// its read position at the rate it applies
    fn read_time(&self, k: f64, now: u64) -> f64 {
        now as f64 - (self.read_pos() as f64 - k).max(0.0) * self.npf / (1.0 + self.rate_applied())
    }

    /// How much later (ns) ring frame `k` is heard than the timeline last told says (the line
    /// told for its write point, `publish_timeline`, at the nominal rate back to `k`): what the
    /// repay takes off the frames between `k` and that point (none on a line told with none)
    pub fn told_repay_ns(&self, k: f64, now: u64) -> f64 {
        self.told_repay.get().map_or(0.0, |at_e| at_e - self.repaid_by_read(k, now))
    }

    /// The renderer's rate asked by another (the HDMI copy leading, engine/beside.rs
    /// `hdmi_leads`): nothing is owed back by a rate of this route's. The copy's follower
    /// corrects the renderer against the HDMI's clock, a late release's step in what it
    /// measures; owed here as well, it would be repaid twice. What was repaid stays counted
    pub fn rate_asked_elsewhere(&mut self, now: u64) {
        self.owe_none(now);
    }

    /// nothing owed from `now` on, the repay's line stopped there: what was repaid stays
    /// counted (the fit's offsets have it taken out)
    fn owe_none(&mut self, now: u64) {
        let t = now as f64;
        let repaid = self.repaid_at(t);
        self.repay_line(t, repaid, 0.0);
        self.owed = 0.0;
    }

    /// The fit dropped (a cut not kept, a renderer back after one was lost): the content a
    /// late release displaced is gone with it, and the offsets a new fit measures have nothing
    /// repaid taken out. Kept, the repay ran on into the content after the cut (500 ppm fast
    /// from its landing on) and the new fit's offsets had the old repay taken out
    fn forget_repay(&mut self) {
        (self.owed, self.repaid, self.repay_t, self.repay_rate) = (0.0, 0.0, 0.0, 0.0);
        self.repay_past.clear();
        self.told_repay.set(None);
    }

    /// What the renderer applies of the law's own (`trim::RenderRate::set_applied`): what it
    /// says it applies less the repay's part, the rate `repaid_at` counted repaid since the
    /// last tick (`repay_rate`). The law reads the clock as dD/dt + this, D from the fit whose
    /// offsets have `repaid_at` taken out: dD/dt = clock - applied + repay_rate, so the repay
    /// drops out whatever the renderer did of it. Less the rate asked for the repay instead,
    /// a renderer that does not follow the rate (it says it applies none) was read as running
    /// 500 ppm off its clock while anything was owed
    pub fn law_applied(&self) -> f64 {
        self.rate_applied() - self.repay_rate
    }

    /// The rate asked on top of the trim's while something is owed (`owe`): `OWED` until the
    /// repay is through, else 0. What the renderer said it applied beyond `law` since the last
    /// tick is what was repaid
    pub fn owed_ask(&mut self, now: u64, law: f64) -> f64 {
        let t = now as f64;
        let paid = (self.repaid_at(t) - self.repaid).min(self.owed).max(0.0);
        self.owed -= paid;
        // (a renderer that says it applies none plays no ask of ours, the repay's least of all:
        // nothing of it repaid. Every ask while something is owed is the law's and OWED, the
        // law within its budget under OWED: never none. Counted as what it applies less the
        // law, one playing no rate had the law's own ask, negated, counted repaid: the drift
        // read 2 ppm off its clock, the content told repaid where it stood)
        let applied = self.rate_applied();
        let rate = if self.owed > 0.0 && applied != 0.0 { (applied - law).max(0.0) } else { 0.0 };
        self.repay_line(t, self.repaid + paid, rate);
        // (no mapping told needs a line from before the read of the oldest frame the ring holds:
        // the ring keeps every frame the renderer read and has not played out, `room`. Forgotten
        // only at a mapping, a renderer that stops publishing them while something is owed kept
        // a line a tick for as long as it lasted)
        self.repay_forget_before(self.read_time(self.read_pos().saturating_sub(self.ring_frames) as f64, now));
        if self.owed > 0.0 { OWED } else { 0.0 }
    }

    /// a new landing: the displacement counts from here. What a late release owes stays owed:
    /// a landing (a resume's LAND among them, and every tick until it settles) keeps the ring's
    /// timeline, which the lateness moved; only a cut the fit is dropped at ends it
    /// (`forget_repay`). Ended here, a resume 6 ms late was left 5.9 ms off for good and the
    /// HDMI copy placed on the repaid timeline 4 to 5 frames off it (the beside rig, 12-11)
    pub fn reanchor(&mut self) {
        self.disp_ns = 0.0;
        self.speed.reanchor();
    }

    /// the floor the renderer's output keeps (us), as the ring carries it (`yse_render.floor_us`)
    pub fn set_stood(&self, stood: bool) {
        self.h().stood.store(stood as u32, Ordering::Release);
    }

    /// the player's session as the page says it (`yse_render.session`): None with no page read
    pub fn set_session(&self, open: Option<bool>) {
        let v = open.map_or(0, |o| crate::shm::SESSION_SAID | if o { crate::shm::SESSION_OPEN } else { 0 });
        self.h().session.store(v, Ordering::Release);
    }

    pub fn set_floor_us(&self, us: u32) {
        self.h().floor_us.store(us, Ordering::Release);
    }

    /// the rate asked of the renderer (a fraction, positive: faster), as the ring carries it
    pub fn ask_rate(&self, rate: f64) {
        self.h().rate_ask_ppb.store((rate * 1e9).round() as i64, Ordering::Release);
    }

    /// the rate the renderer says it applies (a fraction)
    pub fn rate_applied(&self) -> f64 {
        self.h().rate_applied_ppb.load(Ordering::Acquire) as f64 / 1e9
    }

    /// the mapping's offset to land on: the fit's, once it holds
    /// LAND_SAMPLES offsets from the settled pair on (one pair is a sample of
    /// the renderer's publish jitter; the told delay then reads the fit)
    pub fn landing_off(&self) -> Option<f64> {
        self.settled_off?;
        (self.samples.len() + self.merged >= LAND_SAMPLES).then(|| self.fit.map(|f| f.off_at(self.last_running_t))).flatten()
    }

    /// A hold ended by a latch, or by a timed start's cut, applied since it was made: the hold
    /// that cut makes takes its place (`hold_since`)
    pub fn end_hold_for_latch(&mut self) {
        if let Some(h) = self.hold.take() {
            self.hold_carry = Some(h.since);
        }
    }

    /// When a hold made now began, as `unmeasured` counts it: the start of the hold it takes the
    /// place of (`end_hold_for_latch`), else now. The renderer's mapping does not start over
    /// with the player's latch: "no sample for 2 s" counts from its last sample in the hold
    /// before, and "no mapping in 6 s" from that hold's start. Counted from the new hold's start,
    /// with the record before filtered out as another hold's, a renderer whose mapping stopped
    /// in the hold before was given the 6 s of a renderer not yet mapping (the box, soak15
    /// 12-11: 77 holds of 6001 ms, their samples all in the hold before)
    pub fn hold_since(&mut self, now: u64) -> u64 {
        let carried = self.hold_carry.take();
        if self.last_cut_kept { carried.unwrap_or(now) } else { now }
    }

    /// The renderer starts over (a cut it keeps no latency across, taken by it or here): what
    /// its mapping gave before is no record of its new output. A hold's bounds count from now:
    /// "no sample for 2 s" from a sample of the new output only, "no mapping in 6 s" from the
    /// restart. Kept, a record whose last sample was older than HOLD_MAP_GAP_NS ended the hold
    /// at once, and one with a sample a second old gave the renderer's restart 1 s, not 6
    fn hold_restart(&mut self, now: u64) {
        self.hold_diag = None;
        self.hold_carry = None;
        if let Some(h) = self.hold.as_mut() {
            h.since = now;
        }
    }

    /// A hold whose renderer stopped saying when it plays (`HOLD_MAP_GAP_NS`,
    /// `HOLD_FIRST_MAP_NS`): why, as text to log; None while it is measured (a hold waiting on
    /// the player's content or a timed start's answer waits on nothing of the renderer's), or
    /// its mapping still comes
    pub fn unmeasured(&self, now: u64) -> Option<String> {
        let h = self.hold?;
        if fault_hold_unbounded() {
            return None;
        }
        if self.landing_off().is_some() && !self.cut_blocks() {
            return None;
        }
        // (a record from a hold before this one is not this one's)
        match self.hold_diag.filter(|d| d.since >= h.since) {
            Some(d) if now.saturating_sub(d.last) > HOLD_MAP_GAP_NS => Some(format!(
                "its mapping stopped: no sample for {:.0} ms after {} in the hold ({} of {LAND_SAMPLES} since a settled pair){}",
                now.saturating_sub(d.last) as f64 / 1e6,
                d.samples,
                self.samples.len() + self.merged,
                if self.cut_pending { "; a cut not taken" } else { "" }
            )),
            None if now.saturating_sub(h.since) > HOLD_FIRST_MAP_NS => {
                Some(format!("no mapping from the renderer in {:.0} ms{}", now.saturating_sub(h.since) as f64 / 1e6, if self.cut_pending { "; a cut not taken" } else { "" }))
            }
            _ => None,
        }
    }

    /// While a switch is held: once a second, why its landing is not there
    /// yet (the conditions of `landing_off`), as text to log; None otherwise
    pub fn hold_report(&mut self, now: u64) -> Option<String> {
        self.hold?;
        let (cut, settled, n, epoch) = (self.cut_pending, self.settled_off.is_some(), self.samples.len(), self.fit_epoch);
        let d = self.hold_diag.as_mut()?;
        if now < d.next {
            return None;
        }
        d.next = now + HOLD_REPORT_NS;
        Some(format!(
            "{:.0} ms of mapping: {} samples ({} of a running output), the closest two running offsets {}, {} fit restarts, a settled pair {}, {} of {LAND_SAMPLES} samples since it{}",
            now.saturating_sub(d.since) as f64 / 1e6,
            d.samples,
            d.running,
            d.min_gap_ns.map_or("none yet".to_string(), |g| format!("{:.1} us apart (settles under {:.0})", g / 1e3, SETTLED_NS / 1e3)),
            epoch - d.epoch,
            if settled { "yes" } else { "no" },
            n,
            if cut { "; a cut not taken" } else { "" }
        ))
    }

    /// One mapping sample of a running output: what the renderer holds (its
    /// last read frame to the frame it plays now), smoothed over a second;
    /// where it settled HELD_SETTLE_NS after it started playing is held by
    /// the release clock's rate, corrected over HELD_TAU_S, within HELD_PPM.
    fn hold(&mut self, k: i64, t_k: u64, now: u64) {
        // the release clock not running yet (moved past now by a pause hold's
        // release: the renderer's held output and its lead-in play first) is
        // no level of its holding: the next frame it reads is not released
        // until then, and its mapping says it is heard that much later. On
        // the rig such a sample (26338 frames, 549 ms) seeded the level after
        // a withdrawn deepening, and the first report after the restart read
        // 75 to 260 frames high
        if self.clock.is_some_and(|(t, _)| now < t) {
            return;
        }
        // nor is one stopped with the player's content run out (`release`): the renderer plays
        // out what it held, its level falling to nothing, the clocks' rate no part of it
        if self.clock.is_none() {
            return;
        }
        let r = self.read_pos() as f64;
        let held = r - k as f64 + (t_k as f64 - now as f64) / self.npf;
        // smoothed with a one-second time constant, whatever the renderer's publish rate
        let dt = now.saturating_sub(self.held_at) as f64 / 1e9;
        let h = match self.held {
            None => {
                self.held_since = now;
                held
            }
            Some(h) => h + (held - h) * (1.0 - (-(now.saturating_sub(self.held_at) as f64) / 1e9).exp()),
        };
        self.held_at = now;
        self.held = Some(h);
        match self.held_target {
            None if now.saturating_sub(self.held_since) >= HELD_SETTLE_NS => self.held_target = Some(h),
            None => {}
            Some(t) => {
                // a PI loop: the proportional part walks an error out over HELD_TAU_S,
                // the integral one learns the two clocks' rate, so none is left standing
                let e = (h - t) / self.rate as f64;
                let lim = HELD_PPM * 1e-6;
                self.eps_i = (self.eps_i - e * dt.min(1.0) / (HELD_TAU_S * HELD_TAU_S)).clamp(-lim, lim);
                self.eps = (self.eps_i - e / HELD_TAU_S).clamp(-lim, lim);
            }
        }
    }

    /// Moves `rel`, as a capture's clock would: the lead at the first content,
    /// then the nominal rate corrected by `eps` (`hold`). It never waits on
    /// the mapping, so a renderer that ran dry is fed again at once. Never
    /// back, never past what is written: content that was not there (the
    /// player paused or late) is released as it comes, not in a burst. The
    /// lead is owed until its content is there (`lead_to`), the clock waiting
    /// at it meanwhile: a start whose content was not all in yet at the
    /// clock's first tick kept only what was (after a seek on the renderer
    /// route the hold writes its silence a few ms ahead, and the lead was
    /// lost for the stream's life: a renderer paced by its reads then held
    /// that much less, 280 frames against its 1504 on the rig).
    /// whether the release clock runs (it starts at the first content after a start or a cut)
    pub fn release_running(&self) -> bool {
        self.clock.is_some()
    }

    /// The release reaches `ns` past now (`release`): the time until the
    /// core's next tick at worst, a tick and the worst lateness measured
    /// (`Config::core_late_ns`, only grows). `rel` moves only at a tick: a
    /// release that said the clock's value at the tick was behind the clock
    /// until the next one, by as much as a late tick stood (on the rig a 7 ms
    /// stand, the core tick 6 ms late, left a renderer paced by its output
    /// reading at its floor 9 frames from short, and under load 2 short: a
    /// zero run inside the programme). Said this far ahead, `rel` is never
    /// behind the renderer's clock at any instant a tick can stand
    pub fn set_release_ahead(&mut self, ns: u64) {
        self.ahead_ns = ns;
    }

    pub fn release(&mut self, now: u64) {
        self.release_extra();
        let (t, mut f) = match self.clock {
            // moved past now by a pause hold's release (`unpause`): it runs from there
            Some((t, _)) if now < t => return,
            Some(c) => c,
            None if self.core_w > self.rel => {
                if std::mem::take(&mut self.ran_out) {
                    // the renderer starts over there: a cut at what it has read (nothing of
                    // the programme in it: all it holds is what it played out, then its own
                    // silence), so it takes the content as at a start, its prime first
                    let r = self.rel;
                    crate::pump::Output::commit(self, self.c_e, self.generation, self.applied, Some(r), self.hide_shift);
                    crate::yse_log!("renderer route: the player's content back after the renderer had read and played all of it: the ring cut at {r}, the renderer starts over with its lead ({} frames)", self.lead);
                }
                self.lead_to = Some(self.rel + self.lead);
                (now, (self.rel + self.lead) as f64)
            }
            None => return,
        };
        f += now.saturating_sub(t) as f64 * self.rate as f64 / 1e9 * (1.0 + self.eps);
        let owed = self.lead_to.filter(|&l| l > self.core_w).unwrap_or(0);
        f = f.min(self.core_w.max(owed) as f64);
        self.clock = Some((now, f));
        // the clock's value at the next tick at worst (`set_release_ahead`), at its rate
        let reach = f + self.ahead_ns as f64 * self.rate as f64 / 1e9 * (1.0 + self.eps);
        let r = (reach.floor().max(0.0) as u64).min(self.core_w).max(self.rel);
        if r != self.rel {
            self.rel = r;
            self.h().rel.store(r, Ordering::Release);
        }
        if self.lead_to.is_some_and(|l| self.rel >= l) {
            self.lead_to = None;
        }
        // The player's content ran out under the clock (the player paused or late, no pause
        // hold: the renderer on its own device), and the renderer has read all of it: what it
        // held ahead of what it plays, its lead, it plays out, then its own silence. Run on at
        // the real-time rate from there when the content came back, the renderer went on in the
        // session that ran dry, with no lead and no prime: binaurald starved at the first block
        // of every resume (the box 12-07, S/PDIF, TrueHD: "1080 of 1360 frames ... padded 5056,
        // prime 4776"). Before 5115e36 the player's plugin said its resume a stall, Kodi
        // prepared its device again, and the GEN's cut started the renderer over: 0 starves
        // (image 001054), Kodi's 200 ms written before the pause dropped with it. The clock stops
        // here; at the content's return the ring is cut where the renderer has read and the
        // clock starts again with the lead, as at a start
        if f >= self.core_w as f64 && self.rel == self.core_w && self.read_pos() >= self.rel && self.lead_to.is_none() && self.extra_to.is_none() {
            self.clock = None;
            self.ran_out = true;
        }
    }

    /// The renderer's input made `n` frames deeper in place (YSE_RMSG_DEEPEN,
    /// under the pause hold): `n` frames more of the player's content are
    /// released ahead of what it plays, from what the player had written
    /// past the release at once, the rest as it comes (`release_extra`), and
    /// the release clock runs on that much ahead, so the renderer holds `n`
    /// more from then on, never less. What it holds is measured again (its
    /// level settles where it now is: `hold`); the two clocks' rate is kept.
    pub fn deepen(&mut self, n: u64) {
        self.extra_from.get_or_insert(self.rel);
        self.held_before.get_or_insert((self.held, self.held_since, self.held_at, self.held_target));
        self.extra_to = Some(self.extra_to.unwrap_or(self.rel) + n);
        if let Some((t, f)) = self.clock {
            self.clock = Some((t, f + n as f64));
        }
        if let Some(p) = self.vs.as_mut() {
            p.deepen += n;
        }
        (self.held, self.held_target) = (None, None);
        self.release_extra();
    }

    /// A deepening's frames released as far as the player's content is in
    /// the ring (`deepen`); done once all are
    pub fn release_extra(&mut self) {
        let Some(x) = self.extra_to else { return };
        let r = x.min(self.core_w).max(self.rel);
        if r != self.rel {
            self.rel = r;
            self.h().rel.store(r, Ordering::Release);
        }
        if r >= x {
            self.extra_to = None;
        }
    }

    /// This hold's deepenings taken back before the renderer was told of them
    /// (the hold ended first): `rel` back where it was, the release clock as
    /// it was; the renderer reads nothing in the hold before a grant
    /// (yse_shm.h), so nothing released for them was read. False, and nothing
    /// changed, if it was (a renderer that read ahead of its grant).
    pub fn withdraw(&mut self) -> bool {
        let Some(from) = self.extra_from else { return true };
        if self.read_pos() > from {
            return false;
        }
        let n = self.extra_to.unwrap_or(self.rel) - from;
        if let Some((t, f)) = self.clock {
            self.clock = Some((t, f - n as f64));
        }
        self.rel = from;
        self.h().rel.store(from, Ordering::Release);
        (self.extra_to, self.extra_from) = (None, None);
        if let Some((h, since, at, target)) = self.held_before.take() {
            (self.held, self.held_since, self.held_at, self.held_target) = (h, since, at, target);
        }
        if let Some(p) = self.vs.as_mut() {
            p.deepen = 0;
        }
        true
    }

    /// The deepenings stand (told to the renderer, or the hold over with them):
    /// none to withdraw any more
    pub fn deepen_stands(&mut self) {
        self.extra_from = None;
        self.held_before = None;
    }

    /// The lead not released yet: all of it before the release clock starts (its first
    /// content after a start or a cut), what of it is still owed after (`lead_to`). The
    /// pump takes this much more of the player's content past the release, so the lead
    /// is there at the clock's first tick, whole: filled only its target ahead of the
    /// release (a tick and the lateness allowed, 240 frames), the 960-frame lead came in
    /// over four ticks, and the rig's stand-in, whose first block read fell 2 ms after
    /// the clock's start, found 480 frames of its 512 (a 32-frame zero run at the start)
    pub fn lead_owed(&self) -> u64 {
        match self.clock {
            None => self.lead,
            Some(_) => self.lead_to.map_or(0, |l| l.saturating_sub(self.rel)),
        }
    }

    /// frames of a deepening not released yet (the player has not written them)
    pub fn extra_owed(&self) -> u64 {
        self.extra_to.map_or(0, |x| x.saturating_sub(self.rel))
    }

    /// where the deepenings take `rel` (where it is, all released)
    pub fn extra_to(&self) -> u64 {
        self.extra_to.unwrap_or(self.rel)
    }

    /// The pause hold begins: the release clock stops where it is (`release`
    /// is not called while held), the content at the driver point at the
    /// stop is what the player's delay counts from.
    pub fn pause(&mut self, t_stop: u64, now: u64, cuts: u64) {
        let x_stop = self.told_at(t_stop).0;
        self.vs = Some(Paused { t_stop, x_stop, paced: crate::pump::PacedHold::new(now, cuts), deepen: 0, deepen_ask: 0, deepen_told: false, pad_ns: 0.0 });
        self.map_blocked = true;
    }

    /// the pause hold's release has taken effect (the renderer's held output
    /// placed, its timeline published since): its mappings are read again,
    /// from the next one it publishes
    pub fn open_mapping(&mut self) {
        self.map_blocked = false;
        self.map_after_seq = Some(self.h().mseq.load(Ordering::Acquire));
    }

    /// The release took effect `d` ns from where it asked (+ late): measured by the engine where
    /// it holds the renderer's output (vshold.rs `vs_gate_tick`), said by the renderer where its
    /// output is on a device of its own (`take_resumed`). The ring's timing moves by it, so the
    /// renderer is fed as before the stop relative to what it plays and the told delay follows
    /// it at once; what is late is owed back (`owe`: played faster, never left)
    pub fn release_placed(&mut self, d: f64, now: u64, why: &'static str) {
        self.shift_timing(d, why);
        if d > 0.0 {
            self.owe(d, now);
        }
    }

    /// Proto 6: the pause hold's release sent its RESUME for instant `t` (one no cut ended):
    /// the renderer's word on where its held output went on is awaited, tagged with `t`
    /// (`take_resumed`); a word of an earlier release is not this one's
    pub fn resume_sent(&mut self, t: i64) {
        self.resume_t = (self.h().proto >= crate::shm::PROTO_CUTS).then_some(t);
    }

    /// Proto 6: the renderer's word on where its held output went on after the RESUME awaited
    /// (`resume_sent`; `yse_render.resumed_*`, tagged with that RESUME's instant), once: the
    /// release placed by it (`release_placed`); None while there is none. Its first mapping
    /// after it was all there was before: a sample of the fit as any, a step under FIT_JUMP_NS
    /// walked over the fit's window (a renderer 0.8 ms early: the told delay 38 frames off for
    /// 2.3 s, the HDMI copy following the walk), one over it restarted the fit, the told delay
    /// stepped and never owed back; a first sample is noisy besides (`same_k`), and a
    /// renderer's own new latency (a generation) looked the same. The tag makes the word this
    /// release's: one said for a release before it and written into the ring late (binaurald's
    /// reader writes it at its next read, a PAUSE can come between) is another release's
    pub fn take_resumed(&mut self, now: u64) -> Option<f64> {
        let want = self.resume_t?;
        let h = self.hdr;
        let (t, d) = seq_read(unsafe { &(*h).resumed_seq }, || unsafe { (std::ptr::read_volatile(&(*h).resumed_t_ns), std::ptr::read_volatile(&(*h).resumed_ns)) })?;
        if t != want {
            return None;
        }
        self.resume_t = None;
        let d = d as f64;
        self.release_placed(d, now, "the release placed where the renderer says its output went on");
        Some(d)
    }

    /// The pause hold released: the renderer's held output plays again
    /// `shift` ns after it stopped (the clock's restart less its stop, a
    /// timed start's lead-in in it). Its timing moves by as much: the
    /// release clock runs on from where it stood, `shift` later (the
    /// renderer is fed as before the stop, relative to what it plays); the
    /// mapping's samples, what a held switch lands on and what it holds as
    /// measured move with it, so the told delay goes on from the fit and the
    /// renderer's own mappings after the release agree with it.
    pub fn unpause(&mut self, shift: f64) {
        self.vs = None;
        self.shift_timing(shift, "the clock's restart");
    }

    /// The renderer's content `n` frames on from where its mapping placed it, heard where it
    /// was (a cut it keeps its latency across: `commit`): every offset of the fit (t_k - k npf)
    /// moved by -n npf, the times as they were
    fn shift_frames(&mut self, n: u64) {
        let d = -(n as f64) * self.npf;
        for x in self.samples.iter_mut() {
            x.1 += d;
        }
        // (its frame's estimates are of a frame before the cut)
        self.same_k = None;
        if let Some(f) = self.fit.as_mut() {
            f.off += d;
        }
        for x in self.decl.iter_mut() {
            x.1 += d;
        }
        if let Some(f) = self.declared_fit.as_mut() {
            f.off += d;
        }
        self.decl_r = None;
        self.last_running_off = self.last_running_off.map(|o| o + d);
        self.settled_off = self.settled_off.map(|o| o + d);
        // the shift is the cut's, not a displacement of the audio
        if let Some((_, o)) = self.meter.as_mut() {
            *o += d;
        }
    }

    /// A cut the renderer has not taken holds what reads its timing: unless it is one the
    /// renderer keeps its latency across (`kept_cut`: the fit stands, moved by the cut's skip)
    pub fn cut_blocks(&self) -> bool {
        self.cut_pending && !self.kept_cut
    }

    /// The renderer's timing moved by `shift` ns: the release clock, the
    /// mapping's samples and fit, what a held switch lands on, what it holds
    /// as measured (`unpause`; and the release's placement measured after
    /// it, when it took effect elsewhere than asked)
    pub fn shift_timing(&mut self, shift: f64, why: &'static str) {
        (self.shifts, self.shift_cause, self.shifted) = (self.shifts + 1, why, self.shifted + shift);
        if let Some((t, f)) = self.clock {
            self.clock = Some(((t as f64 + shift).max(0.0) as u64, f));
        }
        for x in self.samples.iter_mut() {
            x.0 += shift;
            x.1 += shift;
        }
        if let Some((_, st, so, n)) = self.same_k.as_mut() {
            (*st, *so) = (*st + shift * *n, *so + shift * *n);
        }
        if let Some(f) = self.fit.as_mut() {
            f.off += shift;
            f.t_ref += shift;
        }
        for x in self.decl.iter_mut() {
            x.0 += shift;
            x.1 += shift;
        }
        if let Some(f) = self.declared_fit.as_mut() {
            f.off += shift;
            f.t_ref += shift;
        }
        if let Some((_, t)) = self.decl_r.as_mut() {
            *t = (*t as f64 + shift).max(0.0) as u64;
        }
        if let Some(o) = self.last_running_off.as_mut() {
            *o += shift;
        }
        self.last_running_t += shift;
        if let Some(o) = self.settled_off.as_mut() {
            *o += shift;
        }
        // the hold's shift is the hold's, not a displacement of the audio
        if let Some((_, o)) = self.meter.as_mut() {
            *o += shift;
        }
        let sh = shift.max(0.0) as u64;
        if self.held.is_some() {
            self.held_at += sh;
            self.held_since += sh;
        }
    }

    /// content from `at` (a unit start) onwards, as the renderer has it, for a replay
    pub fn copy(&self, at: u64, frames: usize, dst: &mut [u8]) {
        let mut done = 0usize;
        while done < frames {
            let pos = (at + done as u64) % self.ring_frames;
            let k = (frames - done).min((self.ring_frames - pos) as usize);
            unsafe { std::ptr::copy_nonoverlapping(self.ring.add(pos as usize * self.fb), dst.as_mut_ptr().add(done * self.fb), k * self.fb) };
            done += k;
        }
    }

    /// the oldest content still in the ring
    pub fn oldest(&self) -> u64 {
        self.core_w.saturating_sub(self.ring_frames)
    }

    /// the first unit start at or after `k` (every frame for PCM)
    pub fn unit_at_or_after(&self, k: u64) -> Option<u64> {
        if !self.iec {
            return Some(k);
        }
        self.ub.iter().copied().find(|&u| u >= k)
    }

    pub fn close(&self) {
        self.h().closed.store(1, Ordering::Release);
    }

    /// a renderer back after one was lost reads on from what is released now
    /// (what was released while none was there is gone, as heard: silence);
    /// its mapping starts over
    pub fn hand_to_returned(&mut self) {
        self.orphan = false;
        self.h().r.store(self.rel, Ordering::Release);
        self.fit = None;
        self.forget_declared();
        self.forget_repay();
        self.samples.clear();
        self.merged = 0;
        (self.fit_epoch, self.fit_cause) = (self.fit_epoch + 1, "a renderer back after one was lost");
        self.clock = None;
        self.ran_out = false;
        self.lead_to = None;
        self.held = None;
        self.held_target = None;
    }
}

/// What a render ring is made for (`RingMaker`): its stream and what is baked into it
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RingAsk {
    pub slot: u32,
    pub id: u32,
    pub fmt: crate::route::StreamFormat,
    pub fb: usize,
    pub lead_ns: i64,
    pub declared_ns: i64,
    /// the renderer's proto, the ring's
    pub proto: u32,
    /// the core's tick (`Config::tick_ns`): the room the ring's repay lines are made with
    pub tick_ns: u64,
}

enum RingJob {
    Make(RingAsk),
    /// a ring made and not taken (its stream gone or changed): unmapped here
    Drop(RenderOut),
    /// an HDMI copy's tee (engine/beside.rs) for stream slot `.0`, its id `.1`: `.2` bytes,
    /// every page touched
    Buf(u32, u32, usize),
    /// a tee no longer used: freed here
    DropBuf(Vec<u8>),
}

/// a tee made (`RingJob::Buf`): its stream slot, id, size and the buffer
type TeeBuf = (u32, u32, usize, Vec<u8>);

/// Render rings made off the tick (Y5): memfd_create, ftruncate and an mmap of up to 3 s of
/// the stream's format (9.2 MB for 7.1 IEC at 192 kHz) ran on the SCHED_FIFO tick at VS On and
/// at each stream's start on the renderer route, and every fresh page then faulted in on the
/// tick at its first write. A thread at normal priority makes the ring and touches all its
/// pages; the tick asks, and takes it at a later tick (its caller is called again each tick
/// until then). The channels are bounded: their slots are allocated once, here. Neither side
/// waits on the other: what the tick hands back (a ring or a tee to free) when the maker's
/// queue is full is parked (`spill`) and handed on at a later tick, and a ring or tee made
/// that the tick has no room for is freed by the maker, the tick asking again (`lost`)
pub struct RingMaker {
    tx: std::sync::mpsc::SyncSender<RingJob>,
    rx: std::sync::mpsc::Receiver<(RingAsk, io::Result<RenderOut>)>,
    asked: [Option<RingAsk>; MAX_STREAMS],
    ready: [Option<(RingAsk, io::Result<RenderOut>)>; MAX_STREAMS],
    /// the HDMI copies' tees, as the rings: asked (id, size), made
    buf_rx: std::sync::mpsc::Receiver<TeeBuf>,
    buf_asked: [Option<(u32, usize)>; MAX_STREAMS],
    buf_ready: [Option<TeeBuf>; MAX_STREAMS],
    /// rings and tees to free that the maker's queue had no room for, handed on first at the
    /// next call; nothing new is asked meanwhile. Made with room for all there can be
    /// (`SPILL`): never grown on the tick
    spill: Vec<RingJob>,
    /// results the maker freed for want of room in their channel (its count), and the count
    /// last seen here: what was asked is asked again
    lost: std::sync::Arc<std::sync::atomic::AtomicU32>,
    lost_seen: u32,
}

/// What the tick can have to hand back at once, every ring and tee there can be: those it
/// holds (a ring ready and a tee ready for each stream slot, a tee in each slot's HDMI copy),
/// those made and not taken yet (each result channel's MAX_STREAMS), and those still to be
/// made, each from an ask in the maker's queue (2 * MAX_STREAMS) or in its hands (1). Nothing
/// is asked while anything is parked, so no more are made than were asked before
const SPILL: usize = 3 * MAX_STREAMS + 2 * MAX_STREAMS + 2 * MAX_STREAMS + 1;

/// the job a full or closed queue refused
fn job_of(e: std::sync::mpsc::TrySendError<RingJob>) -> RingJob {
    match e {
        std::sync::mpsc::TrySendError::Full(j) | std::sync::mpsc::TrySendError::Disconnected(j) => j,
    }
}

/// The maker's thread: each job in turn. A result the tick has no room for (its channel full:
/// the tick has not taken those before it) is freed here and counted (`lost`), never waited
/// on. Returns when the tick's side is gone
fn ring_maker_serve(
    jobs: std::sync::mpsc::Receiver<RingJob>,
    done: std::sync::mpsc::SyncSender<(RingAsk, io::Result<RenderOut>)>,
    buf_done: std::sync::mpsc::SyncSender<TeeBuf>,
    lost: &std::sync::atomic::AtomicU32,
) {
    use std::sync::mpsc::TrySendError;
    for j in jobs {
        let sent = match j {
            RingJob::Make(a) => {
                let r = RenderOut::new(&a.fmt, a.fb, a.slot, a.id, a.lead_ns, a.declared_ns, a.proto, a.tick_ns).inspect(|ro| ro.prefault());
                done.try_send((a, r)).map_err(|e| matches!(e, TrySendError::Disconnected(_)))
            }
            RingJob::Drop(ro) => {
                drop(ro);
                Ok(())
            }
            RingJob::Buf(slot, id, n) => {
                let mut b = vec![0u8; n];
                // (calloc's pages are the zero page until written: each written once
                // here, so none faults in on the tick)
                for k in (0..n).step_by(4096) {
                    unsafe { std::ptr::write_volatile(b.as_mut_ptr().add(k), 0) };
                }
                buf_done.try_send((slot, id, n, b)).map_err(|e| matches!(e, TrySendError::Disconnected(_)))
            }
            RingJob::DropBuf(b) => {
                drop(b);
                Ok(())
            }
        };
        match sent {
            Ok(()) => {}
            // (the result, in the error, freed here)
            Err(false) => {
                lost.fetch_add(1, Ordering::Release);
            }
            Err(true) => return,
        }
    }
}

impl RingMaker {
    pub fn start() -> RingMaker {
        let (m, jobs, done, buf_done) = RingMaker::unserved();
        let lost = m.lost.clone();
        std::thread::Builder::new()
            .name("yse-rings".into())
            .spawn(move || {
                crate::log::off_the_tick();
                ring_maker_serve(jobs, done, buf_done, &lost);
            })
            .expect("the ring maker thread");
        m
    }

    /// the tick's side, and the maker's ends of its channels (`ring_maker_serve`)
    #[allow(clippy::type_complexity)]
    fn unserved() -> (RingMaker, std::sync::mpsc::Receiver<RingJob>, std::sync::mpsc::SyncSender<(RingAsk, io::Result<RenderOut>)>, std::sync::mpsc::SyncSender<TeeBuf>) {
        let (tx, jobs) = std::sync::mpsc::sync_channel::<RingJob>(2 * MAX_STREAMS);
        let (done, rx) = std::sync::mpsc::sync_channel(MAX_STREAMS);
        let (buf_done, buf_rx) = std::sync::mpsc::sync_channel::<TeeBuf>(MAX_STREAMS);
        let m = RingMaker {
            tx,
            rx,
            asked: Default::default(),
            ready: Default::default(),
            buf_rx,
            buf_asked: Default::default(),
            buf_ready: Default::default(),
            spill: Vec::with_capacity(SPILL),
            lost: Default::default(),
            lost_seen: 0,
        };
        (m, jobs, done, buf_done)
    }

    /// what is parked handed on, as far as the maker's queue has room; what the maker freed
    /// unasked for asked again
    fn hand_on(&mut self) {
        while let Some(j) = self.spill.pop() {
            if let Err(e) = self.tx.try_send(j) {
                // (room: one was just taken out)
                self.spill.push(job_of(e));
                break;
            }
        }
        let lost = self.lost.load(Ordering::Acquire);
        if lost != self.lost_seen {
            self.lost_seen = lost;
            (self.asked, self.buf_asked) = Default::default();
        }
    }

    /// a ring or a tee to free off the tick: to the maker, or parked until its queue has room
    fn free(&mut self, j: RingJob) {
        if !self.spill.is_empty() {
            self.hand_on();
        }
        let j = match self.tx.try_send(j) {
            Ok(()) => return,
            Err(e) => job_of(e),
        };
        if self.spill.len() < self.spill.capacity() {
            self.spill.push(j);
        } else {
            // (never: SPILL is all there can be)
            crate::yse_log!("DEFECT ring maker: more to free than there can be ({}): freed on the tick", self.spill.len());
            drop(j);
        }
    }

    /// An HDMI copy's tee of `n` bytes for stream slot `slot` (id `id`), if it is made; asked now
    /// (once) if not. None until it is there. A tee of about a second and the player's ring
    /// (1.5 MB at 192 kHz in 2 channels of 32 bits) was allocated on the tick at each join
    pub fn take_buf(&mut self, slot: u32, id: u32, n: usize) -> Option<Vec<u8>> {
        self.hand_on();
        while let Ok(got) = self.buf_rx.try_recv() {
            let k = got.0 as usize % MAX_STREAMS;
            if let Some(old) = self.buf_ready[k].replace(got) {
                self.drop_buf(old.3);
            }
        }
        let k = slot as usize % MAX_STREAMS;
        match self.buf_ready[k].take() {
            Some((_, i, m, b)) if (i, m) == (id, n) => {
                self.buf_asked[k] = None;
                return Some(b);
            }
            // made for what is no longer asked: freed off the tick
            Some((_, _, _, old)) => self.drop_buf(old),
            None => {}
        }
        if self.spill.is_empty() && self.buf_asked[k] != Some((id, n)) && self.tx.try_send(RingJob::Buf(slot, id, n)).is_ok() {
            self.buf_asked[k] = Some((id, n));
        }
        None
    }

    /// a tee no longer used, freed off the tick (one never made: nothing)
    pub fn drop_buf(&mut self, b: Vec<u8>) {
        if b.capacity() != 0 {
            self.free(RingJob::DropBuf(b));
        }
    }

    /// The ring asked for, if it is made; asked now (once) if not. None until it is there
    pub fn take(&mut self, a: RingAsk) -> Option<io::Result<RenderOut>> {
        self.hand_on();
        while let Ok((got, r)) = self.rx.try_recv() {
            let k = got.slot as usize % MAX_STREAMS;
            if let Some((_, Ok(old))) = self.ready[k].replace((got, r)) {
                self.free(RingJob::Drop(old));
            }
        }
        let k = a.slot as usize % MAX_STREAMS;
        match self.ready[k].take() {
            Some((got, r)) if got == a => {
                self.asked[k] = None;
                return Some(r);
            }
            // made for what is no longer asked (the stream gone, its format or the renderer's
            // lead changed): unmapped off the tick
            Some((_, Ok(old))) => self.free(RingJob::Drop(old)),
            Some((_, Err(_))) | None => {}
        }
        if self.spill.is_empty() && self.asked[k] != Some(a) && self.tx.try_send(RingJob::Make(a)).is_ok() {
            self.asked[k] = Some(a);
        }
        None
    }
}

impl crate::pump::Output for RenderOut {
    /// written and not yet released: the pump keeps its target ahead of the release
    fn fill(&self) -> u64 {
        self.core_w - self.rel
    }
    /// the ring keeps what the renderer has not read, and what it read and
    /// has not played out (a replay onto a backend starts there)
    fn room(&self) -> u64 {
        let read = if self.orphan { self.rel.max(self.read_pos()) } else { self.read_pos() };
        let keep = match self.heard_at(crate::shm::now_raw_ns()) {
            Some(x) => (x.max(0.0) as u64).min(read),
            None => read,
        };
        self.ring_frames.saturating_sub(self.core_w - keep.min(self.core_w))
    }
    fn written(&self) -> u64 {
        self.core_w
    }
    fn write(&mut self, b: &[u8]) {
        let frames = (b.len() / self.fb) as u64;
        if self.iec {
            self.ub.push_back(self.core_w);
            while self.ub.len() > 4096 || self.ub.front().is_some_and(|&u| u < self.oldest()) {
                self.ub.pop_front();
            }
        }
        let mut done = 0u64;
        while done < frames {
            let pos = (self.core_w + done) % self.ring_frames;
            let k = (frames - done).min(self.ring_frames - pos);
            unsafe { std::ptr::copy_nonoverlapping(b.as_ptr().add(done as usize * self.fb), self.ring.add(pos as usize * self.fb), k as usize * self.fb) };
            done += k;
        }
        self.core_w += frames;
    }
    fn commit(&mut self, c_e: u64, generation: u32, latch_applied: u32, cut_from: Option<u64>, hide_shift: i64) {
        self.c_e = c_e;
        self.hide_shift = hide_shift;
        self.generation = generation;
        self.applied = latch_applied;
        if let Some(f) = cut_from {
            // the header through its pointer: it lives as long as the mapping, not a borrow of self
            let h = unsafe { &*self.hdr };
            // A renderer of proto 6 reads each cut's own record (`yse_render.cut`), taking every
            // cut since the last it acknowledged in order: its skip is the release's move at
            // this cut alone, as the core's fit moves (`shift_frames` below). A cut is kept only
            // while the record after the renderer's last acknowledged one is still there (no more
            // than CUTS untaken with this one): one further behind finds it overwritten and
            // starts over at the newest cut, which then says not kept.
            // Proto 4 and 5 read one record (`cut_to`, `cut_skip`), the newest: a cut told
            // while the last is untaken (its ack) overwrites it before the renderer reads it, so
            // its skip is counted from the release the renderer last took a cut at
            // (`cut_base`), every cut since in it. Kodi's seek is a FLUSH and a GEN, two cuts at
            // one ring frame in one tick; counted from the release at each, the second said a
            // skip of 0 and the renderer took the release before both for the cut's frame (the
            // box, soak11 12-10: binaurald took a seek in a pause hold for a release that ran
            // through the hold, -739009 frames after a 4012 ms hold, 192 kHz). Such a renderer
            // that took a cut and had not acknowledged it when the next came reads the next's
            // skip from the base before both (its own read is past the first): what proto 6's
            // records are for
            let acked = h.cut_ack.load(Ordering::Acquire);
            if !self.cut_pending || acked == self.cut_seq {
                self.cut_base = self.rel;
            }
            // the tail before the cut goes, in the renderer too: it reads on from f
            self.cut_seq = self.cut_seq.wrapping_add(1);
            // a renderer that keeps its latency across the cut (PCM or bitstream): the release goes on
            // from the cut as it went (its clock moved on by the frames the cut skips), and the
            // renderer plays silence at the depth it held, so its fit moves by the skip and
            // stands: nothing measured again, a start answered at once
            let skip = f.saturating_sub(self.rel);
            let records = self.h().proto >= crate::shm::PROTO_CUTS;
            let said = if records { skip } else { f.saturating_sub(self.cut_base) };
            let in_reach = !records || self.cut_seq.wrapping_sub(acked) as usize <= crate::shm::CUTS;
            let keep = self.keeps && self.clock.is_some() && self.fit.is_some() && self.settled_off.is_some() && in_reach && said < crate::shm::CUT_SKIP_SAID as u64;
            let skip_word = if keep { crate::shm::CUT_SKIP_SAID | said as u32 } else { 0 };
            if records {
                // (the record's plain fields through the header pointer, as the re-land records)
                let p = unsafe { std::ptr::addr_of_mut!((*self.hdr).cut[self.cut_seq as usize % crate::shm::CUTS]) };
                let seq = unsafe { &(*p).seq };
                seq.store(0, Ordering::Relaxed);
                std::sync::atomic::fence(Ordering::Release);
                unsafe {
                    std::ptr::write_volatile(std::ptr::addr_of_mut!((*p).skip), skip_word);
                    std::ptr::write_volatile(std::ptr::addr_of_mut!((*p).to), f);
                }
                seq.store(self.cut_seq, Ordering::Release);
            } else {
                // (4 and 5's one record; proto 6's skip means the move at this cut alone)
                h.cut_skip.store(skip_word, Ordering::Relaxed);
            }
            h.cut_to.store(f, Ordering::Relaxed);
            h.cut_seq.store(self.cut_seq, Ordering::Release);
            // kept for the DEFECT a cut the renderer left untaken says (`cutlog`)
            crate::cutlog::note(crate::cutlog::To::Ring, self.hdr as *const u8, self.cut_seq, f, self.core_w, 0);
            self.cut_pending = true;
            self.last_cut_kept = keep;
            if keep {
                self.kept_cut = true;
                self.shift_frames(skip);
                if let Some((t, c)) = self.clock {
                    self.clock = Some((t, c + skip as f64));
                }
                self.lead_to = self.lead_to.map(|l| l + skip);
                self.rel = f;
                h.rel.store(self.rel, Ordering::Release);
                crate::yse_log!("renderer route: a cut at ring frame {f} kept by the renderer: the release on by {skip} frames, its fit moved by {:.3} ms and kept", skip as f64 * self.npf / 1e6);
                self.h().w.store(self.core_w, Ordering::Release);
                return;
            }
            self.kept_cut = false;
            // the release a word was awaited for is gone with the cut
            self.resume_t = None;
            self.fit = None;
            self.samples.clear();
            self.merged = 0;
            self.forget_declared();
            self.forget_repay();
            (self.fit_epoch, self.fit_cause) = (self.fit_epoch + 1, "a cut");
            self.last_running_off = None;
            self.settled_off = None;
            self.rel = self.rel.max(f).min(self.core_w.max(f));
            // the renderer starts over from f: the lead again, its holding measured
            // again; the two clocks' rate (eps) is unchanged by a seek and kept
            self.clock = None;
            self.ran_out = false;
            self.lead_to = None;
            self.held = None;
            self.held_target = None;
            (self.extra_to, self.extra_from) = (None, None);
            self.held_before = None;
            h.rel.store(self.rel, Ordering::Release);
        }
        self.h().w.store(self.core_w, Ordering::Release);
    }
}

/// the timeline the player's delay reads, published by the core on the
/// renderer route: stream frames are render-ring content frames
///
/// # Safety
///
/// `st` must point to a live, mapped stream page (a `Stream` at the start of
/// its map) for the whole call. Its timeline is written under its seqlock, so
/// readers in other processes may map it meanwhile; no other writer may
/// publish to the same timeline concurrently (the core is its only writer).
pub unsafe fn publish_timeline(st: *mut Stream, ro: &RenderOut, now: u64) {
    // (a line told with no repay in it: paused, held, or the HDMI copy's, `publish_at`)
    ro.told_repay.set(None);
    if let Some(p) = ro.vs {
        // SAFETY: the caller's contract on `st`, passed on unchanged
        unsafe { publish_paused(st, ro, &p) };
        return;
    }
    if let Some(h) = ro.hold {
        // SAFETY: the caller's contract on `st`, passed on unchanged
        unsafe { publish_held(st, ro, &h, now) };
        return;
    }
    let (x, running) = match (ro.fit, ro.heard_at(now)) {
        (Some(f), Some(x)) if !ro.cut_blocks() => (x, f.running),
        // its renderer lost and no mapping kept: behind what is released, at
        // the release clock (nobody reads; the player goes on at the output's pace)
        _ if ro.orphan => (ro.rel as f64 - ro.declared as f64, true),
        // no mapping yet (or a cut not taken): its reads at the renderer's
        // declared latency, running; before any read, held at the declared
        // latency behind what it read
        _ => ro.told_at(now),
    };
    // A repay under way (`owe`): what is queued for the renderer (the render ring's not read
    // yet and the player's own, not taken yet) plays that much faster, up to what is left
    // owed: the frame written next is heard that much sooner than its frames say at the
    // nominal rate. The driver point is told that much further on (only while repaying). (What
    // the renderer read and has not played out was repaid as it read it: the fit's line, its
    // offsets taken at each frame's read, tells it, `repaid_by_read`)
    let wpos = unsafe { (*st).wpos.load(Ordering::Acquire) }.max(ro.c_e);
    let e = ro.core_w as f64 + (wpos - ro.c_e) as f64;
    let at_e = ro.repaid_by_read(e, now);
    let x = x + (at_e - ro.repaid_at(now as f64)) / ro.npf;
    // and the frames the player writes past e before the next publish: the plugin takes them
    // off as it tells them (yse_shm.h repay_*). A player writes a period and asks its delay
    // at once, before the core's next tick: told at their count, the frames of that period were
    // told late by the period times the rate (2400 frames at 500 ppm: 1.2 frames, the rig 12-11)
    let (r, left) = ro.repay_left(now);
    let left = (left - (at_e - ro.repaid_at(now as f64))).max(0.0);
    let repay = if r > 0.0 && left > 0.0 {
        (wpos, (r * 1e9).round() as i64, (left / ro.npf * 4294967296.0) as u64)
    } else {
        (0, 0, 0)
    };
    // SAFETY: the caller's contract on `st`, passed on unchanged
    unsafe { publish_line(st, ro, now, x, running, repay) };
    ro.told_repay.set(Some(at_e));
}

/// The stream's timeline with ring frame `x` at the driver point at `now` (`publish_timeline`'s
/// publish; the HDMI copy's clock where the HDMI leads, engine/beside.rs)
///
/// # Safety
///
/// As [`publish_timeline`].
pub unsafe fn publish_at(st: *mut Stream, ro: &RenderOut, now: u64, x: f64, running: bool) {
    // SAFETY: the caller's contract on `st`, passed on unchanged
    unsafe { publish_line(st, ro, now, x, running, (0, 0, 0)) };
}

/// `publish_at` with a repay past the frames x counts it for (yse_shm.h repay_*: from, ppb,
/// left Q32.32)
unsafe fn publish_line(st: *mut Stream, ro: &RenderOut, now: u64, x: f64, running: bool, repay: (u64, i64, u64)) {
    ro.told_repay.set(None);
    let fl = x.floor();
    let x0 = fl as i64;
    let t0 = now.saturating_sub(((x - fl) * ro.npf) as u64);
    let pub_ns = crate::shm::now_raw_ns();
    // SAFETY: the caller's contract on `st`, passed on unchanged
    unsafe { crate::timeline::publish(st, |tl| {
        std::ptr::write_volatile(&mut (*tl).running, running as u32);
        std::ptr::write_volatile(&mut (*tl).generation, ro.generation);
        std::ptr::write_volatile(&mut (*tl).latch_applied, ro.applied);
        std::ptr::write_volatile(&mut (*tl).x0, x0);
        std::ptr::write_volatile(&mut (*tl).t0_ns, t0);
        std::ptr::write_volatile(&mut (*tl).ns_per_frame_q32, (ro.npf * 4294967296.0) as u64);
        std::ptr::write_volatile(&mut (*tl).e, ro.core_w as i64);
        std::ptr::write_volatile(&mut (*tl).c_e, ro.c_e);
        std::ptr::write_volatile(&mut (*tl).e_client, ro.core_w as i64);
        std::ptr::write_volatile(&mut (*tl).x_end, i64::MAX);
        std::ptr::write_volatile(&mut (*tl).hide_shift, ro.hide_shift);
        std::ptr::write_volatile(&mut (*tl).repay_from, repay.0);
        std::ptr::write_volatile(&mut (*tl).repay_ppb, repay.1);
        std::ptr::write_volatile(&mut (*tl).repay_left_q32, repay.2);
        std::ptr::write_volatile(&mut (*tl).pub_ns, pub_ns);
    }) };
}

/// The timeline of a pause hold: the clock stopped, the driver point stands
/// (running 2, as the holder's soft hold says it: no promise is kept across
/// it), at the content frame that was there at the stop; everything written
/// to the ring lies ahead of it, so the frame the player writes next is told
/// what it takes on the stopped clock to be heard.
///
/// # Safety
///
/// As [`publish_timeline`]: `st` points to a live stream page, the core its
/// only timeline writer.
unsafe fn publish_paused(st: *mut Stream, ro: &RenderOut, p: &Paused) {
    // (the release's pad before the renderer output's first held frame: the player's frames
    // that much further from being heard)
    let x0 = (p.x_stop - p.pad_ns / ro.npf).round() as i64;
    let pub_ns = crate::shm::now_raw_ns();
    // SAFETY: the caller's contract on `st`, passed on unchanged
    unsafe { crate::timeline::publish(st, |tl| {
        std::ptr::write_volatile(&mut (*tl).running, 2);
        std::ptr::write_volatile(&mut (*tl).generation, ro.generation);
        std::ptr::write_volatile(&mut (*tl).latch_applied, ro.applied);
        std::ptr::write_volatile(&mut (*tl).x0, x0);
        std::ptr::write_volatile(&mut (*tl).t0_ns, p.t_stop);
        std::ptr::write_volatile(&mut (*tl).ns_per_frame_q32, (ro.npf * 4294967296.0) as u64);
        std::ptr::write_volatile(&mut (*tl).e, ro.core_w as i64);
        std::ptr::write_volatile(&mut (*tl).c_e, ro.c_e);
        std::ptr::write_volatile(&mut (*tl).e_client, ro.core_w as i64);
        std::ptr::write_volatile(&mut (*tl).x_end, i64::MAX);
        std::ptr::write_volatile(&mut (*tl).hide_shift, ro.hide_shift);
        std::ptr::write_volatile(&mut (*tl).pub_ns, pub_ns);
    }) };
}

/// The timeline of a held switch: the player's next frame wpos plays at
/// t0 + (wpos - c_sw) frames, as promised, whatever the renderer does
/// meanwhile. X runs at the nominal rate to reach e at t0; once t0 has passed,
/// e and c_e step on together, so e - X never goes below 0 (the plugin clamps
/// it there) and the told delay stays (t0 - now) + wpos - c_sw. (c_e moves
/// on with e: the frames it passes are the ones told for the switch's gap,
/// dropped when the content starts.)
///
/// # Safety
///
/// As [`publish_timeline`]: `st` points to a live stream page, the core its
/// only timeline writer.
unsafe fn publish_held(st: *mut Stream, ro: &RenderOut, h: &Hold, now: u64) {
    // (the player paused: the line stands at its pause, `Hold::stood`)
    let now = h.stood.unwrap_or(now);
    let late = (now as f64 - h.t0 as f64) / ro.npf;
    // ahead by 10 ms: the plugin runs X on between two publishes, and e - X
    // must not reach 0 before the next
    let d = (late + ro.rate as f64 / 100.0).ceil().max(0.0) as u64;
    let e = d as i64;
    let x = late; // X(now), with X(t0) = 0
    let fl = x.floor();
    let x0 = fl as i64;
    let t0 = now.saturating_sub(((x - fl) * ro.npf) as u64);
    let pub_ns = crate::shm::now_raw_ns();
    // SAFETY: the caller's contract on `st`, passed on unchanged
    unsafe { crate::timeline::publish(st, |tl| {
        std::ptr::write_volatile(&mut (*tl).running, h.stood.is_none() as u32);
        std::ptr::write_volatile(&mut (*tl).generation, ro.generation);
        std::ptr::write_volatile(&mut (*tl).latch_applied, ro.applied);
        std::ptr::write_volatile(&mut (*tl).x0, x0);
        std::ptr::write_volatile(&mut (*tl).t0_ns, t0);
        std::ptr::write_volatile(&mut (*tl).ns_per_frame_q32, (ro.npf * 4294967296.0) as u64);
        std::ptr::write_volatile(&mut (*tl).e, e);
        std::ptr::write_volatile(&mut (*tl).c_e, h.c_sw + d);
        std::ptr::write_volatile(&mut (*tl).e_client, e);
        std::ptr::write_volatile(&mut (*tl).x_end, i64::MAX);
        std::ptr::write_volatile(&mut (*tl).hide_shift, ro.hide_shift);
        std::ptr::write_volatile(&mut (*tl).pub_ns, pub_ns);
    }) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pump::Output;
    use crate::route::StreamFormat;

    fn ro() -> RenderOut {
        let f = StreamFormat { format: fmt::S16_LE, rate: 48000, channels: 2, iec: false, codec: codec::STEREO_PCM };
        RenderOut::new(&f, 4, 0, 1, 10_000_000, 80_000_000, PROTO, 1_000_000).unwrap()
    }

    fn map(r: &mut RenderOut, k: i64, t_k: u64, running: bool) {
        map_at(r, k, t_k, running, t_k);
    }

    fn map_at(r: &mut RenderOut, k: i64, t_k: u64, running: bool, now: u64) {
        let h = r.hdr;
        seq_write(unsafe { &(*h).mseq }, || unsafe {
            (*h).valid = 1;
            (*h).running = running as u32;
            (*h).k = k;
            (*h).t_k = t_k;
        });
        r.read_mapping(now);
    }

    /// The ring says the player's session as the page does (`yse_render.session`): not said
    /// (0, the header as created, as an older core leaves it) until a page is read, then said
    /// with the session open or not, following it both ways
    #[test]
    fn the_ring_says_the_players_session_as_the_page_does() {
        use crate::shm::{SESSION_OPEN, SESSION_SAID};
        let r = ro();
        let said = || r.h().session.load(Ordering::Acquire);
        assert_eq!(said(), 0, "not said before the first tick");
        r.set_session(Some(true));
        assert_eq!(said(), SESSION_SAID | SESSION_OPEN);
        r.set_session(Some(false));
        assert_eq!(said(), SESSION_SAID, "said, none open");
        r.set_session(Some(true));
        assert_eq!(said(), SESSION_SAID | SESSION_OPEN);
        r.set_session(None);
        assert_eq!(said(), 0, "no page: not said");
    }

    /// The page's words on a ring (`engine::say_page`), as the core writes them on a ring before
    /// the renderer has it and every tick after: a session open and its clock standing, a session
    /// open and running, none, and no page (neither said)
    #[test]
    fn a_ring_is_given_the_pages_words() {
        use crate::shm::{SESSION_OPEN, SESSION_SAID};
        let r = ro();
        let words = || (r.h().stood.load(Ordering::Acquire), r.h().session.load(Ordering::Acquire));
        let page = |open: bool, speed: f64| Some(crate::page::Sample { session_active: open, picture: crate::page::Picture { clock_speed: speed, ..Default::default() }, ..Default::default() });
        crate::engine::say_page(&r, page(true, 0.0));
        assert_eq!(words(), (1, SESSION_SAID | SESSION_OPEN));
        crate::engine::say_page(&r, page(true, 1.0));
        assert_eq!(words(), (0, SESSION_SAID | SESSION_OPEN));
        crate::engine::say_page(&r, page(false, 0.0));
        assert_eq!(words(), (0, SESSION_SAID));
        crate::engine::say_page(&r, None);
        assert_eq!(words(), (0, 0));
    }

    /// A hold made in place of one a latch ended (`end_hold_for_latch`, `hold_since`) goes on
    /// with that hold's record of the renderer's mapping: a renderer that published two samples
    /// in the first and none since is ended 2 s after its last sample (HOLD_MAP_GAP_NS), not
    /// given 6 s from the new hold's start as one that never mapped (HOLD_FIRST_MAP_NS). The box
    /// (soak15 12-11): 77 holds of 6001 ms, their only samples in the hold before
    #[test]
    fn a_hold_in_place_of_another_keeps_the_renderers_record() {
        let mut r = ro();
        let s = 1_000_000_000_000u64;
        r.hold = Some(Hold { t0: s, c_sw: 0, applied: 1, woke: false, spot: false, since: s, made: s, stood: None });
        // two running samples in the hold (a settled pair, short of LAND_SAMPLES), then none
        map_at(&mut r, 0, s + 10_000_000, true, s + 10_000_000);
        map_at(&mut r, 480, s + 20_000_000, true, s + 20_000_000);
        assert!(r.landing_off().is_none() && r.settled_off.is_some());
        // a latch 100 ms in, its cut one the renderer keeps (as `commit` says it): its cut's hold
        // takes this one's place
        r.last_cut_kept = true;
        r.end_hold_for_latch();
        let t = s + 100_000_000;
        let since = r.hold_since(t);
        r.hold = Some(Hold { t0: t, c_sw: 0, applied: 2, woke: false, spot: false, since, made: since, stood: None });
        let last = s + 20_000_000;
        assert_eq!(r.unmeasured(last + HOLD_MAP_GAP_NS), None);
        let why = r.unmeasured(last + HOLD_MAP_GAP_NS + 1_000_000).expect("ended 2 s after the renderer's last sample");
        assert!(why.contains("its mapping stopped"), "{why}");
        // a hold made with none ended before it counts from its own start
        r.hold = None;
        assert_eq!(r.hold_since(t), t);
    }

    /// A cut the renderer keeps no latency across starts its mapping over: a hold made for it
    /// carries no record from the hold it replaced, and its bounds count from the renderer's
    /// acknowledgement of the cut. Here the old hold's last sample is 3 s old when a seek not
    /// kept ends it: carried, "no sample for 2 s" ended the new hold at once (review F2); now
    /// the restarting renderer has HOLD_FIRST_MAP_NS from its acknowledgement
    #[test]
    fn a_hold_for_a_cut_not_kept_counts_from_the_renderers_restart() {
        let mut r = ro();
        let s = 1_000_000_000_000u64;
        r.hold = Some(Hold { t0: s, c_sw: 0, applied: 1, woke: false, spot: false, since: s, made: s, stood: None });
        map_at(&mut r, 0, s + 10_000_000, true, s + 10_000_000);
        map_at(&mut r, 480, s + 20_000_000, true, s + 20_000_000);
        // a seek 3 s after the last sample, the renderer's mapping stale since
        let t = s + 3_020_000_000;
        r.end_hold_for_latch();
        let f = r.written();
        r.commit(f, 2, 2, Some(f), 0);
        assert!(r.cut_pending && !r.kept_cut, "a cut not kept");
        // the renderer takes it 50 ms later; its first word after is the acknowledgement
        let ack = t + 50_000_000;
        let q = r.h().cut_seq.load(Ordering::Acquire);
        r.h().cut_ack.store(q, Ordering::Release);
        map_at(&mut r, 0, ack, false, ack);
        assert!(!r.cut_pending);
        let since = r.hold_since(ack);
        assert_eq!(since, ack, "no record carried across a cut not kept");
        r.hold = Some(Hold { t0: ack, c_sw: 0, applied: 2, woke: false, spot: false, since, made: since, stood: None });
        assert_eq!(r.unmeasured(ack + 1), None, "not ended at once on the old record");
        assert_eq!(r.unmeasured(ack + HOLD_MAP_GAP_NS + 1_000_000), None, "the first mapping's bound, not the gap's");
        let why = r.unmeasured(ack + HOLD_FIRST_MAP_NS + 1_000_000).expect("the first mapping's bound from the acknowledgement");
        assert!(why.contains("no mapping from the renderer in"), "{why}");
    }

    /// A renderer whose reads stand still tells the same frame's departure again at each
    /// publish, each estimate jittered (the rig at a deepened pause hold's release: 735 of
    /// them in 100 ms, spread over +-40 us). They are one sample of the fit, not hundreds:
    /// otherwise they outweigh the window's running samples and pull the line (the told
    /// delay 0.4 frame long over the window, a deepened release over the 1.5 frames it is
    /// exact to). An output 30 ppm slow, published every ms, then 700 estimates of one frame
    /// (late to early, as on the rig): the fit stays on the output's line within a tenth of a
    /// frame.
    #[test]
    fn a_frame_told_again_and_again_is_one_sample_of_the_fit() {
        let mut r = ro();
        let npf = r.npf;
        let (base, off0, ppm) = (1_000_000_000u64, 500_000_000.0f64, -30e-6);
        let truth = |t: f64| off0 + ppm * (t - base as f64);
        let at = |k: i64| {
            // t(k) = off(t) + k npf, solved for t on the drifting line
            ((off0 - ppm * base as f64 + k as f64 * npf) / (1.0 - ppm)) as u64
        };
        let mut k = 0i64;
        for _ in 0..1500 {
            map(&mut r, k, at(k), true);
            k += 48;
        }
        // reads stand still: frame k told 700 times, as the rig's were, from 45 us late to
        // 8 us early (each a little nearer its instant, as the device's delay settles), with
        // 2 us of jitter
        let t = at(k);
        for i in 0..700i64 {
            let j = 45_000 - i * 53_000 / 700 + ((i * 7919) % 5 - 2) * 1000;
            map(&mut r, k, (t as i64 + j) as u64, true);
        }
        let mut worst = 0.0f64;
        for _ in 0..1000 {
            k += 48;
            let t = at(k);
            map(&mut r, k, t, true);
            let f = r.fit.unwrap();
            worst = worst.max((f.off_at(t as f64) - truth(t as f64)).abs() / npf);
        }
        eprintln!("the fit off the output's line by {worst:.3} frames at most");
        assert!(worst < 0.1, "the fit off the output's line by {worst:.3} frames");
    }

    /// Before its mapping, a renderer reading 256-frame blocks as its output
    /// plays them (a block every 5.33 ms, the core looking every 1 ms): the
    /// driver point runs on its reads at the declared latency (80 ms), never
    /// standing at the last read frame between two reads (before, it sawed
    /// by the block); a read's mean frame heard 80 ms after it, the line is
    /// exact to a tick. Once the mapping is there it takes over
    #[test]
    fn before_its_mapping_the_renderers_reads_run_at_its_declared_latency() {
        let mut r = ro();
        let base = 1_000_000_000u64;
        let (mut worst, mut read) = (0.0f64, 0u64);
        for ms in 0..2000u64 {
            let now = base + ms * 1_000_000;
            // block k read at k x 256 / 48 ms, seen at the core's next look
            let due = (ms * 48 / 256) * 256;
            if due > read {
                read = due;
                r.h().r.store(read, Ordering::Release);
            }
            r.read_mapping(now);
            if ms >= 100 {
                let (x, running) = r.told_at(now);
                assert!(running, "a renderer reading runs");
                // the frame at the driver point: what was read 80 ms ago, at the block's mean
                let truth = (ms as f64 - 80.0) * 48.0 - 128.0;
                worst = worst.max((x - truth).abs());
            }
        }
        eprintln!("before the mapping: {worst:.1} frames off the declared latency at most");
        assert!(worst <= 48.0, "{worst:.1} frames off the declared latency");
        map(&mut r, 50_000, base + 2_100_000_000, true);
        assert!(r.declared_fit.is_none(), "the mapping takes over");
        assert!((r.told_at(base + 2_100_000_000).0 - 50_000.0).abs() < 1.0);
    }

    /// a renderer that keeps its latency, its fit measured: the ring written past the release
    fn kept_cut_ro(proto: u32) -> RenderOut {
        let f = StreamFormat { format: fmt::S16_LE, rate: 48000, channels: 2, iec: false, codec: codec::STEREO_PCM };
        let mut r = RenderOut::new(&f, 4, 0, 1, 10_000_000, 80_000_000, proto, 1_000_000).unwrap();
        r.keeps = true;
        r.write(&vec![0u8; 4800 * 4]);
        r.release(1_000_000_000);
        for i in 0..40u64 {
            map(&mut r, (i * 48) as i64, 1_080_000_000 + i * 1_000_000, true);
        }
        assert!(r.settled_off.is_some() && r.fit.is_some(), "a measured fit");
        assert!(r.written() > r.released(), "written past the release");
        r
    }

    /// A kept cut's skip goes where the ring's proto reads it: 4 and 5 read the one record
    /// (`cut_skip`), 6 each cut's own (`cut[q]`) and never `cut_skip` (yse_shm.h: the core writes
    /// none on a ring of 6; there it would say the move at the newest cut alone, which a reader
    /// of 4 and 5 takes as counted from the release at the last cut it took). `cut_to` for all
    #[test]
    fn cut_skip_is_written_for_4_and_5_only() {
        for proto in [4, 5, crate::shm::PROTO_CUTS] {
            let mut r = kept_cut_ro(proto);
            let untouched = 0x5a5a_5a5a;
            r.h().cut_skip.store(untouched, Ordering::Relaxed);
            let (rel, f) = (r.released(), r.written());
            r.commit(f, 2, 3, Some(f), 0);
            let h = r.h();
            let said = crate::shm::CUT_SKIP_SAID | (f - rel) as u32;
            assert_eq!(h.cut_to.load(Ordering::Relaxed), f, "proto {proto}: cut_to");
            if proto >= crate::shm::PROTO_CUTS {
                assert_eq!(h.cut_skip.load(Ordering::Relaxed), untouched, "proto {proto}: cut_skip not written");
                let q = h.cut_seq.load(Ordering::Acquire);
                let c = &h.cut[q as usize % crate::shm::CUTS];
                assert_eq!((c.seq.load(Ordering::Acquire), c.skip, c.to), (q, said, f), "proto {proto}: its own record");
            } else {
                assert_eq!(h.cut_skip.load(Ordering::Relaxed), said, "proto {proto}: the one record");
            }
        }
    }

    /// Proto 5. Kodi's seek is two cuts at one ring frame in one tick (its FLUSH, then its GEN), on a
    /// renderer that keeps its latency: the renderer, taking the cut after both, reads one
    /// record. It must say the skip from the release it last took a cut at (the first cut's),
    /// so the renderer finds the release before the cuts where it was. Before, the second
    /// overwrote the record with a skip of 0 (the box, soak11: binaurald's kept pad wrong by the
    /// pause hold's length, its reads stopped, "its mapping stopped" 2 s later)
    #[test]
    fn a_second_cut_at_the_frame_of_one_not_taken_keeps_its_skip() {
        let mut r = kept_cut_ro(5);
        let (rel, f) = (r.released(), r.written());
        r.commit(f, 2, 3, Some(f), 0);
        let h = r.h();
        let (seq, skip) = (h.cut_seq.load(Ordering::Acquire), h.cut_skip.load(Ordering::Relaxed));
        assert_eq!(skip, crate::shm::CUT_SKIP_SAID | (f - rel) as u32, "the first cut kept, its skip said");
        // the GEN in the same tick: the same frame, the renderer has not taken the first
        r.commit(f, 3, 4, Some(f), 0);
        let h = r.h();
        assert_eq!(h.cut_skip.load(Ordering::Relaxed), skip, "the skip the renderer reads counts from the release before both");
        assert_eq!(h.cut_to.load(Ordering::Relaxed), f);
        assert_eq!((r.generation, r.applied), (3, 4), "the second latch's commit counts");
        assert_eq!(r.released(), f);
        // taken: a cut after it counts from the release at it
        let seq2 = h.cut_seq.load(Ordering::Acquire);
        assert_ne!(seq2, seq);
        h.cut_ack.store(seq2, Ordering::Release);
        r.read_mapping(1_200_000_000);
        r.write(&vec![0u8; 960 * 4]);
        let f2 = r.written();
        r.commit(f2, 4, 5, Some(f2), 0);
        assert_ne!(r.h().cut_seq.load(Ordering::Acquire), seq2, "a cut after the renderer took the last is told");
        assert_eq!(r.h().cut_skip.load(Ordering::Relaxed), crate::shm::CUT_SKIP_SAID | (f2 - f) as u32, "counted from the release at the cut taken");
    }

    /// Proto 5. two cuts at different frames, the renderer taking neither before the second: the record
    /// it reads says both skips together, from the release before the first
    #[test]
    fn two_cuts_at_different_frames_not_taken_say_both_skips() {
        let mut r = kept_cut_ro(5);
        let rel = r.released();
        let f1 = r.written();
        r.commit(f1, 2, 3, Some(f1), 0);
        assert_eq!(r.h().cut_skip.load(Ordering::Relaxed), crate::shm::CUT_SKIP_SAID | (f1 - rel) as u32);
        r.write(&vec![0u8; 960 * 4]);
        let f2 = r.written();
        r.commit(f2, 3, 4, Some(f2), 0);
        let h = r.h();
        assert_eq!(h.cut_to.load(Ordering::Relaxed), f2);
        assert_eq!(h.cut_skip.load(Ordering::Relaxed), crate::shm::CUT_SKIP_SAID | (f2 - rel) as u32, "both skips, from the release before the first");
        assert_eq!(r.released(), f2, "the release on by both");
    }

    /// The proto-6 renderer's cut reader (binaurald yse.rs, the stand-in renderer): every cut
    /// after `ack` in order, each by its record (a seqlock); one no longer there: the newest
    /// alone, not kept. Returns per cut taken (to, the silence it pads: before - r; None: not
    /// kept), and the new read position; None: the newest record is being written (read again)
    #[allow(clippy::type_complexity)]
    fn take_cuts(h: &Render, ack: u32, mut r: u64) -> Option<(Vec<(u64, Option<i64>)>, u64, u32)> {
        let read = |q: u32| -> Option<(u32, u64)> {
            let rec = &h.cut[q as usize % crate::shm::CUTS];
            let s1 = rec.seq.load(Ordering::Acquire);
            let (skip, to) = unsafe { (std::ptr::read_volatile(&rec.skip), std::ptr::read_volatile(&rec.to)) };
            std::sync::atomic::fence(Ordering::Acquire);
            (s1 == q && rec.seq.load(Ordering::Relaxed) == q).then_some((skip, to))
        };
        let cs = h.cut_seq.load(Ordering::Acquire);
        let mut out = Vec::new();
        let mut q = ack;
        while q != cs {
            q = q.wrapping_add(1);
            let Some((skip, to)) = read(q) else {
                // (the newest as it is now: cut_seq read again)
                let cs = h.cut_seq.load(Ordering::Acquire);
                let (_, to) = read(cs)?;
                out.push((to, None));
                return Some((out, r.max(to), cs));
            };
            let kept = (skip & crate::shm::CUT_SKIP_SAID != 0).then(|| (to - (skip & !crate::shm::CUT_SKIP_SAID) as u64) as i64 - r as i64);
            out.push((to, kept));
            r = r.max(to);
        }
        Some((out, r, cs))
    }

    /// Proto 6: the renderer reads a cut and pads its silence before it acknowledges it; a
    /// second cut in between (Kodi's seek: its FLUSH, then its GEN at one frame; or a later
    /// frame) has its own record, its skip the release's move at it alone: taken in order, each
    /// pad is what the core's fit moved by at it, never negative. With the one record of proto
    /// 5 the second said the skip from the release before both, and a renderer past the first
    /// padded -(the first's skip) (binaurald's kept = -skip)
    #[test]
    fn cuts_read_before_their_ack_are_each_taken_by_their_own_record() {
        for second_later in [false, true] {
            let mut r = kept_cut_ro(PROTO);
            let (rel, f1) = (r.released(), r.written());
            let r0 = rel - 100; // the renderer's reads, 100 frames behind the release
            r.commit(f1, 2, 3, Some(f1), 0);
            // the renderer reads cut 1 and pads, not yet acknowledged
            let (took, rd, _) = take_cuts(r.h(), 0, r0).unwrap();
            assert_eq!(took, vec![(f1, Some((rel - r0) as i64))]);
            // the core's second cut in that window
            if second_later {
                r.write(&vec![0u8; 960 * 4]);
            }
            let f2 = r.written();
            r.commit(f2, 3, 4, Some(f2), 0);
            // the renderer goes on from what it took (ack still 0 there: it re-reads from 1 only
            // if it had not taken it; it has, so it reads from its own last, 1)
            let (took2, rd2, last) = take_cuts(r.h(), 1, rd).unwrap();
            assert_eq!(took2, vec![(f2, Some(0))], "second_later {second_later}: the pad at the second cut is the release's move at it less what it read");
            assert_eq!((rd2, last), (f2, 2));
            assert_eq!(r.released(), f2);
            // the whole sequence read at once (neither taken before the second) says the same
            let (all, _, _) = take_cuts(r.h(), 0, r0).unwrap();
            assert_eq!(all, vec![(f1, Some((rel - r0) as i64)), (f2, Some(0))]);
        }
    }

    /// Proto 6: more cuts untaken than records: the core keeps no latency across the one past
    /// reach, and a renderer finding its next record overwritten takes the newest, not kept
    #[test]
    fn cuts_past_the_records_reach_are_not_kept() {
        let mut r = kept_cut_ro(PROTO);
        for i in 0..crate::shm::CUTS as u64 {
            let f = r.written() + i;
            r.commit(f, 2, 3, Some(f), 0);
            assert_ne!(r.h().cut[(i as usize + 1) % crate::shm::CUTS].skip, 0, "cut {} in reach: kept", i + 1);
        }
        let f = r.written() + 100;
        r.commit(f, 2, 3, Some(f), 0);
        assert_eq!(r.h().cut_skip.load(Ordering::Relaxed), 0, "past reach: not kept");
        assert!(r.fit.is_none(), "the core starts over with it");
        let (took, rd, last) = take_cuts(r.h(), 0, 0).unwrap();
        assert_eq!((took, rd, last), (vec![(f, None)], f, crate::shm::CUTS as u32 + 1));
    }

    /// Proto 6: a record read while the core writes it (seq 0) is no record: read again
    #[test]
    fn a_cut_record_being_written_is_not_read() {
        let mut r = kept_cut_ro(PROTO);
        let f = r.written();
        r.commit(f, 2, 3, Some(f), 0);
        r.h().cut[1].seq.store(0, Ordering::Relaxed);
        assert!(take_cuts(r.h(), 0, 0).is_none());
        r.h().cut[1].seq.store(1, Ordering::Release);
        assert!(take_cuts(r.h(), 0, 0).is_some());
    }

    /// A pause hold's release moves the release clock past now (the
    /// renderer's held output and its lead-in play first): a mapping then
    /// places the next frame read that much later, and is no level of what
    /// the renderer holds. On the rig, after a withdrawn deepening (its level
    /// measured again from nothing), the first such sample (26338 frames)
    /// seeded the level the release clock holds it at
    #[test]
    fn a_mapping_before_the_release_clock_runs_is_no_level_of_the_renderers_holding() {
        let mut r = ro();
        r.write(&vec![0u8; 48000 * 4]);
        r.release(1_000_000_000);
        r.unpause(1_000_000_000.0);
        // the clock runs from 2 s: a mapping at 1.5 s says frame 480 is heard 549 ms on
        map_at(&mut r, 480, 2_049_000_000, true, 1_500_000_000);
        map_at(&mut r, 480, 2_049_000_000 + 1_000, true, 1_500_001_000);
        assert_eq!(r.held, None, "a level measured before the clock runs");
        r.release(2_010_000_000);
        map_at(&mut r, 960, 2_040_000_000, true, 2_010_000_000);
        assert!(r.held.is_some(), "measured once it runs");
    }

    /// A deepening withdrawn (the hold ended before it was granted) changed
    /// nothing the renderer holds: what was measured of it before stands
    #[test]
    fn a_withdrawn_deepening_keeps_the_level_measured_before_it() {
        let mut r = ro();
        r.write(&vec![0u8; 48000 * 4]);
        r.release(1_000_000_000);
        (r.held, r.held_since, r.held_at, r.held_target) = (Some(560.0), 7, 900_000_000, Some(558.0));
        r.deepen(5312);
        assert_eq!((r.held, r.held_target), (None, None), "measured again from where it is");
        assert!(r.withdraw());
        assert_eq!((r.held, r.held_since, r.held_at, r.held_target), (Some(560.0), 7, 900_000_000, Some(558.0)));
    }

    /// A renderer paced by its output (as on the box, and the rig's stand-in at its floor):
    /// a block of 256 read each time its output is down to 128 frames, the output playing
    /// 48 frames a millisecond; it reads 2 ms (96 frames) inside the release clock. The core
    /// ticks every 1 ms, one tick 6 ms late (a 7 ms stand), at every phase against the
    /// reads. Each read finds its whole block released: `rel` reaches the clock's value at
    /// the next tick at worst (`set_release_ahead`, the tick and the lateness measured).
    /// Released at the clock's value at the tick, the read inside the stand came up to
    /// 224 frames short (on the rig: 2 frames short, a zero run in the programme)
    #[test]
    fn a_late_core_tick_never_leaves_a_renderer_paced_by_its_output_short() {
        let (block, floor) = (256u64, 128u64);
        for ahead in [7_000_000u64, 0] {
            let mut worst_short = 0u64;
            for phase in 0..200u64 {
                let mut r = ro();
                r.set_release_ahead(ahead);
                r.write(&vec![0u8; 48000 * 4]);
                let t0 = 1_000_000_000u64;
                // the late tick: the one due at 100 ms + phase x 50 us comes 6 ms after it was due
                let stand_from = t0 + 100_000_000 + phase * 50_000;
                let (mut next_tick, mut t) = (t0, t0);
                let (mut read, mut q, mut started) = (0u64, 0f64, false);
                while t < t0 + 300_000_000 {
                    if t >= next_tick {
                        r.release(t);
                        next_tick += 1_000_000;
                        if next_tick > stand_from && next_tick <= stand_from + 1_000_000 {
                            next_tick += 6_000_000;
                        }
                    }
                    let rel = r.h().rel.load(Ordering::Acquire);
                    if !started && rel >= block {
                        // its first block at the release's first tick, its output starting
                        started = true;
                        (read, q) = (block, block as f64);
                    } else if started {
                        q -= 4.8;
                        if q <= floor as f64 {
                            worst_short = worst_short.max((read + block).saturating_sub(rel));
                            read += block;
                            q += block as f64;
                        }
                    }
                    t += 100_000;
                }
            }
            eprintln!("released {} ms past the tick: the worst read {worst_short} frames short", ahead / 1_000_000);
            if ahead > 0 {
                assert_eq!(worst_short, 0, "a read short by {worst_short} frames with the release reaching past the late tick");
            } else {
                // the old release (the clock's value at the tick): what the test is for
                assert!(worst_short > 0, "the late tick never left a read short at the clock's value: the test does not reach it");
            }
        }
    }

    /// The engine's order each tick (vs.rs): the pump takes the player's content to its fill
    /// target past the release, then the release moves. With the lead still owed in that
    /// target (`lead_owed`), the clock's first tick releases the whole lead (480 frames
    /// here), and a renderer's first block read any time after it finds it. Filled only the
    /// target ahead of the release (240 frames, a tick and 4 ms allowed), the lead came in a
    /// target a tick: a read in the first ticks found 240, then 480 (on the rig: 480 of the
    /// stand-in's 512, a 32-frame zero run at the start)
    #[test]
    fn the_lead_is_there_whole_at_the_release_clocks_first_tick() {
        let target = 240u64;
        for with_lead in [true, false] {
            let mut r = ro();
            r.set_release_ahead(5_000_000);
            let mut low = u64::MAX;
            for tick in 0..10u64 {
                // the player's content is all there: the pump fills to what it is asked
                let fill = target + if with_lead { r.lead_owed() } else { 0 };
                let want = r.released() + fill;
                if want > r.core_w {
                    r.write(&vec![0u8; (want - r.core_w) as usize * 4]);
                }
                r.release(1_000_000_000 + tick * 1_000_000);
                low = low.min(r.h().rel.load(Ordering::Acquire));
            }
            if with_lead {
                assert!(low >= 480, "the clock's first tick released {low} frames of its 480-frame lead");
            } else {
                assert_eq!(low, 240, "filled only its target ahead, the first tick released a target's worth");
            }
        }
    }

    #[test]
    fn before_a_mapping_content_is_released_as_a_capture_clock_would() {
        let mut r = ro();
        r.write(&vec![0u8; 48000 * 4]);
        r.release(1_000_000_000);
        assert_eq!(r.h().rel.load(Ordering::Acquire), 480); // the 10 ms lead
        r.release(1_010_000_000);
        assert_eq!(r.h().rel.load(Ordering::Acquire), 960);
    }

    /// The lead at the clock's start is owed until its content is there: content written
    /// a little at a time after the first tick (the seek's hold writes its silence a few ms
    /// ahead) is released up to the lead as it comes, the clock waiting at the lead, then on
    /// at the nominal rate from there; before, the first tick clamped the clock to what was
    /// written and the lead was never released.
    #[test]
    fn the_lead_is_released_as_its_content_comes_never_lost() {
        let mut r = ro();
        let t0 = 1_000_000_000u64;
        // 96 frames written at the clock's start, 240 more each ms (the hold's silence, its
        // fill kept 5 ms ahead of the release)
        r.write(&vec![0u8; 96 * 4]);
        r.release(t0);
        assert_eq!(r.h().rel.load(Ordering::Acquire), 96, "what is there");
        for ms in 1..=3u64 {
            r.write(&vec![0u8; 240 * 4]);
            r.release(t0 + ms * 1_000_000);
        }
        // the lead's content in by 2 ms: the clock waited at the lead (480, 10 ms) until 1 ms,
        // then on at the nominal rate
        assert_eq!(r.h().rel.load(Ordering::Acquire), 480 + 2 * 48, "the lead, and the clock's frames since it waited");
        r.write(&vec![0u8; 48000 * 4]);
        r.release(t0 + 13_000_000);
        assert_eq!(r.h().rel.load(Ordering::Acquire), 480 + 12 * 48);
        // a player late later is released as it comes (no burst): the lead is not owed again
        let w = r.core_w;
        r.release(t0 + 2_000_000_000);
        assert_eq!(r.h().rel.load(Ordering::Acquire), w);
        r.write(&vec![0u8; 4800 * 4]);
        r.release(t0 + 2_001_000_000);
        assert_eq!(r.h().rel.load(Ordering::Acquire), w + 48, "the late content at the nominal rate from where it came");
    }

    #[test]
    fn a_renderer_on_a_fast_clock_is_fed_at_its_clock_and_never_runs_dry() {
        // the renderer's output runs 100 ppm fast against CLOCK_MONOTONIC_RAW; it reads
        // all that is released, publishes where its last read frame plays, every 2 ms
        let mut r = ro();
        let rate_out = 48000.0 * (1.0 + 100e-6);
        let (mut t, mut read, mut heard) = (1_000_000_000u64, 0f64, 0f64);
        let mut playing = false;
        let mut lowest = f64::MAX;
        for step in 0..60_000 {
            // the pump keeps 2000 frames written ahead of the release
            let w = r.h().rel.load(Ordering::Acquire) + 2000;
            if w > r.core_w {
                r.write(&vec![0u8; (w - r.core_w) as usize * 4]);
            }
            r.release(t);
            read = r.h().rel.load(Ordering::Acquire) as f64;
            r.h().r.store(read as u64, Ordering::Release);
            // it starts playing once it holds 10 ms
            playing |= read >= 480.0;
            if playing {
                heard += 0.002 * rate_out;
            }
            let held = read - heard;
            if step > 1000 {
                lowest = lowest.min(held);
            }
            map_at(&mut r, read as i64, t + (held / rate_out * 1e9) as u64, playing, t);
            t += 2_000_000;
        }
        let target = r.held_target.expect("settled");
        let held = read - heard;
        eprintln!("after 120 s: eps {:+.1} ppm, held {held:.1} frames, target {target:.1}, lowest {lowest:.1}", r.eps * 1e6);
        assert!((r.eps * 1e6 - 100.0).abs() < 10.0, "the release runs at the renderer's clock: {} ppm", r.eps * 1e6);
        assert!((held - target).abs() < 48.0, "held at what it settled at, within a millisecond: {held} vs {target}");
        assert!(lowest > 0.0, "never dry");
    }

    /// The renderer's latency moves at once some time after its mapping started (the renderer on
    /// the ring Kodi opened before its programme: the first mappings its PCM idle, nothing
    /// released, then an AC-3 start holding its prime and lump, 800 frames more, 1.8 s in):
    /// what it holds is measured again from the new latency, as the fit is (`FIT_JUMP_NS`).
    /// Its target taken at 2 s from the first mapping instead was a level still on its way up,
    /// and the release walked the renderer's queue down to it (box pc-502: the read's latency
    /// told 128.9 ms falling to 112 ms over 40 s, 0.42 ms a second, within HELD_PPM).
    #[test]
    fn a_new_renderer_latency_measures_its_holding_again() {
        let mut r = ro();
        let (mut t, mut read, mut heard) = (1_000_000_000u64, 0f64, 0f64);
        let mut playing = false;
        let (mut jumped, mut after) = (false, None);
        let t0 = t;
        for _ in 0..30_000 {
            let w = r.h().rel.load(Ordering::Acquire) + 4000;
            if w > r.core_w {
                r.write(&vec![0u8; (w - r.core_w) as usize * 4]);
            }
            r.release(t);
            read = r.h().rel.load(Ordering::Acquire) as f64;
            r.h().r.store(read as u64, Ordering::Release);
            playing |= read >= 480.0;
            if playing {
                heard += 0.002 * 48000.0;
            }
            // the start: 800 frames more held (its prime and lump), its frames heard that much later
            if !jumped && t >= t0 + 1_800_000_000 {
                jumped = true;
                heard -= 800.0;
            }
            let held = read - heard;
            if jumped && after.is_none() && t >= t0 + 4_000_000_000 {
                after = Some(held);
            }
            map_at(&mut r, read as i64, t + (held / 48000.0 * 1e9) as u64, playing, t);
            t += 2_000_000;
        }
        let (start, end) = (after.unwrap(), read - heard);
        eprintln!("held 4 s in {start:.1} frames, 60 s in {end:.1}, target {:?}", r.held_target);
        assert!((end - start).abs() < 48.0, "held where the new latency settled, within a ms: {start:.1} then {end:.1}");
    }

    #[test]
    fn the_fit_takes_out_the_renderers_per_read_jitter() {
        let mut r = ro();
        for i in 0..200u64 {
            let k = (i * 48) as i64;
            let jitter = ((i * 7919) % 11) as f64 * 100_000.0 - 500_000.0; // +-0.5 ms
            let t = (2_000_000_000.0 + k as f64 * r.npf + jitter) as u64;
            map(&mut r, k, t, true);
        }
        let x = r.heard_at(2_000_000_000).unwrap();
        assert!(x.abs() < 48.0 * 0.15, "{x}"); // within 0.15 ms of the truth
    }

    /// the renderer's output clock 30 ppm fast (the rig's fake, a card's
    /// ppm): the offset drifts, and a mean of the window lags it by half
    /// the window; the line follows it
    #[test]
    fn a_drifting_output_clock_is_followed() {
        // a mapping every 10 ms, and every millisecond (the rig's stub)
        for step in [10_000_000u64, 1_000_000] {
            let mut r = ro();
            let ppm = 30e-6;
            let n = 3_000_000_000 / step;
            let mut last = 0;
            for i in 0..n {
                let t0 = 2_000_000_000 + i * step;
                let k = (i * step) as f64 / r.npf;
                // frame k leaves at t0, the output running fast: the offset falls
                let t = t0 as f64 - (t0 - 2_000_000_000) as f64 * ppm;
                map(&mut r, k as i64, t as u64, true);
                last = t as u64;
            }
            let k_last = ((n - 1) * step) as f64 / r.npf;
            let x = r.heard_at(last).unwrap();
            assert!((x - k_last).abs() < 0.1, "step {step}: heard {x} want {k_last}");
        }
    }

    /// the same output read with publish jitter (each mapping up to half a
    /// frame off, as a delay in whole frames reads), half a second in: the
    /// drift is taken once its uncertainty is within budget, not after a
    /// fixed span; and three jittery samples a millisecond apart make no slope
    #[test]
    fn a_drift_is_taken_once_known_and_jitter_is_no_drift() {
        let mut r = ro();
        let ppm = 30e-6;
        let step = 1_000_000u64;
        let jitter = |i: u64| ((i * 7919 % 21) as f64 - 10.0) * 1000.0; // within +-10 us
        let mut last = 0;
        let n = 500u64;
        for i in 0..n {
            let t0 = 2_000_000_000 + i * step;
            let k = (i * step) as f64 / r.npf;
            let t = t0 as f64 - (t0 - 2_000_000_000) as f64 * ppm + jitter(i);
            map(&mut r, k as i64, t as u64, true);
            last = t0 - ((t0 - 2_000_000_000) as f64 * ppm) as u64;
        }
        let k_last = ((n - 1) * step) as f64 / r.npf;
        let x = r.heard_at(last).unwrap();
        assert!(r.fit.unwrap().slope != 0.0);
        assert!((x - k_last).abs() < 0.2, "heard {x} want {k_last}");
        let mut q = ro();
        for i in 0..3u64 {
            let t0 = 2_000_000_000 + i * step;
            let k = ((i * step) as f64 / q.npf) as i64;
            map(&mut q, k, (t0 as f64 + jitter(i)) as u64, true);
        }
        assert_eq!(q.fit.unwrap().slope, 0.0, "{:?}", q.fit);
    }

    /// The renderer's output ran dry 35 frames (the rig: the holder 9 ms late on a 10 ms lead),
    /// under `FIT_JUMP_NS`: told as a gap, the fit takes it whole at the first mapping that shows
    /// it, not before (a mapping published before the gap and read after the count stays on the
    /// old line), and never averages it in over the window: the heard frame exact from that
    /// sample on (unmoved, it was 34 frames off a window later on the rig)
    #[test]
    fn an_output_run_dry_moves_the_fit_by_the_gap_at_once() {
        let mut r = ro();
        let npf = r.npf;
        let step = 8_000_000u64; // the rig's stand-in: a block of 384 frames
        let gap = 35.0 * npf;
        let at = |i: u64| 2_000_000_000 + i * step;
        let k = |i: u64| ((i * step) as f64 / npf) as i64;
        for i in 0..300 {
            map(&mut r, k(i), at(i), true);
        }
        r.output_gap(gap);
        // published before the gap, read after it was counted: the old line
        map(&mut r, k(300), at(300), true);
        let x = r.heard_at(at(300)).unwrap();
        assert!((x - k(300) as f64).abs() < 0.01, "before the gap showed: heard {x}, {}", k(300));
        // every frame from here leaves the gap later
        for i in 301..310 {
            map(&mut r, k(i), at(i) + gap as u64, true);
            let x = r.heard_at(at(i) + gap as u64).unwrap();
            assert!((x - k(i) as f64).abs() < 0.05, "sample {i}: heard {x}, {}", k(i));
        }
        assert!((r.displacement_ns().unwrap() - gap).abs() < 1_000.0, "{:?}", r.displacement_ns());
    }

    /// A run dry counted over several ticks (7 runs, 320 frames on the rig, a core 15 ms
    /// late): the mapping shows it in steps, its samples in between part of the way. They are
    /// left out until the whole gap shows, then the gap is taken: the heard frame exact after
    #[test]
    fn a_gap_shown_in_steps_is_taken_whole_and_its_partial_samples_left_out() {
        let mut r = ro();
        let npf = r.npf;
        let step = 8_000_000u64;
        let at = |i: u64| 2_000_000_000 + i * step;
        let k = |i: u64| ((i * step) as f64 / npf) as i64;
        for i in 0..300 {
            map(&mut r, k(i), at(i), true);
        }
        // told as the holder counted it (before the renderer's mapping shows any of it), then
        // shown in the mapping in steps
        let pieces = [48.0, 48.0, 48.0, 48.0, 48.0, 48.0, 32.0];
        for p in pieces {
            r.output_gap(p * npf);
        }
        let mut shown = 0.0;
        for (j, p) in pieces.iter().enumerate() {
            shown += p;
            let i = 300 + j as u64;
            map(&mut r, k(i), at(i) + (shown * npf) as u64, true);
        }
        // the whole gap (320) from here: exact
        for i in 307..320 {
            map(&mut r, k(i), at(i) + (320.0 * npf) as u64, true);
            let x = r.heard_at(at(i) + (320.0 * npf) as u64).unwrap();
            assert!((x - k(i) as f64).abs() < 0.05, "sample {i}: heard {x}, {}", k(i));
        }
    }

    /// A holder late past what its DMA holds: the renderer's mapping shows the run dry as the
    /// time runs on past the last frame on the backend (0.69 ms, then 2 ms, then all 267
    /// frames: on the rig, loaded), and the engine tells it as it shows (the count comes 4 ms
    /// later, at its whole). Each sample moves the line by what it shows, none restarts the
    /// fit as a new latency, the drift (30 ppm) is kept and the heard frame exact. Before, told
    /// only at the count, the second sample (over `FIT_JUMP_NS`) restarted the fit, its drift
    /// unknown, and the count was told against the new line: 1.95 frames off 3 s on.
    /// Swept over where in the run dry each publish falls
    #[test]
    fn a_run_dry_told_as_it_shows_keeps_the_fit_and_its_drift() {
        for phase in 0..8u64 {
            let mut r = ro();
            let npf = r.npf;
            let step = 8_000_000u64;
            let drift = -30e-6;
            let at = |i: u64| 2_000_000_000 + i * step;
            let k = |i: u64| ((i * step) as f64 / npf) as i64;
            let t_of = |i: u64, shift: f64| (at(i) as f64 + (at(i) - at(0)) as f64 * drift + shift) as u64;
            for i in 0..300 {
                map(&mut r, k(i), t_of(i, 0.0), true);
            }
            let slope0 = r.fit.unwrap().slope;
            let d0 = r.displacement_ns().unwrap();
            // shown, then told, in pieces summing to 267 frames, the first `phase` frames apart
            let total = 267.0 * npf;
            let pieces = [0.69e6 + phase as f64 * npf, 1.4e6, total - 0.69e6 - phase as f64 * npf - 1.4e6];
            let mut shown = 0.0;
            for (j, p) in pieces.iter().enumerate() {
                shown += p;
                // told before the mapping is read (render_out_gaps before read_mapping)
                r.output_gap(*p);
                map(&mut r, k(300 + j as u64), t_of(300 + j as u64, shown), true);
            }
            for i in 303..700 {
                let t = t_of(i, total);
                map(&mut r, k(i), t, true);
                let x = r.heard_at(t).unwrap();
                assert!((x - k(i) as f64).abs() < 0.1, "phase {phase} sample {i}: heard {x}, {}", k(i));
            }
            let f = r.fit.unwrap();
            assert!((f.slope - slope0).abs() < 2e-6, "phase {phase}: drift {} against {slope0}", f.slope);
            // the displacement counts the gap whole, beside the drift's own
            let moved = r.displacement_ns().unwrap() - d0 - drift * (at(699) - at(299)) as f64;
            assert!((moved - total).abs() < npf, "phase {phase}: moved {moved}, the gap {total}");
        }
    }

    /// The renderer route's rate loop closed through the mapping's fit (`read_mapping`,
    /// `displacement_ns`) and the rate law (`trim::RenderRate`): a renderer whose output clock
    /// is `out_ppm` off (positive: fast, its content heard earlier and earlier), which plays the
    /// rate asked a publish later and says when each frame is heard as it is (its resampler's
    /// ratio and hold in it: yse_shm.h, `rate_ask_ppb`), its publishes 10 ms apart and 0.3 ms
    /// jittered as the box's are. A renderer that tells its resampler's hold as its mean says
    /// the rate's effect only in steps of a pass (binaurald before 12-10: 64 frames, 1.33 ms),
    /// each taken for a new latency (`FIT_JUMP_NS`): the drift measured is then the clock less
    /// the rate, the rate asked runs to its budget and stays there. Returns (the rate applied at the end, the drift measured, the audio's displacement
    /// heard over the last minute: least and most, ms)
    fn rate_loop(out_ppm: f64, secs: f64) -> (f64, f64, f64, f64) {
        use crate::landing::Trim;
        let mut r = ro();
        let npf = r.npf;
        let mut law = crate::trim::RenderRate::default();
        let eps = out_ppm * 1e-6;
        let (lat, step) = (100e6, 10_000_000u64);
        let t0 = 2_000_000_000u64;
        // content heard by the renderer's output at the instant `t` (fractional frames): its
        // clock and the rate applied, integrated
        let (mut heard, mut applied, mut asked) = (0.0f64, 0.0f64, 0.0f64);
        let mut jit = 0x2545F491u64;
        let (mut lo, mut hi) = (f64::MAX, f64::MIN);
        let mut t = t0;
        while ((t - t0) as f64) < secs * 1e9 {
            t += step;
            heard += step as f64 * (1.0 + eps) * (1.0 + applied) / npf;
            // the frame heard `lat` from now, said heard then
            let k = (heard + lat * (1.0 + eps) * (1.0 + applied) / npf).floor();
            let exact = t as f64 + lat - (heard + lat * (1.0 + eps) * (1.0 + applied) / npf - k) * npf;
            jit ^= jit << 13;
            jit ^= jit >> 7;
            jit ^= jit << 17;
            let j = (jit % 600_001) as f64 - 300_000.0;
            map_at(&mut r, k as i64, (exact + j) as u64, true, t);
            // the audio's displacement as heard (positive: later), against the nominal content line
            let d_true = (t - t0) as f64 - heard * npf;
            if ((t - t0) as f64) > (secs - 60.0) * 1e9 {
                (lo, hi) = (lo.min(d_true), hi.max(d_true));
            }
            if let Some(d) = r.displacement_ns() {
                law.set_applied(applied);
                law.residual_measured(0.0, d, t);
            }
            // played a publish later
            applied = asked;
            asked = law.ask;
        }
        (applied, law.drift(), lo / 1e6, hi / 1e6)
    }

    /// `rate_loop` with a release `late_ns` late at `at_s` and owed back (`release_placed`,
    /// `owed_ask`) as engine/vs.rs drives it: the law told what the renderer applies less the
    /// repay's part. Returns (drift measured: at its most off the clock during the run, at the
    /// end; the audio's displacement at the end, ms)
    fn rate_loop_owed(out_ppm: f64, secs: f64, at_s: f64, late_ns: f64, follows: bool) -> (f64, f64, f64) {
        use crate::landing::Trim;
        let mut r = ro();
        let npf = r.npf;
        let mut law = crate::trim::RenderRate::default();
        let eps = out_ppm * 1e-6;
        let (lat, step) = (100e6, 10_000_000u64);
        let t0 = 2_000_000_000u64;
        // (the renderer reads at the rate it applies, on its output's clock, and hears each
        // frame its output's latency after it read it: `p` where it reads, `reads` back over
        // the latency for the frame heard)
        let (mut p, mut applied, mut asked) = (0.0f64, 0.0f64, 0.0f64);
        let mut reads: std::collections::VecDeque<(f64, f64)> = std::collections::VecDeque::new();
        let mut jit = 0x2545F491u64;
        let mut t = t0;
        let mut worst = 0.0f64;
        let mut late_done = false;
        while ((t - t0) as f64) < secs * 1e9 {
            t += step;
            p += step as f64 * (1.0 + eps) * (1.0 + applied) / npf;
            if !late_done && ((t - t0) as f64) >= at_s * 1e9 {
                late_done = true;
                p -= late_ns / npf;
                r.release_placed(late_ns, t, "test");
            }
            reads.push_back((t as f64, p));
            while reads.len() > 2 && reads[1].0 <= t as f64 - lat {
                reads.pop_front();
            }
            // it reads frame k now (what it read to, as a renderer publishes it), heard the
            // latency on, less its part read already
            let k = p.floor();
            r.h().r.store(k as u64, Ordering::Release);
            let exact = t as f64 + lat - (p - k) * npf / ((1.0 + eps) * (1.0 + applied));
            jit ^= jit << 13;
            jit ^= jit >> 7;
            jit ^= jit << 17;
            let j = (jit % 600_001) as f64 - 300_000.0;
            map_at(&mut r, k as i64, (exact + j) as u64, true, t);
            unsafe { (*r.hdr).rate_applied_ppb.store((applied * 1e9).round() as i64, Ordering::Release) };
            let mut next = asked;
            if let Some(d) = r.displacement_ns() {
                law.set_applied(r.law_applied());
                law.residual_measured(0.0, d, t);
                let lw = law.ask;
                next = lw + r.owed_ask(t, lw);
            }
            if late_done {
                worst = worst.max((law.drift() * 1e6 + out_ppm).abs());
            }
            // played a publish later (or never, by one that does not follow the rate: it says so)
            if follows {
                applied = asked;
            }
            asked = next;
        }
        // (the frame heard now: the one read the latency ago)
        let (a, b) = (reads[0], reads[1]);
        let heard = a.1 + (t as f64 - lat - a.0) / (b.0 - a.0) * (b.1 - a.1);
        let d_true = (t - t0) as f64 - lat - heard * npf;
        (worst, law.drift(), d_true / 1e6)
    }

    /// The maker's queue full (its thread behind): the tees handed back are parked, not freed
    /// on the tick, and handed on in order once it has room, before anything new is asked; the
    /// parking never grows. Before, a tee the full queue refused (try_send) was dropped where
    /// it was, on the tick: some 1.5 MB freed there
    #[test]
    fn a_full_maker_queue_parks_what_the_tick_frees() {
        let (mut m, jobs, _done, _buf_done) = RingMaker::unserved();
        let cap = m.spill.capacity();
        let more = 3;
        for _ in 0..2 * MAX_STREAMS + more {
            m.drop_buf(vec![7u8; 4096]);
        }
        assert_eq!((m.spill.len(), m.spill.capacity()), (more, cap));
        // (nothing asked while anything is parked)
        assert!(m.take_buf(0, 1, 4096).is_none());
        let freed = |jobs: &std::sync::mpsc::Receiver<RingJob>| {
            let (mut tees, mut asks) = (0, 0);
            while let Ok(j) = jobs.try_recv() {
                match j {
                    RingJob::DropBuf(b) => tees += (b.len() == 4096) as usize,
                    RingJob::Buf(..) => asks += 1,
                    _ => panic!("another job"),
                }
            }
            (tees, asks)
        };
        assert_eq!(freed(&jobs), (2 * MAX_STREAMS, 0));
        // room again: the parked ones go first, then the ask
        assert!(m.take_buf(0, 1, 4096).is_none());
        assert_eq!(m.spill.len(), 0);
        assert_eq!(freed(&jobs), (more, 1));
        assert_eq!(m.spill.capacity(), cap);
    }

    /// The tick taking nothing (its result channel full): the maker frees what it made and goes
    /// on to its next job, never waiting on the tick, and the tick asks again. Before, it sent
    /// with a send that blocks: every ring and tee after it, and every one to free, waited
    /// behind a result the tick would never take
    #[test]
    fn the_maker_never_waits_on_the_tick() {
        let (mut m, jobs, done, buf_done) = RingMaker::unserved();
        let lost = m.lost.clone();
        let (fin, fin_rx) = std::sync::mpsc::channel();
        let maker = std::thread::spawn(move || {
            ring_maker_serve(jobs, done, buf_done, &lost);
            let _ = fin.send(());
        });
        // (a tee for each slot and two more: the tick takes none)
        for k in 0..MAX_STREAMS + 2 {
            m.tx.send(RingJob::Buf(k as u32, 1, 64)).unwrap();
        }
        m.buf_asked[0] = Some((1, 64));
        m.tx.send(RingJob::DropBuf(vec![0u8; 64])).unwrap();
        let tx = std::mem::replace(&mut m.tx, std::sync::mpsc::sync_channel(1).0);
        drop(tx);
        // (a guard against a hang only: the maker returns at once once its queue is closed)
        assert!(fin_rx.recv_timeout(std::time::Duration::from_secs(60)).is_ok(), "the maker waits on the tick");
        maker.join().unwrap();
        assert_eq!(m.lost.load(Ordering::Acquire), 2);
        assert_eq!(std::iter::from_fn(|| m.buf_rx.try_recv().ok()).count(), MAX_STREAMS);
        // what it freed is asked again
        m.hand_on();
        assert_eq!(m.buf_asked[0], None);
    }

    /// A release 6 ms late owed back (12 s at 500 ppm) by a renderer that plays the rate and
    /// publishes no mapping all that while, the law's ask changing every tick (a line a tick):
    /// the repay's lines stay within the room they were made with (the reads over the ring's
    /// 3 s, a line a tick), never reallocated, and what was repaid by the read of a frame the
    /// ring still holds is told on the line that ran then. Forgotten only at a mapping, they
    /// grew a line a tick for the 12 s (12 000)
    #[test]
    fn a_repay_with_no_mapping_keeps_its_lines_bounded() {
        let mut r = ro();
        let npf = r.npf;
        let room = r.repay_room;
        let cap = r.repay_past.capacity();
        assert!(room <= cap && room < 4000, "{room} {cap}");
        let (step, t0) = (1_000_000u64, 2_000_000_000u64);
        let (mut p, mut applied) = (0.0f64, 0.0f64);
        let mut t = t0;
        r.owe(6e6, t0);
        let mut most = 0usize;
        // (what was repaid by each tick as told then, and the frame read then)
        let mut truth: Vec<(f64, f64, f64)> = Vec::new();
        while t < t0 + 12_500_000_000 {
            t += step;
            p += step as f64 * (1.0 + applied) / npf;
            r.h().r.store(p.floor() as u64, Ordering::Release);
            unsafe { (*r.hdr).rate_applied_ppb.store((applied * 1e9).round() as i64, Ordering::Release) };
            // (the law's own ask, a few ppm either way each tick)
            let law = if (t / step) % 2 == 0 { 3e-6 } else { -2e-6 };
            applied = law + r.owed_ask(t, law);
            truth.push((t as f64, p.floor(), r.repaid_at(t as f64)));
            most = most.max(r.repay_past.len());
            assert_eq!(r.repay_past.capacity(), cap, "reallocated at {} s", (t - t0) as f64 / 1e9);
        }
        eprintln!("12.5 s of repay, no mapping: at most {most} lines kept (room {room})");
        assert!(most <= room, "{most} lines, room {room}");
        assert!(r.owed == 0.0 && (r.repaid_at(t as f64) - 6e6).abs() < 1e3, "{} {}", r.owed, r.repaid_at(t as f64));
        // a frame the ring holds, read 1 s and 2.5 s ago (during the repay): told as repaid then
        for back in [1_000_000_000u64, 2_500_000_000] {
            let at = (t - back) as f64;
            let &(_, k, want) = truth.iter().find(|x| x.0 >= at).unwrap();
            let got = r.repaid_by_read(k, t);
            assert!((got - want).abs() < 1e3, "{back}: {got} {want}");
        }
    }

    /// A release measured 6 ms late, owed back at 500 ppm by a renderer that plays the rate,
    /// measured again 50 ms on (vshold.rs `vs_place_tick`) at 9, 2 and -1 ms: what is repaid by
    /// the repay's end is the release's lateness as last measured, none of an early one past
    /// what was repaid before it was measured early. The second measure moved the ring's timing
    /// alone: the 9 ms release repaid 6, the 2 ms one 6 as well (4 ms early for good)
    #[test]
    fn a_release_measured_again_is_owed_its_last_lateness() {
        for (late, want) in [(9e6, 9e6), (2e6, 2e6), (-1e6, 50e6 * OWED)] {
            let mut r = ro();
            let npf = r.npf;
            let (step, t0) = (1_000_000u64, 2_000_000_000u64);
            let (mut p, mut applied) = (0.0f64, 0.0f64);
            let mut t = t0;
            while t < t0 + 30_000_000_000 {
                t += step;
                p += step as f64 * (1.0 + applied) / npf;
                r.h().r.store(p.floor() as u64, Ordering::Release);
                unsafe { (*r.hdr).rate_applied_ppb.store((applied * 1e9).round() as i64, Ordering::Release) };
                if t == t0 + 1_000_000_000 {
                    r.release_placed(6e6, t, "test");
                }
                if t == t0 + 1_050_000_000 {
                    r.placed_again(6e6, late, t, "test");
                }
                applied = r.owed_ask(t, 0.0);
            }
            let paid = r.repaid_at(t as f64);
            assert!(r.owed == 0.0, "{late}: repaid within the run: {} ns left", r.owed);
            assert!((paid - want).abs() < 1e3, "{late}: repaid {:.3} ms, the release {:.3} ms late (want {:.3})", paid / 1e6, late / 1e6, want / 1e6);
        }
    }

    /// A release 6 ms late being owed back (500 ppm asked) and then a seek (a cut the renderer
    /// does not keep its latency across): nothing is owed after it, the content after the seek
    /// is not played fast, and the cut's new fit has no repay taken out of its offsets. Before,
    /// the repay ran on into the content after the seek until the old release's 6 ms were
    /// through. Apart, a landing (a resume's LAND) keeps the timeline: still owed
    #[test]
    fn a_seek_ends_a_repay_a_landing_does_not() {
        let ms = 1_000_000u64;
        let mut r = ro();
        r.release_placed(6e6, 1000 * ms, "test");
        assert_eq!(r.owed_ask(1010 * ms, 0.0), OWED, "owed back");
        crate::pump::Output::commit(&mut r, 0, 1, 0, Some(0), 0);
        assert_eq!(r.owed_ask(1020 * ms, 0.0), 0.0, "the seek's content played fast");
        assert_eq!((r.repaid_at(1030e6), r.repaid_by_read(0.0, 1030 * ms)), (0.0, 0.0), "the new fit's offsets have a repay taken out");
        let mut r = ro();
        r.release_placed(6e6, 1000 * ms, "test");
        assert_eq!(r.owed_ask(1010 * ms, 0.0), OWED, "owed back");
        r.reanchor();
        assert_eq!(r.owed_ask(1020 * ms, 0.0), OWED, "a landing (a resume's) ends no repay");
    }

    /// A renderer that plays the rate where it reads (a resampler) and tells where the frame it
    /// reads next is heard (its output's latency after), a release 6 ms late owed back at 500
    /// ppm: the frame the player writes next is told where it is heard, from the repay's start
    /// to its end, to a hundredth of a frame. The frames read and not heard yet were repaid as
    /// they were read: counted from the frames not read only, with the mapping's offsets taken
    /// at the instant it told (heard) rather than at the read, the told delay was late by the
    /// repay's rate times the output's latency (20 ms at 500 ppm: 0.48 frames)
    #[test]
    fn a_repay_is_told_where_the_renderer_reads_it() {
        let mut r = ro();
        let npf = r.npf;
        let (lat, step, queued) = (20e6, 1_000_000u64, 9000.0);
        let t0 = 2_000_000_000u64;
        let (mut p, mut applied) = (0.0f64, 0.0f64);
        // (t, read position) each tick, and (t, frame, when it is told heard) once owed
        let mut reads: Vec<(f64, f64)> = Vec::new();
        let mut told: Vec<(f64, f64, f64)> = Vec::new();
        let mut t = t0;
        while t < t0 + 20_000_000_000 {
            t += step;
            p += step as f64 * (1.0 + applied) / npf;
            reads.push((t as f64, p));
            r.h().r.store(p.floor() as u64, Ordering::Release);
            unsafe { (*r.hdr).rate_applied_ppb.store((applied * 1e9).round() as i64, Ordering::Release) };
            // the frame it reads next heard the output's latency on, less its part read already
            let k = p.floor();
            map_at(&mut r, k as i64, (t as f64 + lat - (p - k) * npf / (1.0 + applied)) as u64, true, t);
            if t == t0 + 3_000_000_000 {
                r.release_placed(6e6, t, "test");
            }
            let ask = r.owed_ask(t, 0.0);
            if t > t0 + 3_000_000_000
                && let Some(h) = r.heard_at(t)
            {
                // (as publish_timeline tells the player's write point)
                let e = p.floor() + queued;
                let x = h + (r.repaid_by_read(e, t) - r.repaid_at(t as f64)) / npf;
                told.push((t as f64, e, t as f64 + (e - x) * npf));
            }
            // played from the next read on
            applied = ask;
        }
        assert!(r.owed == 0.0, "repaid within the run: {} ns left", r.owed);
        let mut worst = 0.0f64;
        for &(at, e, when) in &told {
            // when it was read, heard the latency after
            let Some(w) = reads.windows(2).find(|w| w[1].1 >= e) else { continue };
            let read = w[0].0 + (e - w[0].1) / (w[1].1 - w[0].1) * (w[1].0 - w[0].0);
            let err = (when - (read + lat)) / npf;
            if err.abs() > worst.abs() {
                worst = err;
            }
            assert!(err.abs() < 0.01, "at {:.3} s: frame {e} told {err:+.3} frames off where it is heard", (at - t0 as f64) / 1e9);
        }
        eprintln!("{} told across the repay, the worst {worst:+.4} frames off", told.len());
    }

    /// A release 6 ms late, owed back, on a renderer that follows the rate and on one that does
    /// not (it says it applies none): the drift measured stays its output's clock throughout,
    /// off it by no more than the same run with no late release (the publishes' jitter, 4 ppm)
    /// and 2 ppm, and within 2 ppm of it at the end. The one that follows repays the 6 ms and
    /// its audio ends in the deadband; the one that does not keeps them, its audio walking at
    /// its clock alone. Told the rate asked for the repay as applied, the one that does not
    /// follow was read 400 to 500 ppm off its clock (the rig: +233 ppm, the rate run to its
    /// budget)
    #[test]
    fn a_late_release_owed_back_is_not_read_as_the_output_clock() {
        let (secs, at, late) = (120.0, 30.0, 6e6);
        for follows in [true, false] {
            for ppm in [0.0, 30.0, -50.0] {
                let (w0, _, _) = rate_loop_owed(ppm, secs, at, 0.0, follows);
                let (worst, drift, d) = rate_loop_owed(ppm, secs, at, late, follows);
                eprintln!("follows {follows}, output {ppm:+.0} ppm, 6 ms late at 30 s: the drift measured at most {worst:.2} ppm off the clock ({w0:.2} with no release late), at the end {:+.2} ppm; the audio at the end {d:+.3} ms", drift * 1e6);
                assert!(worst < w0 + 2.0, "{follows} {ppm}: the drift {worst} ppm off the clock");
                assert!((drift * 1e6 + ppm).abs() < 2.0, "{follows} {ppm}: drift {}", drift * 1e6);
                if follows {
                    assert!(d.abs() < crate::trim::DEADBAND_S * 1e3 + 0.35, "{ppm}: the audio {d} ms");
                } else {
                    let walk = late / 1e6 - ppm * 1e-6 * secs * 1e3;
                    assert!((d - walk).abs() < 0.01, "{ppm}: the audio {d} ms, its clock alone {walk}");
                }
            }
        }
    }

    /// The loop on a renderer that says when it plays as it is: the drift it measures is its
    /// output's clock and the rate asked cancels it, the audio held inside the deadband, at
    /// 0, 50 and 100 ppm either way. Past the rate's budget (150 ppm) the rate stands at the
    /// budget, the drift measured still the clock's (no runaway), the audio walking off at the
    /// difference alone
    #[test]
    fn the_renderers_rate_cancels_its_output_clock_through_the_fit() {
        let budget = crate::trim::RENDER_BUDGET;
        for ppm in [0.0, 50.0, -50.0, 100.0, -100.0, 150.0, -150.0] {
            let (applied, drift, lo, hi) = rate_loop(ppm, 300.0);
            eprintln!("output {ppm:+.0} ppm: applied {:+.2} ppm, drift measured {:+.2} ppm, the audio over the last minute {lo:+.3}..{hi:+.3} ms", applied * 1e6, drift * 1e6);
            // the drift measured is the clock's (positive: the audio later, a slow clock)
            assert!((drift * 1e6 + ppm).abs() < 2.0, "{ppm}: drift {}", drift * 1e6);
            if ppm.abs() * 1e-6 <= budget {
                assert!((applied * 1e6 + ppm).abs() < 2.0, "{ppm}: applied {}", applied * 1e6);
                // (the publishes' jitter leaves the drift measured a ppm or two off; at the
                // budget's edge, 100 ppm, nothing is left to walk that back: 0.24 ms past it)
                assert!(lo.abs().max(hi.abs()) < crate::trim::DEADBAND_S * 1e3 + 0.35, "{ppm}: {lo}..{hi}");
            } else {
                assert!((applied.abs() - budget).abs() < 1e-9 && applied * ppm < 0.0, "{ppm}: applied {}", applied * 1e6);
                // over the minute the audio moves by the clock past the budget, and no more
                let moved = (hi - lo) / 60.0 * 1e3;
                assert!((moved - (ppm.abs() - budget * 1e6)).abs() < 3.0, "{ppm}: moved {moved} ppm");
            }
        }
    }

    #[test]
    fn a_new_renderer_latency_restarts_the_fit() {
        let mut r = ro();
        map(&mut r, 0, 2_000_000_000, true);
        map(&mut r, 48, 2_000_000_000 + 1_000_000 + 20_000_000, true); // 20 ms later than before
        assert!((r.fit.unwrap().off - (2_020_000_000.0)).abs() < 1.0);
    }

    /// The pause hold: nothing is released while held and no mapping is
    /// read; at the release the release clock runs on from where it stood,
    /// `shift` later, and the fit moves by as much (the frame heard at the
    /// stop is heard `shift` later); the renderer's mappings are read again
    /// only once the gate opens, and then only one published after it, which
    /// the moved fit agrees with
    #[test]
    fn a_pause_holds_the_release_and_moves_the_timing_by_the_time_it_stood() {
        let mut r = ro();
        r.write(&vec![0u8; 48000 * 4]);
        for i in 0..40u64 {
            let t = 2_000_000_000 + i * 1_000_000;
            r.release(t);
            map_at(&mut r, (i * 48) as i64, t + 20_000_000, true, t);
        }
        let t_stop = 2_040_000_000u64;
        let heard = r.heard_at(t_stop).unwrap();
        let rel = r.released();
        let n_samples = r.samples.len();
        r.pause(t_stop, t_stop + 1_000_000, 0);
        assert!(r.vs.is_some_and(|p| (p.x_stop - heard).abs() < 1e-9) && r.map_blocked);
        // a mapping published while held (its delay counted on the stopped clock) is not read
        map_at(&mut r, 1920, 5_000_000_000, true, t_stop + 2_000_000);
        assert_eq!((r.heard_at(t_stop), r.samples.len()), (Some(heard), n_samples));
        let shift = 600_000_000.0;
        r.unpause(shift);
        assert!(r.vs.is_none());
        assert!((r.heard_at(t_stop + 600_000_000).unwrap() - heard).abs() < 1e-6, "the frame at the stop is heard the time it stood later");
        // the release clock stood: nothing before its time comes, then as before
        r.release(t_stop + 300_000_000);
        assert_eq!(r.released(), rel);
        r.release(2_039_000_000 + 600_000_000 + 10_000_000);
        assert_eq!(r.released(), rel + 480);
        // the gate: still blocked, then open, the stale mapping (published while held) never read
        r.read_mapping(t_stop + 700_000_000);
        assert_eq!(r.samples.len(), n_samples);
        r.open_mapping();
        r.read_mapping(t_stop + 701_000_000);
        assert_eq!(r.samples.len(), n_samples, "the mapping published while held is not read");
        // the renderer's next mapping, its timing moved by the pause: the fit agrees (not restarted)
        let t = 2_040_000_000 + 600_000_000;
        map_at(&mut r, 40 * 48, t + 20_000_000, true, t);
        assert_eq!(r.samples.len(), n_samples + 1, "taken into the fit, not a new latency");
        assert!((r.heard_at(t + 20_000_000).unwrap() - 40.0 * 48.0).abs() < 0.01);
    }

    /// a measured ring paused at 2.04 s and released 600 ms later, its mappings open again
    fn released_ro(before_pause: impl FnOnce(&mut RenderOut)) -> (RenderOut, u64) {
        let mut r = ro();
        r.write(&vec![0u8; 48000 * 4]);
        for i in 0..40u64 {
            let t = 2_000_000_000 + i * 1_000_000;
            r.release(t);
            map_at(&mut r, (i * 48) as i64, t + 20_000_000, true, t);
        }
        before_pause(&mut r);
        let t_stop = 2_040_000_000u64;
        r.pause(t_stop, t_stop + 1_000_000, 0);
        r.unpause(600_000_000.0);
        let t = 2_040_000_000 + 600_000_000;
        r.resume_sent(t as i64);
        r.open_mapping();
        (r, t)
    }

    /// the renderer's word on its resume of instant `tag` (proto 6), as it says it
    fn say_resumed(r: &mut RenderOut, tag: u64, d_ns: i64) {
        let h = r.hdr;
        seq_write(unsafe { &(*h).resumed_seq }, || unsafe {
            (*h).resumed_t_ns = tag as i64;
            (*h).resumed_ns = d_ns;
        });
    }

    /// A renderer on its own device says where its held output went on (proto 6): the ring's
    /// timing and the told delay move by it at its first mapping after, under FIT_JUMP_NS too
    /// (0.8 ms early) and over it (3 ms late); what is late is owed back (500 ppm), what is
    /// early is not. The first mapping's own noise moves nothing: it is one sample of the line
    #[test]
    fn a_release_the_renderer_says_moves_the_timing_and_owes_what_is_late() {
        for d in [-800_000i64, 3_000_000] {
            let (mut r, t) = released_ro(|_| {});
            let clock = r.clock.unwrap().0;
            say_resumed(&mut r, t, d);
            // its first mapping, 0.2 ms of noise on top of where it went on
            let noise = 200_000;
            map_at(&mut r, 40 * 48, (t as i64 + 20_000_000 + d + noise) as u64, true, t);
            assert_eq!(r.clock.unwrap().0 as i64, clock as i64 + d, "the release clock moved by what it said, not by the sample");
            let at = r.heard_at((t as i64 + 20_000_000 + d) as u64).unwrap();
            assert!((at - 40.0 * 48.0).abs() < 0.5, "{d}: the told delay moved at once: frame {at}");
            if d > 0 {
                assert!((r.owed - d as f64).abs() < 1.0, "late: owed back, {}", r.owed);
            } else {
                assert_eq!(r.owed, 0.0, "early: nothing owed");
            }
            // said once
            map_at(&mut r, 41 * 48, (t as i64 + 21_000_000 + d) as u64, true, t + 1_000_000);
            assert_eq!(r.clock.unwrap().0 as i64, clock as i64 + d);
        }
    }

    /// A cut the renderer keeps no latency across ends the release a word was awaited for:
    /// its word, written after, is never taken (the fit and the release start over at the cut,
    /// nothing owed). Across a kept cut it still places the release
    #[test]
    fn a_word_after_a_cut_not_kept_is_no_release_of_its() {
        for keep in [false, true] {
            let (mut r, t) = released_ro(|_| {});
            r.keeps = keep;
            let rel = r.released();
            r.commit(r.written(), 2, 3, Some(rel), 0);
            say_resumed(&mut r, t, 3_000_000);
            r.h().cut_ack.store(1, Ordering::Release);
            map_at(&mut r, 41 * 48, t + 24_000_000, true, t + 1_000_000);
            if keep {
                assert!((r.owed - 3e6).abs() < 1.0, "kept: the word places the release, {}", r.owed);
            } else {
                assert_eq!(r.owed, 0.0, "not kept: no release awaits it");
            }
        }
    }

    /// A word said for one release and written into the ring late (binaurald's reader writes it
    /// at its next read: a PAUSE came between, so it landed in the next hold) is that release's,
    /// not the next one's: the next release takes only its own word, by its instant
    #[test]
    fn a_word_of_an_earlier_release_landing_late_is_not_the_next_ones() {
        let (mut r, t1) = released_ro(|_| {});
        // paused again before the word for the first release was written, released again
        r.pause(t1 + 10_000_000, t1 + 11_000_000, 0);
        say_resumed(&mut r, t1, 5_000_000);
        r.unpause(300_000_000.0);
        let t2 = t1 + 10_000_000 + 300_000_000;
        r.resume_sent(t2 as i64);
        r.open_mapping();
        let clock = r.clock.unwrap().0;
        map_at(&mut r, 50 * 48, t2 + 20_000_000, true, t2);
        assert_eq!((r.clock.unwrap().0, r.owed), (clock, 0.0), "the first release's word moves nothing of the second");
        say_resumed(&mut r, t2, 2_000_000);
        map_at(&mut r, 51 * 48, t2 + 23_000_000, true, t2 + 1_000_000);
        assert_eq!(r.clock.unwrap().0, clock + 2_000_000, "its own word places it");
        assert!((r.owed - 2e6).abs() < 1.0);
    }

    /// Where nothing says the release's place (the renderer of proto 5, or one whose output is
    /// the engine's, which the engine measures), the first mapping after it is one more sample
    /// of the line, its noise (0.8 ms here) moving neither the release clock nor the debt; a
    /// renderer's word from before the pause (an earlier release's) is no word on this release
    #[test]
    fn a_release_nothing_says_is_no_step_at_its_first_noisy_mapping() {
        for stale in [false, true] {
            let (mut r, t) = released_ro(|r| {
                if stale {
                    say_resumed(r, 1_000_000_000, 5_000_000);
                }
            });
            let (clock, n) = (r.clock.unwrap().0, r.samples.len());
            map_at(&mut r, 40 * 48, t + 20_000_000 - 800_000, true, t);
            assert_eq!(r.clock.unwrap().0, clock, "stale {stale}: the release clock stays");
            assert_eq!(r.owed, 0.0);
            assert_eq!(r.samples.len(), n + 1, "stale {stale}: one sample of the line");
            let at = r.heard_at(t + 20_000_000).unwrap();
            assert!((at - 40.0 * 48.0).abs() < 40.0, "stale {stale}: averaged in, frame {at}");
        }
    }

    /// The renderer's output started over after the release (a new generation: a new latency,
    /// 20 ms more here), nothing said of the release's place: its latency is measured again
    /// (the fit restarts), the release clock and the debt are not moved by it (the box's pc-502
    /// walk-back: a new latency taken for the release's place)
    #[test]
    fn a_new_latency_after_a_release_restarts_the_fit_and_moves_no_release() {
        let (mut r, t) = released_ro(|_| {});
        let (clock, epoch) = (r.clock.unwrap().0, r.fit_epoch);
        map_at(&mut r, 40 * 48, t + 40_000_000, true, t);
        assert_eq!(r.clock.unwrap().0, clock);
        assert_eq!(r.owed, 0.0);
        assert!(r.fit_epoch > epoch, "the fit restarted on the new latency");
    }

    #[test]
    fn a_cut_waits_for_the_renderer_then_starts_over() {
        let mut r = ro();
        r.write(&vec![0u8; 4800 * 4]);
        map(&mut r, 100, 2_000_000_000, true);
        r.commit(4800, 2, 1, Some(4000), 0);
        assert!(r.cut_pending && r.fit.is_none());
        map(&mut r, 200, 2_100_000_000, true);
        assert!(r.cut_pending, "the renderer has not acknowledged");
        r.h().cut_ack.store(1, Ordering::Release);
        map(&mut r, 4000, 2_200_000_000, true);
        assert!(!r.cut_pending);
        map(&mut r, 4048, 2_201_000_000, true);
        assert!(r.fit.is_some());
        assert!(r.h().rel.load(Ordering::Acquire) >= 4000);
    }
}
