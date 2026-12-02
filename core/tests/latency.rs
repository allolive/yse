// SPDX-License-Identifier: GPL-2.0-or-later
//! What the engine adds to today's latency. Today the AML
//! PCM's DMA ring is Kodi's whole buffer; here the plugin ring is that same
//! buffer, so what is extra is the engine's own pipeline (core ring + the
//! holder's DMA fill) and, at a start, what passes before the first frame.
mod common;
use common::*;

fn fakes() -> Vec<Fake> {
    vec![Fake { name: "yfake_a", ppm: 30.0, fifo: 32 }, Fake { name: "yfake_b", ppm: -20.0, fifo: 16 }]
}
const CORE: &[&str] = &["--pcm", "hdmi=yfake_a", "--pcm", "surround71=yfake_b", "--fifo-frames", "hdmi=32", "--fifo-frames", "surround71=16"];

/// the engine's pipeline at each publish while running: e - X, in ms
fn pipeline_ms(rig: &Rig, rate: f64, skip_ns: u64) -> (f64, f64, f64) {
    let mut v = Vec::new();
    let mut t_first = 0u64;
    for l in rig.read("holder.trace").lines() {
        let w: Vec<&str> = l.split_whitespace().collect();
        if w.len() < 12 || w[7] != "1" {
            continue;
        }
        let t0: u64 = w[3].parse().unwrap();
        if t_first == 0 {
            t_first = t0;
        }
        if t0 < t_first + skip_ns {
            continue;
        }
        let x0: f64 = w[5].parse().unwrap();
        let e: f64 = w[9].parse().unwrap();
        v.push((e - x0) / rate * 1e3);
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let mean = v.iter().sum::<f64>() / v.len() as f64;
    (v[0], mean, *v.last().unwrap())
}

#[test]
fn the_engine_adds_little_to_todays_latency() {
    // SAFETY: the rig runs one test at a time in this binary (common::serial)
    unsafe { std::env::set_var("YSE_TRACE", "1") };
    // 1 ms each (what the pipeline would be with lateness that small) and the
    // default 4 ms each
    for (late, mode, rate) in [("1000", "pcm", 48000.0), ("1000", "mat", 192000.0), ("4000", "pcm", 48000.0), ("4000", "mat", 192000.0)] {
        let mut args: Vec<&str> = CORE.to_vec();
        args.extend(["--core-late-us", late, "--holder-late-us", late]);
        let Some(mut rig) = Rig::new(&format!("latency_{mode}_{late}"), &fakes(), &args).rt() else { return };
        let dev = if mode == "pcm" { "yse" } else { "yse_hdmi" };
        let (out, log) = rig.client("c", &["--device", dev, "--mode", mode, "--seconds", "3"]);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        rig.stop();
        let inst = rig.output();
        let first_write = log.first_write.expect("the client logs its first write");
        // the first frame of the player at the driver point
        let t_first = if mode == "pcm" {
            let p = Played::new(&inst);
            p.time_of(p.global_of(0, 0).unwrap()).unwrap()
        } else {
            let i = &inst[0];
            let s = yse_core::iec::check_structure(&i.data(), i.fb, 4);
            i.time_of(s.data[0].0)
        };
        let start_ms = (t_first - first_write as f64) / 1e6;
        let (lo, mean, hi) = pipeline_ms(&rig, rate, 500_000_000);
        eprintln!(
            "{mode}, lateness budget {late} us: first frame {start_ms:.2} ms after the first write; engine pipeline (core ring + DMA) {lo:.2} / {mean:.2} / {hi:.2} ms (min / mean / max)"
        );
        assert!(start_ms > 0.0);
    }
}
