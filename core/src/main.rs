// SPDX-License-Identifier: GPL-2.0-or-later
//! yse-core [--holder @sock] [--soc g12b] [--pcm hdmi=NAME] [--pcm surround71=NAME]
//!          [--fifo-frames [ROLE=]N] [--page PATH] [--render-sock @SOCK|none] [--renderer-file PATH|none] [--vs-offset-ms MS] [--tick-us N]
//!          [--switch-every-ms A:B] [--seed N] [--rt-cpu N] [--trace-reads N] [--verbose]

use yse_core::engine::{Config, Engine};
use yse_core::route::{Family, Role};

fn usage() -> ! {
    eprintln!(
        "usage: yse-core [--holder @sock] [--soc FAMILY] [--pcm hdmi=NAME] [--pcm surround71=NAME] \
         [--fifo-frames [ROLE=]N] [--page PATH] [--render-sock @SOCK|none] [--renderer-file PATH|none] [--vs-offset-ms MS] [--tick-us N] [--switch-every-ms A:B] \
         [--seed N] [--rt-cpu N] [--no-trim] [--lead-in-ms MS] [--spot-margin-ms MS] [--start-file PATH|none] [--log-file PATH] [--log-max-bytes N] [--trace-reads N] [--verbose]"
    );
    std::process::exit(2)
}

fn set_rt(cpu: usize) {
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_SET(cpu, &mut set);
        if libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set) < 0 {
            eprintln!("core: affinity cpu {cpu}: {}", std::io::Error::last_os_error());
        }
        // below the holder's priority (10): the holder keeps the output going
        let sp = libc::sched_param { sched_priority: 5 };
        if libc::sched_setscheduler(0, libc::SCHED_FIFO, &sp) < 0 {
            eprintln!("core: SCHED_FIFO: {}", std::io::Error::last_os_error());
        }
    }
}

extern "C" fn on_term(_: libc::c_int) {
    yse_core::engine::QUIT.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// the test rig makes this process real-time from outside once it is
/// spawned and says so with a file (YSE_RIG_GO): nothing starts before, at
/// normal priority, where a loaded machine starves it. Unset on the box
fn rig_go() {
    let Some(g) = std::env::var_os("YSE_RIG_GO") else { return };
    let g = std::path::PathBuf::from(g);
    for _ in 0..3000 {
        if g.exists() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// The box's persistent storage for the core's learned picture delta (`--delta-file`).
const DELTA_DIR: &str = "/storage/.cache";

fn main() {
    rig_go();
    // the log's writer first: created before SCHED_FIFO, at normal priority
    yse_core::log::start();
    // the HDMI copy's resampling table, made before any tick (engine/beside.rs)
    yse_core::resample::prime();
    // the test hooks' environment, read before any tick
    yse_core::engine::read_test_hooks();
    unsafe { libc::signal(libc::SIGTERM, on_term as *const () as libc::sighandler_t) };
    // the renderer route (Virtual Sound) by default, as on the box; "none" turns it off
    let mut cfg = Config { render_sock: Some(yse_core::shm::RENDER_SOCK_DEFAULT.into()), renderer_file: Some(yse_core::shm::RENDERER_FILE_DEFAULT.into()), ..Default::default() };
    // δ_prev kept across boots on the box's own storage (none where there is none: the rig)
    if std::path::Path::new(DELTA_DIR).is_dir() {
        cfg.delta_file = Some(std::path::Path::new(DELTA_DIR).join("yse-delta-prev"));
    }
    let mut rt_cpu = None;
    let (mut log_file, mut log_max) = (None, yse_core::logfile::MAX_BYTES);
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut val = || args.next().unwrap_or_else(|| usage());
        match a.as_str() {
            "--holder" => cfg.holder = val(),
            "--soc" => {
                cfg.family = Family::from_name(&val()).unwrap_or_else(|| usage());
                cfg.family_given = true;
            }
            "--pcm" => {
                let v = val();
                match v.split_once('=') {
                    Some(("hdmi", n)) => cfg.pcms.hdmi = Some(n.into()),
                    Some(("surround71", n)) => cfg.pcms.surround71 = Some(n.into()),
                    _ => usage(),
                }
            }
            "--fifo-frames" => {
                let v = val();
                match v.split_once('=') {
                    Some(("hdmi", n)) => cfg.fifo_by_role.push((Role::Hdmi, n.parse().unwrap_or_else(|_| usage()))),
                    Some(("surround71", n)) => cfg.fifo_by_role.push((Role::Surround71, n.parse().unwrap_or_else(|_| usage()))),
                    _ => cfg.fifo_frames = v.parse().unwrap_or_else(|_| usage()),
                }
            }
            "--page" => cfg.page = Some(val().into()),
            "--render-sock" => cfg.render_sock = Some(val()).filter(|v| v != "none"),
            "--renderer-file" => cfg.renderer_file = Some(val()).filter(|v| v != "none").map(Into::into),
            "--delta-file" => cfg.delta_file = Some(val()).filter(|v| v != "none").map(Into::into),
            "--vs-offset-ms" => cfg.vs_offset_ns = (val().parse::<f64>().unwrap_or_else(|_| usage()) * 1e6) as i64,
            "--tick-us" => cfg.tick_ns = val().parse::<u64>().unwrap_or_else(|_| usage()) * 1000,
            "--switch-every-ms" => {
                let v = val();
                let (a, b) = v.split_once(':').unwrap_or_else(|| usage());
                cfg.switch_every_ms = Some((a.parse().unwrap_or_else(|_| usage()), b.parse().unwrap_or_else(|_| usage())));
            }
            "--core-late-us" => cfg.core_late_ns = val().parse::<u64>().unwrap_or_else(|_| usage()) * 1000,
            "--holder-late-us" => cfg.holder_late_ns = val().parse::<u64>().unwrap_or_else(|_| usage()) * 1000,
            "--seed" => cfg.seed = val().parse().unwrap_or_else(|_| usage()),
            "--rt-cpu" => rt_cpu = Some(val().parse().unwrap_or_else(|_| usage())),
            "--verbose" => cfg.verbose = true,
            "--test-deepen-untold" => cfg.test_deepen_untold = true,
            "--trace-reads" => cfg.trace_reads = val().parse().unwrap_or_else(|_| usage()),
            "--no-trim" => cfg.trim = false,
            "--lead-in-ms" => cfg.lead_in_ms = val().parse().unwrap_or_else(|_| usage()),
            "--spot-margin-ms" => cfg.spot_margin_ns = val().parse::<u64>().unwrap_or_else(|_| usage()) * 1_000_000,
            "--log-file" => log_file = Some(std::path::PathBuf::from(val())),
            "--log-max-bytes" => log_max = val().parse().unwrap_or_else(|_| usage()),
            "--start-file" => cfg.start_file = Some(val().into()).filter(|p: &std::path::PathBuf| p.as_os_str() != "none"),
            _ => usage(),
        }
    }
    if let Some(p) = log_file {
        yse_core::log::to_file(p, log_max);
    }
    // every page locked as it is touched, now and in later mappings (Y4): the tick's text,
    // data and rings never evicted under the box's memory pressure. On fault, the lock is the
    // resident set, never whole thread stacks; without CAP_IPC_LOCK under RLIMIT_MEMLOCK (a
    // user's rig) it fails, said, and nothing changes (no MCL_FUTURE, no later mapping limited)
    if unsafe { libc::mlockall(libc::MCL_CURRENT | libc::MCL_FUTURE | libc::MCL_ONFAULT) } < 0 {
        yse_core::yse_log!("core: memory not locked (mlockall: {}): its pages can be evicted", std::io::Error::last_os_error());
    } else {
        yse_core::yse_log!("core: memory locked as it is touched (mlockall on fault)");
    }
    if let Some(c) = rt_cpu {
        set_rt(c);
    }
    let mut e = match Engine::attach(cfg) {
        Ok(e) => e,
        Err(err) => {
            yse_core::log::flush();
            eprintln!("core: {err}");
            std::process::exit(1);
        }
    };
    let r = e.run();
    yse_core::log::flush();
    if let Err(err) = r {
        eprintln!("core: {err}");
        std::process::exit(1);
    }
}
