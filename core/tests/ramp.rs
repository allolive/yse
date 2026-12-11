// SPDX-License-Identifier: GPL-2.0-or-later
//! The client's ramp (`--ramp`) read back: where the HDMI copy's speed reads the content between
//! its frames (resample.rs), the ramp says where it read, to a small part of a frame, so a copy
//! read at its speed is judged by the frames it played as one read frame for frame is.
mod common;
use common::*;
use yse_core::resample::{HALF, MOST, put, sample, table};
use yse_core::shm::fmt;

/// The client's content as it writes it with `--ramp` (S32, 2 channels): frames `from..from+n`
/// of segment `seg` (test/yse_kodi_client.c)
fn written(seg: u32, from: u32, n: u32) -> Vec<[u8; 8]> {
    (from..from + n)
        .map(|i| {
            let v = 0x8000_0000u32 | (seg & 0x7f) << 24 | (i & 0xff_ffff);
            let mut f = [0u8; 8];
            f[..4].copy_from_slice(&v.to_le_bytes());
            f[4..].copy_from_slice(&ramp_of(i & 0xff_ffff).to_le_bytes());
            f
        })
        .collect()
}

/// The content read as the HDMI copy reads it (engine/beside.rs `beside_resampled`: the table's
/// read between two frames, each channel a sample of the format, put back in it): from a whole
/// frame at `first` (a placement's), at its most speed (`MOST`) until `off` of a frame past one
/// (a displacement walked out), then at speed `1 + rate`. Each frame read with the place it was
/// read at
fn read_at(frames: &[[u8; 8]], first: usize, off: f64, rate: f64) -> Vec<([u8; 8], f64)> {
    let t = table();
    let mut out = Vec::new();
    let (mut i, mut f) = (first as i64, 0.0);
    let mut lead = true;
    while (i as usize) + HALF + 1 < frames.len() {
        let mut o = [0u8; 8];
        for c in 0..2 {
            let x = |k: i64| sample(&frames[k as usize][c * 4..], fmt::S32_LE);
            let v = if f == 0.0 { x(i) } else { t.read(i, f, x) };
            put(&mut o[c * 4..], fmt::S32_LE, v);
        }
        out.push((o, i as f64 + f));
        lead &= f < off;
        let p = f + 1.0 + if lead { MOST } else { rate };
        (i, f) = (i + p.floor() as i64, p - p.floor());
    }
    out
}

/// frames apart, across the index's wrap (2^24) either side
fn apart(a: f64, b: f64) -> f64 {
    let w = (1u64 << 24) as f64;
    let d = a - b;
    (d - (d / w).round() * w).abs()
}

/// A ramp read between its frames at the speeds the copy reads at (none, ±500 ppm, and its most:
/// ±2000 ppm, `resample::MOST`), from a whole frame (a placement's) walked out to 0.37 of a
/// frame past one at its most speed: each frame read says the place it was read at, to `RAMP_READ_OFF`
/// of a frame, but within `RAMP_EDGE` of the ramp's wrap (the sinc reads across it there), and
/// over the index's wrap. The tag read between two frames comes out anywhere in the index
/// (measured here: the sinc's gain at 0 Hz times full scale, into its segment bits), which is why the period comes from the
/// place read before; and no frame read between two passes for one as written (`content`)
#[test]
fn a_ramp_read_between_its_frames_says_where() {
    let (seg, from, n) = (1, 16_770_000u32 - 200_000, 240_000u32);
    let frames = written(seg, from, n);
    let mut report = Vec::new();
    for ppm in [0.0, 500.0, -500.0, 2000.0, -2000.0] {
        let rate = ppm * 1e-6;
        let read = read_at(&frames, HALF + 1, 0.37, rate);
        let mut r = RampReader::default();
        let (mut worst, mut tag_worst, mut placed) = (0f64, 0f64, 0usize);
        for (o, at) in &read {
            let truth = (from as f64 + at) % (1u64 << 24) as f64;
            let tag = (u32::from_le_bytes([o[0], o[1], o[2], o[3]]) & 0xff_ffff) as f64;
            tag_worst = tag_worst.max(apart(tag, truth));
            if at.fract() != 0.0 {
                // (one passes for its own index only read within the output's rounding of it)
                assert!(content(o).is_none_or(|c| apart(c.1 as f64, truth) < 1.0 / RAMP_STEP as f64), "{ppm} ppm: a frame read between two at {at} passes for one as written: {:?}", content(o));
            }
            let phase = truth % RAMP_PERIOD as f64;
            let inside = phase >= RAMP_EDGE && phase <= RAMP_PERIOD as f64 - RAMP_EDGE;
            match r.next(o) {
                Some((s, x)) => {
                    assert_eq!(s, seg, "{ppm} ppm: the segment at {at}");
                    worst = worst.max(apart(x, truth));
                    placed += 1;
                }
                None => assert!(!inside, "{ppm} ppm: not read as a place at {at} (its phase {phase:.2})"),
            }
        }
        let share = placed as f64 / read.len() as f64;
        report.push(format!("{ppm:+} ppm: {} frames, {:.2} % read as a place, worst {worst:.4} frames off; the tag alone up to {tag_worst:.0} frames off", read.len(), share * 100.0));
        assert!(worst < RAMP_READ_OFF, "{ppm} ppm: a place read {worst} frames off");
        assert!(share > 1.0 - 2.0 * (RAMP_EDGE + 1.0) / RAMP_PERIOD as f64, "{ppm} ppm: {share} read as a place");
    }
    eprintln!("{}", report.join("\n"));
}

/// The reader's anchor and what moves it: nothing read as a place before a frame as written;
/// silence to the bit (a pad) moves the place by none, so the frames after a pad read on from
/// before it; a frame as written anchors it again anywhere (a placement elsewhere); a frame
/// whose ramp disagrees with the place counted (a fade's) is no place
#[test]
fn the_ramp_reads_on_from_a_frame_as_written() {
    let frames = written(2, 100_000, 20_000);
    let read = read_at(&frames, HALF + 1, 0.5, 0.0);
    // no anchor: frames read between two say nothing
    let mut r = RampReader::default();
    assert!(read[1..50].iter().all(|(o, _)| r.next(o).is_none()));
    // anchored, through a pad of 100 frames of silence
    let mut r = RampReader::default();
    let mut seq: Vec<([u8; 8], Option<f64>)> = read[..1000].iter().map(|(o, at)| (*o, Some(100_000.0 + at))).collect();
    seq.splice(500..500, std::iter::repeat_n(([0u8; 8], None), 100));
    for (o, truth) in &seq {
        let got = r.next(o);
        match truth {
            None => assert_eq!(got, None),
            Some(t) if (t % RAMP_PERIOD as f64) >= RAMP_EDGE && (t % RAMP_PERIOD as f64) <= RAMP_PERIOD as f64 - RAMP_EDGE => {
                assert!(got.is_some_and(|g| (g.1 - t).abs() < RAMP_READ_OFF), "{t}: {got:?}")
            }
            _ => {}
        }
    }
    // a frame as written elsewhere anchors it there
    let far = written(2, 300_000, 1)[0];
    assert_eq!(r.next(&far), Some((2, 300_000.0)));
    // a frame scaled (a fade) is no place
    let mut faded = [0u8; 8];
    let o = read[700].0;
    for c in 0..2 {
        put(&mut faded[c * 4..], fmt::S32_LE, sample(&o[c * 4..], fmt::S32_LE) * 0.5);
    }
    let mut r = RampReader::default();
    r.next(&written(2, 100_000 + 699, 1)[0]);
    assert_eq!(r.next(&faded), None);
}

/// Silence is no place; a frame as written is its index, the ramp's and the tag's complement's
/// (the client without `--ramp`) alike
#[test]
fn a_frame_as_written_is_its_index() {
    let mut r = RampReader::default();
    assert_eq!(r.next(&[0u8; 8]), None);
    let frames = written(3, 5000, 1);
    assert_eq!(content(&frames[0]), Some((3, 5000)));
    assert_eq!(r.next(&frames[0]), Some((3, 5000.0)));
    let v = 0x8000_0000u32 | 3 << 24 | 5000;
    let mut f = [0u8; 8];
    f[..4].copy_from_slice(&v.to_le_bytes());
    f[4..].copy_from_slice(&(!v).to_le_bytes());
    assert_eq!(content(&f), Some((3, 5000)));
    assert_eq!(r.next(&f), Some((3, 5000.0)));
}
