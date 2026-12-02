// SPDX-License-Identifier: GPL-2.0-or-later
//! Does the trim fight the genlock? An off-box coupled
//! model, run as a test; it prints a table and checks the configuration the
//! engine is to use.
//!
//! What the model takes from the code (yacer's patches: the genlock and the trim):
//! - the genlock aligns the phase of Kodi's clock to the display, never its
//!   rate: when the picture's residual against the clock leaves PHASE_NOISE
//!   (0.5 ms) it steps the clock by the offset (ErrorAdjust(-offset));
//! - the trim moves the audio rate level at most 15 ppm per second, within
//!   the 50 ppm budget.
//! Assumptions (not measured; the box tests settle them later):
//! - A1 Kodi keeps its audio on its clock in its own view: a genlock step is
//!   followed by the audio at once, and the engine's H and trim displacement
//!   D are hidden from Kodi;
//! - A2 the picture's residual δ against Kodi's clock drifts at the display's
//!   rate error against the clock (the refresh crystal), 1:1 cadence;
//! - A3 the trim is a proportional loop on its input with time constant TAU,
//!   slew- and budget-limited; its input is δ − δ_prev minus its
//!   own displacement.
//! So the lead (audio against picture, after H) is L = D − (δ − δ0).

const DT: f64 = 1e-3;
const PHASE_NOISE: f64 = 0.5e-3;
const SLEW: f64 = 15e-6; // per second
const BUDGET: f64 = 50e-6;
const TAU: f64 = 10.0;

#[derive(Clone, Copy, Debug)]
enum Trim {
    Off,
    On { deadband: f64 },
}

#[derive(Debug, Default)]
struct Out {
    max_lead: f64,
    rms_lead: f64,
    genlock_steps: u64,
    trim_reversals: u64,
}

fn run(drift: f64, genlock: bool, trim: Trim, secs: f64) -> Out {
    let (mut delta, mut d, mut rate) = (0.0f64, 0.0f64, 0.0f64);
    let mut o = Out::default();
    let mut sum2 = 0.0;
    let mut last_sign = 0i8;
    let steps = (secs / DT) as u64;
    let vblank = (1.0 / 60.0 / DT).round() as u64;
    for k in 0..steps {
        delta += drift * DT;
        // the genlock checks the phase each frame
        if genlock && k % vblank == 0 && delta.abs() > PHASE_NOISE {
            delta = 0.0; // the clock is stepped by the offset; the audio follows it
            o.genlock_steps += 1;
        }
        if let Trim::On { deadband } = trim {
            let residual = delta - d;
            let want = if residual.abs() <= deadband { 0.0 } else { (residual - deadband * residual.signum()) / TAU };
            let want = want.clamp(-BUDGET, BUDGET);
            rate += (want - rate).clamp(-SLEW * DT, SLEW * DT);
            d += rate * DT;
            let s = if rate > 1e-9 { 1 } else if rate < -1e-9 { -1 } else { 0 };
            if s != 0 && last_sign != 0 && s != last_sign {
                o.trim_reversals += 1;
            }
            if s != 0 {
                last_sign = s;
            }
        }
        let lead = d - delta;
        o.max_lead = o.max_lead.max(lead.abs());
        sum2 += lead * lead;
    }
    o.rms_lead = (sum2 / steps as f64).sqrt();
    o
}

#[test]
fn the_trim_does_not_fight_the_genlock_with_a_deadband_of_its_phase_noise() {
    let secs = 1800.0;
    eprintln!("drift   config                         max|L| ms  rms ms  genlock steps/min  trim reversals/min");
    let mut checked = 0;
    for &drift in &[5e-6, 20e-6, 50e-6] {
        let cases: [(&str, bool, Trim); 4] = [
            ("genlock only", true, Trim::Off),
            ("genlock + trim, no deadband", true, Trim::On { deadband: 0.0 }),
            ("genlock + trim, deadband 0.5 ms", true, Trim::On { deadband: PHASE_NOISE }),
            ("trim only (pulldown)", false, Trim::On { deadband: 0.0 }),
        ];
        let mut res = Vec::new();
        for (name, g, t) in cases {
            let o = run(drift, g, t, secs);
            eprintln!(
                "{:>3.0} ppm {:<32} {:>8.3} {:>7.3} {:>17.1} {:>19.1}",
                drift * 1e6,
                name,
                o.max_lead * 1e3,
                o.rms_lead * 1e3,
                o.genlock_steps as f64 / (secs / 60.0),
                o.trim_reversals as f64 / (secs / 60.0)
            );
            res.push(o);
        }
        // the deadband configuration: never worse than the genlock alone, no hunting
        assert!(res[2].max_lead <= res[0].max_lead + 1e-9, "{drift}");
        assert_eq!(res[2].trim_reversals, 0, "{drift}");
        checked += 1;
    }
    assert_eq!(checked, 3);
}
