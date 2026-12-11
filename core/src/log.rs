// SPDX-License-Identifier: GPL-2.0-or-later
//! The core's log: never written from the thread that logs. stderr is the
//! journal on the box (a socket that fills when journald is slow) and a file
//! off it (page cache writeback): a write there can take tens of ms, and the
//! pump blocked that long lets the output reach carrier pads the holder can
//! no longer cut (told delay off by the stall). A line goes into a bounded
//! queue a thread at normal priority writes out; one that finds it full is
//! counted, and the count said with the next line written.

use std::io::Write;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::time::Duration;

/// A line's bytes, carried by value: formatted on the caller's stack, never in a String, so
/// the real-time tick allocates nothing for it and nothing it allocated is freed by this
/// thread (Y6: malloc's arena locks between the SCHED_FIFO tick and this SCHED_OTHER thread).
/// The channel's slots are allocated once with it. A line longer than this is cut and says so
pub const LINE_BYTES: usize = 1536;

pub struct Line {
    len: usize,
    cut: bool,
    buf: [u8; LINE_BYTES],
}

impl Line {
    const CUT: &'static [u8] = b" [the line cut here]";

    pub fn of(a: std::fmt::Arguments) -> Line {
        let mut l = Line { len: 0, cut: false, buf: [0; LINE_BYTES] };
        let _ = std::fmt::Write::write_fmt(&mut l, a);
        l
    }

    fn bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

impl std::fmt::Write for Line {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let room = LINE_BYTES - Self::CUT.len();
        if self.cut {
            return Ok(());
        }
        let b = s.as_bytes();
        if self.len + b.len() <= room {
            self.buf[self.len..self.len + b.len()].copy_from_slice(b);
            self.len += b.len();
        } else {
            // cut on a character boundary, then said
            let mut k = room - self.len;
            while k > 0 && !s.is_char_boundary(k) {
                k -= 1;
            }
            self.buf[self.len..self.len + k].copy_from_slice(&b[..k]);
            self.len += k;
            self.buf[self.len..self.len + Self::CUT.len()].copy_from_slice(Self::CUT);
            self.len += Self::CUT.len();
            self.cut = true;
        }
        Ok(())
    }
}

/// Unboxed on purpose: a Box per line would be allocated on the tick
#[allow(clippy::large_enum_variant)]
enum Msg {
    Line(Line),
    Flush(SyncSender<()>),
    /// a file written whole; `say`: its first write and every failure logged
    File(std::path::PathBuf, String, bool),
}

static TX: OnceLock<SyncSender<Msg>> = OnceLock::new();
/// `--log-file`: each line written there too (logfile.rs), from the first one queued after it
static FILE: OnceLock<(std::path::PathBuf, u64)> = OnceLock::new();

/// the log's lines also to `path`, rotated at `max` bytes (logfile.rs); set once
pub fn to_file(path: std::path::PathBuf, max: u64) {
    let _ = FILE.set((path, max));
}
static DROPPED: AtomicU64 = AtomicU64::new(0);

/// the writer started (main does it before the core takes SCHED_FIFO; one
/// started later lowers itself to normal priority)
pub fn start() {
    tx();
}

fn tx() -> &'static SyncSender<Msg> {
    TX.get_or_init(|| {
        let (tx, rx) = sync_channel(1024);
        std::thread::Builder::new().name("yse-log".into()).spawn(move || writer(rx)).expect("the log thread");
        tx
    })
}

/// The calling thread at normal priority and on every CPU: a helper thread spawned from the
/// core's SCHED_FIFO thread inherits its policy, priority and CPU (main sets them before
/// `Engine::attach`). The ring maker and the reaper did: at FIFO 5 on the core's own CPU, the
/// ring maker's prefault of a TrueHD ring (9.2 MB) held that CPU against the core, at the same
/// priority, until done (the box, batch8: a core tick 10-16 ms late at every TrueHD start on the
/// renderer route, the holder's DMA dry 10-22 times with the core's frames waiting)
pub fn off_the_tick() {
    unsafe {
        let sp = libc::sched_param { sched_priority: 0 };
        libc::sched_setscheduler(0, libc::SCHED_OTHER, &sp);
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        let n = libc::sysconf(libc::_SC_NPROCESSORS_CONF).max(1) as usize;
        for c in 0..n.min(libc::CPU_SETSIZE as usize) {
            libc::CPU_SET(c, &mut set);
        }
        libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set);
    }
}

fn writer(rx: Receiver<Msg>) {
    off_the_tick();
    let mut told = 0;
    let mut said: Vec<std::path::PathBuf> = Vec::new();
    let mut file: Option<crate::logfile::LogFile> = None;
    for m in rx {
        if file.is_none()
            && let Some((p, max)) = FILE.get()
        {
            file = Some(crate::logfile::LogFile::new(p, *max));
        }
        let d = DROPPED.load(Ordering::Relaxed);
        let mut e = std::io::stderr().lock();
        if d != told {
            let t = format!("core: {} log lines dropped (the log could not keep up)", d - told);
            let _ = writeln!(e, "{t}");
            if let Some(f) = file.as_mut() {
                f.write_line(t.as_bytes());
            }
            told = d;
        }
        match m {
            Msg::Line(l) => {
                let _ = e.write_all(l.bytes());
                let _ = e.write_all(b"\n");
                if let Some(f) = file.as_mut() {
                    f.write_line(l.bytes());
                }
            }
            Msg::Flush(ack) => {
                let _ = ack.send(());
            }
            Msg::File(path, body, say) => {
                // whole or not at all: written beside, then renamed over
                let tmp = path.with_extension("tmp");
                let r = std::fs::write(&tmp, body).and_then(|_| std::fs::rename(&tmp, &path));
                match r {
                    Err(err) if say => {
                        let _ = writeln!(e, "core: {} not written: {err}", path.display());
                    }
                    Ok(()) if say && !said.contains(&path) => {
                        let _ = writeln!(e, "core: {} written (and again at each change, not said)", path.display());
                        said.push(path);
                    }
                    _ => {}
                }
            }
        }
    }
}

/// one line, formatted here into its fixed buffer and queued (never blocks, never allocates)
pub fn line_args(a: std::fmt::Arguments) {
    if let Err(TrySendError::Full(_)) = tx().try_send(Msg::Line(Line::of(a))) {
        DROPPED.fetch_add(1, Ordering::Relaxed);
    }
}

/// one line already in a String (off the tick)
pub fn line(s: String) {
    line_args(format_args!("{s}"));
}

/// a status file written whole by the log's thread (never from the pump); dropped, counted,
/// when the queue is full
pub fn write_file_later(path: std::path::PathBuf, body: String) {
    if let Err(TrySendError::Full(_)) = tx().try_send(Msg::File(path, body, false)) {
        DROPPED.fetch_add(1, Ordering::Relaxed);
    }
}

/// as `write_file_later`, its first write and any failure said in the log (a file kept
/// across boots, whose absence is otherwise silent)
pub fn write_file_said(path: std::path::PathBuf, body: String) {
    if let Err(TrySendError::Full(_)) = tx().try_send(Msg::File(path, body, true)) {
        DROPPED.fetch_add(1, Ordering::Relaxed);
    }
}

/// everything queued so far written (at exit; never from the pump)
pub fn flush() {
    let (ack, done) = sync_channel(1);
    if tx().send(Msg::Flush(ack)).is_ok() {
        let _ = done.recv_timeout(Duration::from_secs(2));
    }
}

/// a line to the log (never blocks)
#[macro_export]
macro_rules! yse_log {
    ($($a:tt)*) => { $crate::log::line_args(format_args!($($a)*)) };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// a thread pinned to one CPU (as one spawned from the pinned core is) is on every CPU after
    #[test]
    fn a_helper_thread_leaves_the_core_s_cpu() {
        let n = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_CONF) } as usize;
        let got = std::thread::spawn(move || unsafe {
            let mut one: libc::cpu_set_t = std::mem::zeroed();
            libc::CPU_SET(0, &mut one);
            libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &one);
            off_the_tick();
            let mut set: libc::cpu_set_t = std::mem::zeroed();
            libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set);
            (libc::CPU_COUNT(&set) as usize, libc::sched_getscheduler(0))
        })
        .join()
        .unwrap();
        assert_eq!(got, (n, libc::SCHED_OTHER));
    }

    #[test]
    fn a_line_is_formatted_whole_or_cut_and_said() {
        let l = Line::of(format_args!("core: stream {} at {:.3} ms", 2, 1.5));
        assert_eq!(l.bytes(), b"core: stream 2 at 1.500 ms");
        let long = "é".repeat(LINE_BYTES);
        let l = Line::of(format_args!("{long}"));
        let t = std::str::from_utf8(l.bytes()).expect("cut on a character boundary");
        assert!(t.ends_with(" [the line cut here]") && l.bytes().len() <= LINE_BYTES, "{}", t.len());
    }
}
