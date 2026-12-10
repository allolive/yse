// SPDX-License-Identifier: GPL-2.0-or-later
//! The engine's own log file, beside the journal (`--log-file`): the journal on the box is
//! overrun by the kernel's decoder messages within minutes, and what the engine said around an
//! incident was gone by the time it was looked at (box 12-10, 06:42). Each line is written to
//! the file with its wall-clock time, as the journal shows it, and to stderr as before.
//!
//! The holder and the core write the same file (O_APPEND: a line is one write, never torn).
//! At `max` bytes it is renamed to `<path>.1` (the one before replaced), so the two files hold
//! at most twice `max`. The rename is done under an flock on `<path>.lock` and only by the
//! writer that finds the file at `path` still the one it wrote, past `max`: two daemons never
//! both rotate it (which would leave the newest lines' file renamed over the older ones). A
//! writer whose file was renamed by the other one opens `path` again before its next line.
//! The holder's C writer (holder/yse_holder.c `logfile_*`) does the same.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

/// the default size at which the file is rotated (20 MiB; two files kept)
pub const MAX_BYTES: u64 = 20 * 1024 * 1024;

pub struct LogFile {
    path: PathBuf,
    rotated: PathBuf,
    lock: PathBuf,
    max: u64,
    f: Option<File>,
    /// a failure said once on stderr (then the file is tried again at each line)
    failed: bool,
}

impl LogFile {
    pub fn new(path: &Path, max: u64) -> LogFile {
        let mut rotated = path.as_os_str().to_owned();
        rotated.push(".1");
        let mut lock = path.as_os_str().to_owned();
        lock.push(".lock");
        LogFile { path: path.into(), rotated: rotated.into(), lock: lock.into(), max: max.max(1), f: None, failed: false }
    }

    /// the line, time-stamped, appended; a failure said once to stderr
    pub fn write_line(&mut self, line: &[u8]) {
        let r = self.try_write(line);
        match r {
            Ok(()) => self.failed = false,
            Err(e) => {
                if !self.failed {
                    eprintln!("log file {}: {e}: lines go to stderr only until it can be written", self.path.display());
                }
                self.failed = true;
                self.f = None;
            }
        }
    }

    fn try_write(&mut self, line: &[u8]) -> std::io::Result<()> {
        // renamed by the other daemon (or removed): the file at the path again
        let stale = match (&self.f, std::fs::metadata(&self.path)) {
            (Some(f), Ok(m)) => f.metadata()?.ino() != m.ino(),
            (Some(_), Err(_)) => true,
            (None, _) => true,
        };
        if stale {
            self.f = Some(OpenOptions::new().create(true).append(true).open(&self.path)?);
        }
        let mut buf = Vec::with_capacity(line.len() + 32);
        stamp(&mut buf);
        buf.extend_from_slice(line);
        buf.push(b'\n');
        let f = self.f.as_mut().unwrap();
        f.write_all(&buf)?;
        if f.metadata()?.len() >= self.max {
            self.rotate()?;
        }
        Ok(())
    }

    /// `path` to `path.1` under the lock, if `path` is still this writer's file and still full
    fn rotate(&mut self) -> std::io::Result<()> {
        let lock = OpenOptions::new().create(true).append(true).open(&self.lock)?;
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let ours = self.f.as_ref().unwrap().metadata()?.ino();
        let r = match std::fs::metadata(&self.path) {
            Ok(m) if m.ino() == ours && m.len() >= self.max => std::fs::rename(&self.path, &self.rotated),
            _ => Ok(()),
        };
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_UN) };
        self.f = None;
        r
    }
}

/// "Dec 10 06:42:08.066123 " in local time, as the journal shows it
fn stamp(buf: &mut Vec<u8>) {
    let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
    unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &mut ts) };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&ts.tv_sec, &mut tm) };
    let mut out = [0u8; 32];
    let n = unsafe { libc::strftime(out.as_mut_ptr() as *mut libc::c_char, out.len(), c"%b %d %H:%M:%S".as_ptr(), &tm) };
    buf.extend_from_slice(&out[..n]);
    let _ = write!(buf, ".{:06} ", ts.tv_nsec / 1000);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("yse-logfile-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn lines(p: &Path) -> Vec<String> {
        std::fs::read_to_string(p).map(|s| s.lines().map(String::from).collect()).unwrap_or_default()
    }

    /// past the size the file goes to .1, the one before replaced: never more than two files,
    /// each line whole and time-stamped, the newest lines in the file at the path
    #[test]
    fn the_log_file_rotates_into_two_files() {
        let d = dir("one");
        let p = d.join("yse.log");
        let mut f = LogFile::new(&p, 4096);
        for i in 0..1000 {
            f.write_line(format!("core: line {i:04} {}", "x".repeat(40)).as_bytes());
        }
        let (now, old) = (lines(&p), lines(&d.join("yse.log.1")));
        assert!(!old.is_empty() && !now.is_empty());
        assert!(std::fs::metadata(&p).unwrap().len() < 4096 && std::fs::metadata(d.join("yse.log.1")).unwrap().len() < 4096 + 100);
        let n: Vec<u32> = old.iter().chain(now.iter()).map(|l| l.split(" line ").nth(1).unwrap()[..4].parse().unwrap()).collect();
        assert!(n.windows(2).all(|w| w[1] == w[0] + 1), "in order, none lost between the two files: {n:?}");
        assert_eq!(*n.last().unwrap(), 999);
        // "Dec 10 06:42:08.066123 core: ..."
        let l = &now[0];
        let t = l.split(" core: ").next().unwrap();
        assert!(t.len() == 22 && t.as_bytes()[15] == b'.', "the time first: {l}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// two writers (the holder and the core) on one file: the file rotated by one of them only
    /// (each line in one of the two files, none in a third, none torn), and the writer whose
    /// file was renamed under it writes to the new one at the path. The two write side by side,
    /// neither more than 100 lines (7 KB) ahead of the other (a barrier): the two files keep at
    /// least `max` bytes of the newest lines, so each writer's last line is in them. Unpaced, a
    /// writer scheduled after the other had finished wrote its 2000 lines (146 KB, over the two
    /// files' 128 KB) alone, the other's all rotated out ("its last line kept": none, 1 run in 9)
    #[test]
    fn two_writers_rotate_it_once_each_time() {
        let d = dir("two");
        let p = d.join("yse.log");
        let max = 64 * 1024;
        let side_by_side = std::sync::Arc::new(std::sync::Barrier::new(2));
        let hs: Vec<_> = ["core", "holder"]
            .into_iter()
            .map(|who| {
                let p = p.clone();
                let b = side_by_side.clone();
                std::thread::spawn(move || {
                    let mut f = LogFile::new(&p, max);
                    for i in 0..2000 {
                        if i % 100 == 0 {
                            b.wait();
                        }
                        f.write_line(format!("{who}: line {i:05} {}", "y".repeat(30)).as_bytes());
                    }
                })
            })
            .collect();
        for h in hs {
            h.join().unwrap();
        }
        let (now, old) = (lines(&p), lines(&d.join("yse.log.1")));
        let files: Vec<_> = std::fs::read_dir(&d).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).filter(|n| !n.ends_with(".lock")).collect();
        assert_eq!(files.len(), 2, "{files:?}");
        for l in old.iter().chain(now.iter()) {
            assert!(l.ends_with(&"y".repeat(30)) && (l.contains(" core: line ") || l.contains(" holder: line ")), "a torn line: {l}");
        }
        // each writer's newest lines are in the file at the path, its own in order
        for who in ["core", "holder"] {
            let n: Vec<u32> = old.iter().chain(now.iter()).filter(|l| l.contains(&format!(" {who}: "))).map(|l| l.split(" line ").nth(1).unwrap()[..5].parse().unwrap()).collect();
            assert!(n.windows(2).all(|w| w[1] > w[0]), "{who}: in order");
            assert_eq!(*n.last().unwrap(), 1999, "{who}: its last line kept");
        }
        assert!(std::fs::metadata(&p).unwrap().len() < max + 100);
        let _ = std::fs::remove_dir_all(&d);
    }
}
