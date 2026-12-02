// SPDX-License-Identifier: GPL-2.0-or-later
//! The driver's picture stamp (/sys/class/video/pic_probe):
//! one line per real vsync, `<real> <ns> <pts> <g> <k> <n>`,
//! `ns` the first active line on CLOCK_MONOTONIC_RAW, `pts` the 90 kHz pts
//! Kodi checked in for the frame on screen from that vsync (0: no picture,
//! or a Kodi packet without a pts). A frame's picture start t_pic is the
//! `ns` of its first vsync on screen: k = 0 while emulating (n > 1), the
//! first line with a new pts otherwise.
//!
//! δ_drv = t_pic(P) − t_due(P), t_due the instant Kodi's clock reaches P
//! (the page's clock sample). The audio follows that clock to a frame by the
//! told delay, which the engine times from the AML driver, so δ_drv is the
//! picture against the sound with no Kodi vblank pairing in it. A verbose
//! diagnostic: a reader thread at normal priority, off the RT tick.

use std::io::{BufRead, BufReader};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Line {
    pub real: u64,
    pub ns: i64,
    pub pts90: u64,
    pub g: u64,
    pub k: u32,
    pub n: u32,
}

pub fn parse(s: &str) -> Option<Line> {
    let v: Vec<&str> = s.split_whitespace().collect();
    if v.len() < 6 {
        return None;
    }
    Some(Line { real: v[0].parse().ok()?, ns: v[1].parse().ok()?, pts90: v[2].parse().ok()?, g: v[3].parse().ok()?, k: v[4].parse().ok()?, n: v[5].parse().ok()? })
}

/// the frame starts the lines show: (t_pic ns RAW, 90 kHz pts)
#[derive(Default)]
pub struct Starts {
    last_pts: Option<u64>,
}

impl Starts {
    /// a line; Some when it starts a frame on screen
    pub fn feed(&mut self, l: &Line) -> Option<(i64, u64)> {
        if l.pts90 == 0 {
            self.last_pts = None; // no picture (or no pts): no start to time
            return None;
        }
        let new = self.last_pts != Some(l.pts90);
        self.last_pts = Some(l.pts90);
        let starts = if l.n > 1 { l.k == 0 && new } else { new };
        starts.then_some((l.ns, l.pts90))
    }
}

/// the 2^32-tick period of the 90 kHz pts, in µs
const WRAP_US: i64 = (1i64 << 32) * 100 / 9;

/// Kodi's µs pts of a 90 kHz check-in pts (truncated, under 11 µs), in the
/// 2^32-tick period nearest the clock (as Kodi's AMLLatency unwraps it)
pub fn kodi_us(pts90: u64, clock_us: i64) -> i64 {
    let base = (pts90 & 0xffff_ffff) as i64 * 100 / 9;
    let k = ((clock_us - base) as f64 / WRAP_US as f64).round() as i64;
    base + k * WRAP_US
}

/// δ_drv in ns from a frame start and the page's clock sample
pub fn delta_drv_ns(t_pic_ns: i64, pts90: u64, clock_raw_ns: i64, clock_us: i64, speed: f64) -> Option<f64> {
    if clock_raw_ns == 0 || speed <= 0.0 || pts90 == 0 {
        return None;
    }
    let t_due = clock_raw_ns as f64 + (kodi_us(pts90, clock_us) - clock_us) as f64 * 1000.0 / speed;
    Some(t_pic_ns as f64 - t_due)
}

/// the latest frame start the reader saw
pub type Latest = Arc<Mutex<Option<(i64, u64)>>>;

/// A reader thread on `path` (it blocks until each vsync), at SCHED_OTHER on
/// any CPU: the core's RT tick never waits on it. Absent or "off": it looks
/// again every second.
pub fn spawn(path: String) -> Latest {
    let latest: Latest = Arc::new(Mutex::new(None));
    let out = latest.clone();
    let _ = std::thread::Builder::new().name("yse-picprobe".into()).spawn(move || {
        unsafe {
            let p = libc::sched_param { sched_priority: 0 };
            libc::pthread_setschedparam(libc::pthread_self(), libc::SCHED_OTHER, &p);
            let mut set: libc::cpu_set_t = std::mem::zeroed();
            for c in 0..libc::CPU_SETSIZE as usize {
                libc::CPU_SET(c, &mut set);
            }
            libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set);
        }
        let mut starts = Starts::default();
        let mut last_real = None;
        loop {
            let Ok(f) = std::fs::File::open(&path) else {
                std::thread::sleep(Duration::from_secs(1));
                continue;
            };
            // a blocking sysfs read returns one line per vsync; a reopen per line
            // is what such an attribute expects
            let mut r = BufReader::new(f);
            let mut s = String::new();
            if r.read_line(&mut s).unwrap_or(0) == 0 || s.trim() == "off" {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            let Some(l) = parse(&s) else {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            };
            // a read that did not block (the same vsync again): never spin
            if last_real == Some(l.real) {
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
            last_real = Some(l.real);
            if let Some(st) = starts.feed(&l)
                && let Ok(mut g) = out.lock()
            {
                *g = Some(st);
            }
        }
    });
    latest
}

#[cfg(test)]
mod tests {
    use super::*;

    fn l(real: u64, ns: i64, pts90: u64, k: u32, n: u32) -> Line {
        Line { real, ns, pts90, g: real, k, n }
    }

    #[test]
    fn a_line_parses() {
        assert_eq!(parse("12 3456 900 4 0 1\n"), Some(Line { g: 4, ..l(12, 3456, 900, 0, 1) }));
        assert_eq!(parse("off"), None);
    }

    #[test]
    fn in_2d_a_frame_starts_at_its_first_vsync_with_a_new_pts() {
        let mut s = Starts::default();
        // 24p on 60 Hz: 3:2
        let lines = [l(1, 100, 1000, 0, 1), l(2, 200, 1000, 0, 1), l(3, 300, 1000, 0, 1), l(4, 400, 4754, 0, 1), l(5, 500, 4754, 0, 1)];
        let got: Vec<_> = lines.iter().filter_map(|x| s.feed(x)).collect();
        assert_eq!(got, vec![(100, 1000), (400, 4754)]);
    }

    #[test]
    fn while_emulating_a_frame_starts_at_k_0() {
        let mut s = Starts::default();
        let lines = [l(1, 100, 1000, 0, 4), l(2, 200, 1000, 1, 4), l(3, 300, 1000, 2, 4), l(4, 400, 1000, 3, 4), l(5, 500, 4754, 0, 4), l(6, 600, 4754, 1, 4)];
        let got: Vec<_> = lines.iter().filter_map(|x| s.feed(x)).collect();
        assert_eq!(got, vec![(100, 1000), (500, 4754)]);
    }

    #[test]
    fn pts_0_is_no_picture() {
        let mut s = Starts::default();
        assert!(s.feed(&l(1, 100, 1000, 0, 1)).is_some());
        assert!(s.feed(&l(2, 200, 0, 0, 1)).is_none());
        assert_eq!(s.feed(&l(3, 300, 1000, 0, 1)), Some((300, 1000)));
        assert_eq!(delta_drv_ns(1, 0, 1, 1, 1.0), None);
    }

    #[test]
    fn the_pts_unwraps_to_the_period_nearest_the_clock() {
        assert_eq!(kodi_us(90_000, 1_000_000), 1_000_000);
        // 9 ticks = 100 µs; truncated otherwise (under 11 µs)
        assert_eq!(kodi_us(9, 0), 100);
        assert_eq!(kodi_us(10, 0), 111);
        // a clock one period on: the same tick count is a period later
        assert_eq!(kodi_us(90_000, WRAP_US + 1_000_000), WRAP_US + 1_000_000);
        // just past a wrap, the clock just before it
        assert_eq!(kodi_us(9, WRAP_US - 50), WRAP_US + 100);
    }

    #[test]
    fn delta_drv_is_the_picture_start_against_the_clock() {
        // Kodi's clock at 5 s reads 1 000 000 µs; the frame at 1 020 000 µs (91 800 ticks) is due 20 ms later
        let clock_raw = 5_000_000_000i64;
        let d = delta_drv_ns(clock_raw + 20_000_000 + 41_700_000, 91_800, clock_raw, 1_000_000, 1.0).unwrap();
        assert!((d - 41_700_000.0).abs() < 1.0, "{d}");
        assert_eq!(delta_drv_ns(1, 1, 0, 1, 1.0), None);
    }

    #[test]
    fn the_reader_follows_a_file() {
        let dir = std::env::temp_dir().join(format!("yse-picprobe-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("pic_probe");
        std::fs::write(&p, "7 123456 900 7 0 1\n").unwrap();
        let latest = spawn(p.display().to_string());
        let t0 = std::time::Instant::now();
        while latest.lock().unwrap().is_none() && t0.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(*latest.lock().unwrap(), Some((123456, 900)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
