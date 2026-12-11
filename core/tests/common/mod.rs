// SPDX-License-Identifier: GPL-2.0-or-later
//! The off-box rig: the C parts built with make, a holder and a core run as
//! processes, fake backends (pcm_yfake) behind them, and the player side
//! driven by real alsa-lib clients through the plugin. What the fakes logged
//! is the reference; nothing here reads the engine's own figures.
#![allow(dead_code)]

pub mod hold;

use std::os::unix::fs::OpenOptionsExt;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

pub fn engine_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf()
}

/// make test-tools once per test binary; YSE_ALSA_CFLAGS when the alsa headers are not installed
pub fn build_dir() -> PathBuf {
    static BUILT: OnceLock<PathBuf> = OnceLock::new();
    BUILT
        .get_or_init(|| {
            let mut c = Command::new("make");
            c.arg("-C").arg(engine_dir()).arg("-s").arg("test-tools");
            if let Ok(f) = std::env::var("YSE_ALSA_CFLAGS") {
                c.arg(format!("ALSA_CFLAGS={f}"));
            }
            let st = c.status().expect("make");
            assert!(st.success(), "make test-tools failed");
            engine_dir().join("build")
        })
        .clone()
}

/// one rig at a time: every test owns the laptop's CPUs while it measures
pub fn serial() -> MutexGuard<'static, ()> {
    static M: Mutex<()> = Mutex::new(());
    M.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct Fake {
    pub name: &'static str,
    pub ppm: f64,
    pub fifo: u32,
}

/// The PCMs of the rig's configuration (`Rig::new`) that are the engine's own devices (the
/// plugin, or a plug over it); every other is a card (a fake). The stand-in renderer is told
/// which its output is (`--out-engine`)
pub const ENGINE_PCMS: &[&str] = &["yse", "yse_direct", "yse_render", "yse_render_plug", "yse_hdmi"];

pub struct Rig {
    pub dir: PathBuf,
    pub sock: String,
    pub conf: PathBuf,
    pub holder: Option<Child>,
    pub core: Option<Child>,
    pub core_args: Vec<String>,
    pub fakes: Vec<String>,
    /// the box's /run/yse here: the player page, the timed start's answer
    /// and the renderer's file, on tmpfs as there (`run_dir`)
    pub run: PathBuf,
    pub page: PathBuf,
    /// the core's renderer socket (Virtual Sound) and its file
    pub render_sock: String,
    pub renderer_file: PathBuf,
    /// the holder and the core run at SCHED_FIFO, as on the box (rtkit)
    pub rt: bool,
    /// real-time grants the test holds back (`hold_rt`): the tag, how long
    rt_hold: std::cell::RefCell<Vec<(String, u64)>>,
    test: String,
    _guard: MutexGuard<'static, ()>,
}

impl Rig {
    pub fn new(test: &str, fakes: &[Fake], core_args: &[&str]) -> Rig {
        Self::new_with_holder_env(test, fakes, core_args, &[])
    }

    /// a rig whose holder runs with extra environment (an LD_PRELOAD shim)
    pub fn new_with_holder_env(test: &str, fakes: &[Fake], core_args: &[&str], holder_env: &[(&str, &str)]) -> Rig {
        let guard = serial();
        let b = build_dir();
        let dir = rig_dir(test);
        let run = run_dir(test);
        let sock = format!("@yse-test-{}-{}", std::process::id(), test);
        let page = run.join("page");
        let mut conf = format!(
            "pcm_type.yfake {{ lib \"{b}/libasound_module_pcm_yfake.so\" }}\n\
             ctl_type.yfake {{ lib \"{b}/libasound_module_ctl_yfake.so\" }}\n\
             ctl.yse_codec {{ type yfake file \"{codec}\" }}\n\
             pcm_type.yse {{ lib \"{b}/libasound_module_pcm_yse.so\" }}\n\
             pcm.yse {{ type yse holder \"{sock}\" ctl \"yse_codec\" page \"{page}\" }}\n\
             pcm.yse_direct {{ type yse holder \"{sock}\" ctl \"yse_codec\" page \"{page}\" direct_hdmi \"direct_file\" direct_surround71 \"direct_file\" direct_family 41 }}\n\
             pcm.direct_file {{ type file slave.pcm \"null\" file \"{direct}\" format \"raw\" }}\n\
             pcm.yse_render {{ type yse holder \"{sock}\" ctl \"yse_codec\" page \"{page}\" role \"render\" }}\n\
             pcm.yse_render_plug {{ type plug slave.pcm {{ type mmap_emul slave.pcm \"yse_render\" }} }}\n\
             pcm.yse_hdmi {{\n\
               @args [ AES0 AES1 AES2 AES3 ]\n\
               @args.AES0 {{ type integer default 4 }}\n\
               @args.AES1 {{ type integer default 130 }}\n\
               @args.AES2 {{ type integer default 0 }}\n\
               @args.AES3 {{ type integer default 2 }}\n\
               type yse holder \"{sock}\" ctl \"yse_codec\" page \"{page}\"\n\
               AES0 $AES0 AES1 $AES1 AES2 $AES2 AES3 $AES3\n\
             }}\n",
            b = b.display(),
            page = page.display(),
            codec = dir.join("codec").display(),
            direct = run.join("direct.raw").display()
        );
        // the fakes' files (what each played, its meta) on tmpfs, as the writers' files
        // (`writer_file`) and the direct PCM's (the player's thread writes it): each fake
        // writes them as it plays, on a thread of the process that plays it (the holder's, the
        // stand-in renderer's), and its meta in that process's calls. On the rig's disk such
        // a write waited behind the machine's other writes (548 ms measured on this host with
        // 3.3 GB dirty, 12-10): a fake's sink thread fell more
        // than its 2 s buffer behind the DMA in a full suite run (12-10, soft_hold.rs: it took
        // nothing from 1.9 s into an instance to its end, 8 s later, and its file held the
        // buffer's last 2 s four times over in place of what played: 5 bursts read out of
        // order). Copied into the rig's directory when it is kept (`Drop`)
        for f in fakes {
            conf += &format!(
                "pcm.{} {{ type yfake sink \"{}\" ppm {} fifo_frames {} }}\n",
                f.name,
                run.join(f.name).display(),
                f.ppm,
                f.fifo
            );
        }
        let conf_path = dir.join("asound.conf");
        let renderer_file = run.join("renderer");
        fs::write(&conf_path, conf).unwrap();
        let mut r = Rig {
            dir,
            sock,
            conf: conf_path,
            holder: None,
            core: None,
            core_args: core_args.iter().map(|s| s.to_string()).collect(),
            fakes: fakes.iter().map(|f| f.name.to_string()).collect(),
            run,
            page,
            render_sock: format!("@yse-test-render-{}-{}", std::process::id(), test),
            renderer_file: renderer_file.clone(),
            rt: true,
            rt_hold: Default::default(),
            test: test.to_string(),
            _guard: guard,
        };
        r.start_holder_env(holder_env);
        r.start_core();
        r
    }

    pub fn alsa_path(&self) -> String {
        format!("/usr/share/alsa/alsa.conf:{}", self.conf.display())
    }

    fn log(&self, name: &str) -> fs::File {
        fs::OpenOptions::new().create(true).append(true).open(self.dir.join(name)).unwrap()
    }

    /// a real-time writer's stderr, appended to (`writer_file`)
    fn writer_log(&self, name: &str) -> fs::File {
        fs::OpenOptions::new().create(true).append(true).open(self.writer_file(name)).unwrap()
    }

    pub fn start_holder(&mut self) {
        self.start_holder_env(&[]);
    }

    /// a holder with extra environment (fault injection)
    pub fn start_holder_env(&mut self, env: &[(&str, &str)]) {
        let err = Stdio::from(self.log("holder.log"));
        self.start_holder_with(env, err);
    }

    /// a holder writing its stderr where given (a stalling pipe)
    pub fn start_holder_with(&mut self, env: &[(&str, &str)], stderr: Stdio) {
        let go = self.go_file("holder");
        let _ = fs::remove_file(&go);
        // YSE_RIG_HOLDER_ARGS in `env`: more arguments for the holder, space-separated (the test's)
        let extra: Vec<String> = env.iter().find(|(k, _)| *k == "YSE_RIG_HOLDER_ARGS").map(|(_, v)| v.split_whitespace().map(String::from).collect()).unwrap_or_default();
        let c = Command::new(build_dir().join("yse-holder"))
            .args(["--sock", &self.sock, "--verbose"])
            .args(&extra)
            .envs(rig_gated().then(|| ("YSE_RIG_GO", go.clone())))
            .envs(env.iter().copied())
            .env("ALSA_CONFIG_PATH", self.alsa_path())
            .envs(std::env::var_os("YSE_TRACE").map(|_| ("YSE_HOLDER_TRACE", self.dir.join("holder.trace"))))
            .stdout(Stdio::null())
            .stderr(stderr)
            .die_with_parent()
            .spawn()
            .unwrap();
        self.rt &= realtime(&c, 10, &self.dir.join("holder.log"));
        self.go("holder");
        self.holder = Some(c);
        std::thread::sleep(Duration::from_millis(100));
    }

    pub fn start_core(&mut self) {
        self.start_core_env(&[]);
    }

    /// a core with extra environment (fault injection)
    pub fn start_core_env(&mut self, env: &[(&str, &str)]) {
        let err = Stdio::from(self.log("core.log"));
        self.start_core_with(env, err);
    }

    /// a core writing its stderr where given (a stalling pipe)
    pub fn start_core_with(&mut self, env: &[(&str, &str)], stderr: Stdio) {
        let c = self.core_gated_with("core", env, stderr);
        self.release_core(c, "core");
    }

    /// A core made real-time now and held at its go file (`tag`) until
    /// `release_core`: a core the test starts at a moment it chooses (a
    /// replacement mid-stream) is not then left waiting for rtkit, whose burst
    /// limit a suite's many grants reach (a core meant to take over 1.5 s
    /// after its predecessor was stopped waited 5.5 s for its grant: the
    /// player's drain waited with it)
    pub fn core_gated(&mut self, tag: &str, env: &[(&str, &str)]) -> std::process::Child {
        let err = Stdio::from(self.log("core.log"));
        self.core_gated_with(tag, env, err)
    }

    fn core_gated_with(&mut self, tag: &str, env: &[(&str, &str)], stderr: Stdio) -> std::process::Child {
        // a restarted core under a CoreELEC build ran 0.7 s at normal priority
        // before rtkit made it real-time: a 50 ms tick, the holder took it for
        // gone and killed it. It waits for its go file (YSE_RIG_GO)
        let go = self.go_file(tag);
        let _ = fs::remove_file(&go);
        let c = Command::new(env!("CARGO_BIN_EXE_yse-core"))
            // a second core held until its predecessor went, gated in any case
            .envs((rig_gated() || tag != "core").then(|| ("YSE_RIG_GO", go.clone())))
            .envs(env.iter().copied())
            .args(["--holder", &self.sock, "--verbose", "--page"])
            .arg(&self.page)
            .arg("--start-file")
            .arg(self.start_file())
            .args(["--render-sock", &self.render_sock, "--renderer-file"])
            .arg(&self.renderer_file)
            .args(&self.core_args)
            .env("ALSA_CONFIG_PATH", self.alsa_path())
            // every wakeup it gives a writer (YSE_RIG_TRACE, and the wakeup
            // test): a stalled write says whose it was. Off by default: file
            // writes in the real-time tick are not what a rig should measure
            .envs(trace_on().then(|| ("YSE_CORE_NOTIFY_TRACE", self.dir.join("notify.trace"))))
            .stdout(Stdio::null())
            .stderr(stderr)
            .die_with_parent()
            .spawn()
            .unwrap();
        self.rt &= realtime(&c, 5, &self.dir.join("core.log"));
        c
    }

    /// a core from `core_gated` goes on (the one before it reaped)
    pub fn release_core(&mut self, c: std::process::Child, tag: &str) {
        self.go(tag);
        self.core = Some(c);
        // the core advertises once it has probed the backends
        let t0 = Instant::now();
        while !self.read("holder.log").contains("core attached") || !self.read("core.log").contains("advertising")
            && !self.read("core.log").contains("attached")
        {
            assert!(t0.elapsed() < Duration::from_secs(5), "core did not attach");
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    pub fn signal_core(&mut self, sig: i32) {
        if let Some(c) = &self.core {
            unsafe { libc::kill(c.id() as i32, sig) };
        }
    }

    pub fn signal_holder(&self, sig: i32) {
        if let Some(h) = &self.holder {
            unsafe { libc::kill(h.id() as i32, sig) };
        }
    }

    /// the holder dies (SIGKILL) and is reaped
    pub fn kill_holder(&mut self) {
        if let Some(mut h) = self.holder.take() {
            let _ = h.kill();
            let _ = h.wait();
        }
    }

    /// the core stopped as systemd stops it (SIGTERM), and how it ended
    pub fn term_core(&mut self) -> Option<std::process::ExitStatus> {
        let mut c = self.core.take()?;
        unsafe { libc::kill(c.id() as i32, libc::SIGTERM) };
        c.wait().ok()
    }

    pub fn reap_core(&mut self) {
        if let Some(mut c) = self.core.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    pub fn read(&self, name: &str) -> String {
        fs::read_to_string(self.dir.join(name)).unwrap_or_default()
    }

    /// the Kodi-pattern client, blocking; under `timeout` (CLIENT_LIMIT_S)
    pub fn client(&self, tag: &str, args: &[&str]) -> (Output, ClientLog) {
        self.client_env(tag, args, &[])
    }

    /// the client with extra environment (fault injection in the player alone)
    pub fn client_env(&self, tag: &str, args: &[&str], env: &[(&str, &str)]) -> (Output, ClientLog) {
        self.client_go_after(tag, args, env, &|| {})
    }

    /// `client_env`, its go given only once `before_go` returns (it is real-time
    /// by then): a test that places the player's start against the core's own
    /// timing waits there
    pub fn client_go_after(&self, tag: &str, args: &[&str], env: &[(&str, &str)], before_go: &dyn Fn()) -> (Output, ClientLog) {
        let log = self.writer_file(&format!("{tag}.client"));
        let c = client_command()
            .args(args)
            .args(["--codec-card", "yse_codec"])
            .arg("--log")
            .arg(&log)
            .env("ALSA_CONFIG_PATH", self.alsa_path())
            .envs(trace_on().then(|| ("YSE_PLUGIN_TRACE", self.writer_file(&format!("{tag}.plugin.trace")))))
            .envs(env.iter().copied())
            .envs(self.go_env(tag))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        self.client_rt_with(&c, tag, before_go);
        let out = c.wait_with_output().unwrap();
        fs::write(self.dir.join(format!("{tag}.stderr")), &out.stderr).unwrap();
        (out, ClientLog::parse(&fs::read_to_string(&log).unwrap_or_default()))
    }

    /// A file a real-time writer under test writes as it runs (the player's
    /// log and the plugin's trace, on the player's thread; the stand-in
    /// renderer's log, on its output thread): on tmpfs (`run`), as the box's
    /// /run/yse, and linked from the rig's directory, where it is read and
    /// where it is copied when the rig goes. On a disk such a write waits for
    /// the disk: an append and flush of one trace line at SCHED_RR 1 blocked
    /// 32 ms on this host's ext4 with builds writing (0.01 ms at most on
    /// tmpfs), and the suite once measured a write 142.9 ms after the poll
    /// that found room, the core and the holder on time (the wakeup test):
    /// the rig's disk, not the engine
    pub fn writer_file(&self, name: &str) -> PathBuf {
        let at = self.run.join(name);
        let link = self.dir.join(name);
        if fs::symlink_metadata(&link).is_ok_and(|m| !m.file_type().is_symlink()) {
            // one the rig wrote before (a second client of the tag) goes on there
            let _ = fs::rename(&link, &at);
        }
        let _ = fs::remove_file(&link);
        std::os::unix::fs::symlink(&at, &link).unwrap();
        at
    }

    /// A test tool of build/ (`exe`) run to its end as a client is: under `timeout`, real-time
    /// and gated, with the rig's alsa configuration; its stdout and stderr returned
    pub fn tool(&self, tag: &str, exe: &str, args: &[&str]) -> Output {
        let mut c = Command::new("timeout");
        c.args(["--kill-after=5", &CLIENT_LIMIT_S.to_string()]).arg(build_dir().join(exe)).args(args);
        c.die_with_parent();
        let c = c
            .env("ALSA_CONFIG_PATH", self.alsa_path())
            .envs(self.go_env(tag))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        self.client_rt(&c, tag);
        let out = c.wait_with_output().unwrap();
        fs::write(self.dir.join(format!("{tag}.stderr")), &out.stderr).unwrap();
        out
    }

    /// the client in the background, under `timeout`; killed when the guard
    /// goes, a test that panics included
    pub fn client_spawn(&self, tag: &str, args: &[&str]) -> ClientGuard {
        let log = self.writer_file(&format!("{tag}.client"));
        let c = client_command()
            .args(args)
            .args(["--codec-card", "yse_codec"])
            .arg("--log")
            .arg(&log)
            .env("ALSA_CONFIG_PATH", self.alsa_path())
            .envs(trace_on().then(|| ("YSE_PLUGIN_TRACE", self.writer_file(&format!("{tag}.plugin.trace")))))
            .envs(self.go_env(tag))
            .stdout(Stdio::null())
            .stderr(self.writer_log(&format!("{tag}.stderr")))
            .spawn()
            .unwrap();
        self.client_rt(&c, tag);
        ClientGuard(Some(c))
    }

    /// the player at SCHED_FIFO 1, under the core and the holder: Kodi's sink
    /// is not starved on the box, and must not be on a loaded laptop either
    /// (nice-19 clients under load ran their rings dry: EPIPE)
    /// What client `tag`'s start waited for rtkit's burst limit (`realtime_pid`, its `.rt`
    /// log), s: the rig's own time before the client may open anything (it is gated, `go`),
    /// none of the code under test's
    #[allow(dead_code)]
    pub fn rt_waited(&self, tag: &str) -> f64 {
        rt_waited_in(&fs::read_to_string(self.dir.join(format!("{tag}.rt"))).unwrap_or_default())
    }

    /// The real-time grant of the client or stub `tag` started next held `ms` before it is asked,
    /// as rtkit's burst limit holds one in a full suite (6.7 s measured, 12-06): what the test
    /// times must not count it (a renderer's BYE timed from its own start came before the player
    /// it was meant to follow existed)
    #[allow(dead_code)]
    pub fn hold_rt(&self, tag: &str, ms: u64) {
        self.rt_hold.borrow_mut().push((tag.to_string(), ms));
    }

    /// a grant held for `tag` (`hold_rt`, or YSE_RIG_HOLD_RT="tag:ms,..." for any test, a tag
    /// ending in `*` a prefix: the forced check of a test's own timing), waited out and said in
    /// its log
    fn rt_held(&self, tag: &str, log: &Path) {
        let env: Vec<(String, u64)> = std::env::var("YSE_RIG_HOLD_RT")
            .unwrap_or_default()
            .split(',')
            .filter_map(|e| e.split_once(':').and_then(|(t, ms)| Some((t.to_string(), ms.parse().ok()?))))
            .collect();
        let matches = |t: &str| t == tag || t.strip_suffix('*').is_some_and(|p| tag.starts_with(p));
        let ms = self.rt_hold.borrow().iter().chain(env.iter()).find(|h| matches(&h.0)).map(|h| h.1);
        if let Some(ms) = ms {
            std::thread::sleep(Duration::from_millis(ms));
            if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(log) {
                use std::io::Write;
                let _ = writeln!(f, "rig: the real-time grant held {ms} ms by the test");
            }
        }
    }

    fn client_rt(&self, c: &Child, tag: &str) {
        self.client_rt_with(c, tag, &|| {})
    }

    fn client_rt_with(&self, c: &Child, tag: &str, before_go: &dyn Fn()) {
        if std::env::var_os("YSE_RIG_CLIENT_NORT").is_some() {
            before_go();
            return;
        }
        match child_of(c.id()) {
            Some(p) => {
                self.rt_held(tag, &self.dir.join(format!("{tag}.rt")));
                realtime_pid(p, 1, &self.dir.join(format!("{tag}.rt")));
            }
            None => {
                let _ = fs::write(self.dir.join(format!("{tag}.rt")), "rig: not real-time (its process never appeared under timeout)\n");
            }
        }
        before_go();
        self.go(tag);
    }

    /// A client or stub waits for this file before it opens anything
    /// (YSE_RIG_GO): it is made real-time from outside once spawned, and until
    /// then it runs at normal priority. Under a CoreELEC build (every core
    /// busy) a client that started at once stalled 111 ms after its first
    /// write, before rtkit had made it real-time: two xruns (EPIPE) the box,
    /// where Kodi's sink is never starved, does not have
    /// the core's timed-start answers (the client reads them with --start-file)
    pub fn start_file(&self) -> PathBuf {
        self.run.join("start")
    }

    fn go_file(&self, tag: &str) -> PathBuf {
        self.dir.join(format!("{tag}.go"))
    }

    fn go_env(&self, tag: &str) -> Option<(&'static str, PathBuf)> {
        let _ = fs::remove_file(self.go_file(tag));
        std::env::var_os("YSE_RIG_CLIENT_NORT").is_none().then(|| ("YSE_RIG_GO", self.go_file(tag)))
    }

    /// the real-time request answered (granted or not): the process goes on
    pub fn go(&self, tag: &str) {
        let _ = fs::write(self.go_file(tag), b"");
    }

    /// this rig as the box runs it, or None (said, and the test is skipped):
    /// without SCHED_FIFO for the holder and the core a loaded laptop measures
    /// its scheduler, not the engine's timing. With YSE_RIG_REQUIRE_RT set (CI)
    /// a rig without real time fails instead: a skipped rig tested nothing, and
    /// libtest shows no passing test's output to say so
    pub fn rt(mut self) -> Option<Rig> {
        if self.rt {
            return Some(self);
        }
        let why = format!(
            "{}: the rig's holder or core is not real-time (rtkit: {}{}); its timing is the scheduler's, not the engine's",
            self.test,
            self.read("holder.log").lines().find(|l| l.starts_with("rig:")).unwrap_or(""),
            self.read("core.log").lines().find(|l| l.starts_with("rig:")).map(|l| format!(", {l}")).unwrap_or_default()
        );
        // With YSE_RIG_REQUIRE_RT every rig without real time fails, whatever kept it from it:
        // rtkit's D-Bus call not carried (`busctl`: "Call failed: Connection timed out", or "No
        // buffer space available", a host loaded by other work) as much as rtkit's own answer
        // ("Access denied", its burst limit or its policy). Skipped there, the run passed with
        // tests that tested nothing (cap_pause, cap_grown, told_in_write, lead_sync and no_pad
        // all skipped in one green run, 12-11). The rig is kept (Drop, panicking, for its logs)
        let not_carried = why.contains("Call failed: Connection timed out") || why.contains("Call failed: No buffer space available");
        let load = if not_carried { " (rtkit's call not carried: the host's load)" } else { "" };
        assert!(std::env::var_os("YSE_RIG_REQUIRE_RT").is_none(), "YSE_RIG_REQUIRE_RT: {why}{load}");
        eprintln!("SKIPPED {why}{load}");
        self.stop();
        None
    }

    /// the stand-in renderer (test/yse_render_stub.c): Virtual Sound On while it
    /// runs; under `timeout`, killed when the guard goes
    /// The render stub, as the renderer runs on the box: its output thread at
    /// SCHED_FIFO (1, under the core's 5 and the holder's 10). At normal
    /// priority, under load, it was starved: its output ran dry, its latency
    /// stepped 10.5 ms and what the player was told before was heard that
    /// much later (render_exact, 2 of 200 runs under 8 CPU hogs). A renderer
    /// that misses its own deadlines breaks the mapping the told delay is
    /// made from; the engine can only follow it once it has moved
    pub fn stub_spawn(&self, tag: &str, args: &[&str]) -> ClientGuard {
        let c = self.stub_spawn_gated(tag, args);
        self.go(tag);
        c
    }

    /// A stand-in renderer made real-time now and held at its go file until
    /// `go(tag)`: one the test needs at a moment it chooses is not then left
    /// waiting for rtkit, whose burst limit a suite's many grants reach (a
    /// renderer meant to come back after a second came after 5.1 s: its
    /// grant waited 4.1 s)
    pub fn stub_spawn_gated(&self, tag: &str, args: &[&str]) -> ClientGuard {
        // the output it is given last; the engine's own device (`ENGINE_PCMS`) said so
        let out = args.windows(2).filter(|w| w[0] == "--out").next_back().map_or("yse_render", |w| w[1]);
        let c = Command::new("timeout")
            .arg("120")
            .arg(build_dir().join("yse-render-stub"))
            .args(["--sock", &self.render_sock, "--out", "yse_render", "--log"])
            .arg(self.writer_file(&format!("{tag}.stub")))
            .args(args)
            .args(ENGINE_PCMS.contains(&out).then_some("--out-engine"))
            .env("ALSA_CONFIG_PATH", self.alsa_path())
            .env("YSE_RIG_GO", {
                let _ = fs::remove_file(self.go_file(tag));
                self.go_file(tag)
            })
            .stdout(Stdio::null())
            .stderr(self.writer_log(&format!("{tag}.stub.stderr")))
            .spawn()
            .unwrap();
        // the stub is timeout's child: its pid once timeout has forked it
        if let Some(p) = child_of(c.id()) {
            self.rt_held(tag, &self.dir.join(format!("{tag}.stub.stderr")));
            realtime_pid(p, 1, &self.dir.join(format!("{tag}.stub.stderr")));
        }
        ClientGuard(Some(c))
    }

    pub fn client_log(&self, tag: &str) -> ClientLog {
        ClientLog::parse(&self.read(&format!("{tag}.client")))
    }

    /// every instance every fake played, in start order (stop the rig first:
    /// the fakes' sinks are complete once their PCMs are closed)
    pub fn output(&self) -> Vec<Instance> {
        assert!(self.holder.is_none(), "stop the rig before reading what it played");
        let mut v = Vec::new();
        for f in &self.fakes {
            v.extend(Instance::load(&self.run, f));
        }
        v.retain(|i| i.t_start > 0);
        v.sort_by_key(|i| i.t_start);
        v
    }

    pub fn stop(&mut self) {
        self.reap_core();
        if let Some(mut h) = self.holder.take() {
            unsafe { libc::kill(h.id() as i32, libc::SIGTERM) };
            let t0 = Instant::now();
            while t0.elapsed() < Duration::from_secs(2) {
                if let Ok(Some(_)) = h.try_wait() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = h.kill();
            let _ = h.wait();
        }
    }
}

/// SCHED_FIFO as on the box (holder 10, core 5), through rtkit: off the box
/// a process without it is descheduled for up to 15 ms, which no pipeline the
/// box would run survives. rtkit wants RLIMIT_RTTIME set on the process first.
/// The outcome goes into the process's log.
fn realtime(c: &Child, prio: u32, log: &Path) -> bool {
    // the window before rtkit answers, made longer (the reproduction of a
    // pre-real-time tick: YSE_RIG_RT_DELAY_MS, with YSE_RIG_UNGATED)
    if let Some(ms) = std::env::var("YSE_RIG_RT_DELAY_MS").ok().and_then(|v| v.parse::<u64>().ok()) {
        std::thread::sleep(Duration::from_millis(ms));
    }
    realtime_pid(c.id(), prio, log)
}

/// the holder and the core wait for their real-time grant before they start
/// (YSE_RIG_GO); YSE_RIG_UNGATED starts them at once, as before the gate
fn rig_gated() -> bool {
    std::env::var_os("YSE_RIG_UNGATED").is_none()
}

/// SCHED_FIFO `prio` for a process's main thread through rtkit, as the box's
/// services run (the holder 10, the core 5, the player and the renderer 1):
/// a loaded laptop then measures the code, not its scheduler. Checked with
/// sched_getscheduler (rtkit grants SCHED_RR, real-time as the box's FIFO,
/// with SCHED_RESET_ON_FORK). rtkit denies a user
/// more than 25 requests in 20 s (its burst limit, "Access denied"), and it can
/// drop a call when it restarts under load: a suite of rigs meets both, so a
/// failed request is tried again for up to a whole burst
pub fn realtime_pid(pid: u32, prio: u32, log: &Path) -> bool {
    let p = pid.to_string();
    let mut last = String::new();
    let mut ok = false;
    let t0 = Instant::now();
    for attempt in 0.. {
        if attempt > 0 {
            // rtkit absent: no wait helps; denied (its burst limit) or gone
            // mid-call (it restarts): waited out
            // a process that is gone (a stub that ends at once) is not waited
            // for: the request can only fail
            if t0.elapsed() > Duration::from_secs(22) || last.contains("was not provided") || last.contains("ServiceUnknown") || !Path::new(&format!("/proc/{pid}")).exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        let lim = Command::new("prlimit").args(["--pid", &p, "--rttime=200000:200000"]).output();
        let rt = Command::new("busctl")
            .args([
                "--system",
                "call",
                "org.freedesktop.RealtimeKit1",
                "/org/freedesktop/RealtimeKit1",
                "org.freedesktop.RealtimeKit1",
                "MakeThreadRealtimeWithPID",
                "ttu",
                &p,
                &p,
                &prio.to_string(),
            ])
            .output();
        let policy = unsafe { libc::sched_getscheduler(pid as i32) } & !libc::SCHED_RESET_ON_FORK;
        ok = lim.as_ref().is_ok_and(|o| o.status.success()) && rt.as_ref().is_ok_and(|o| o.status.success()) && (policy == libc::SCHED_FIFO || policy == libc::SCHED_RR);
        if ok {
            break;
        }
        last = format!("{:?} {:?} policy {policy}", lim.map(|o| String::from_utf8_lossy(&o.stderr).into_owned()), rt.map(|o| String::from_utf8_lossy(&o.stderr).into_owned()));
    }
    let waited = t0.elapsed().as_secs_f64();
    let what = if ok {
        format!("rig: real-time {prio} through rtkit{}\n", if waited > 0.4 { format!(" (rtkit's burst limit waited out: {waited:.1} s)") } else { String::new() })
    } else {
        format!("rig: not real-time ({last})\n")
    };
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(log) {
        use std::io::Write;
        let _ = f.write_all(what.as_bytes());
    }
    ok
}

/// The seconds a `.rt` log says were waited for rtkit's burst limit, all its requests'.
#[allow(dead_code)]
pub fn rt_waited_in(log: &str) -> f64 {
    log.lines().filter_map(|l| l.split_once("waited out: ")).filter_map(|(_, r)| r.trim_end_matches([')', ' ', '\n']).trim_end_matches('s').trim().parse::<f64>().ok()).sum()
}

/// where the rigs live: CARGO_TARGET_TMPDIR, or in memory (/dev/shm) with
/// YSE_RIG_SHM set, where nothing a rig process writes waits on a disk.
/// Failed rigs are kept here (`<test>.failed-<time>`)
pub fn rig_base() -> PathBuf {
    if std::env::var_os("YSE_RIG_SHM").is_some() {
        let d = Path::new("/dev/shm").join(format!("yse-rig-{}", unsafe { libc::getuid() }));
        if fs::create_dir_all(&d).is_ok() {
            return d;
        }
    }
    Path::new(env!("CARGO_TARGET_TMPDIR")).join("yse")
}

/// this test process's rigs: `run-<pid>` under rig_base. The base is one
/// per user (or per target dir), and two test processes running the same
/// test there at once (two checkouts, two sessions) cleared and wrote one
/// directory, each reading the other's fakes
pub fn rig_root() -> PathBuf {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(|| {
        let d = rig_base().join(format!("run-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        d
    })
    .clone()
}

/// a test's rig directory in this process's run. A test's last passing
/// rig stays until the next run of that test, from any process: the copies
/// in the runs of processes that have exited go then (and a run left empty)
fn rig_dir(test: &str) -> PathBuf {
    let root = rig_root();
    if let Ok(rd) = fs::read_dir(rig_base()) {
        for e in rd.flatten() {
            let name = e.file_name();
            let Some(pid) = name.to_str().and_then(|n| n.strip_prefix("run-")).and_then(|p| p.parse::<u32>().ok()) else { continue };
            if pid != std::process::id() && !Path::new("/proc").join(pid.to_string()).exists() {
                let _ = fs::remove_dir_all(e.path().join(test));
                let _ = fs::remove_dir(e.path()); // only when empty
            }
        }
    }
    let dir = root.join(test);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Where the box's /run/yse files go in a rig: the page, the timed start's
/// answer and the renderer's file. On the box /run is tmpfs. The core writes
/// the answer on its real-time tick (open, write, rename over the last one)
/// and the renderer's file through a shared mapping; on the disk the rig
/// lives on (ext4) the rename waits for the new file's blocks to be allocated
/// and its write-back started (auto_da_alloc) behind whatever else the
/// machine writes: measured up to 73 ms here, 6 renames in 300 over 18 ms
/// with other builds writing. A core blocked that long misses its beat: the
/// holder's bound with the stand-in renderer's 1920-frame ring is 18 ms, and
/// it killed the core at a timed start's release (the answer never written,
/// the content after the player's own restart never heard). On tmpfs the
/// same rename took 0.045 ms at most. So the rig keeps them on tmpfs, as the
/// box does: /dev/shm, one directory per test process and test, gone with
/// the rig (copied into it when a failed rig is kept)
pub fn run_dir(test: &str) -> PathBuf {
    let base = Path::new("/dev/shm").join(format!("yse-run-{}", unsafe { libc::getuid() }));
    if let Ok(rd) = fs::read_dir(&base) {
        for e in rd.flatten() {
            let name = e.file_name();
            let Some(pid) = name.to_str().and_then(|n| n.strip_prefix("run-")).and_then(|p| p.parse::<u32>().ok()) else { continue };
            if pid != std::process::id() && !Path::new("/proc").join(pid.to_string()).exists() {
                let _ = fs::remove_dir_all(e.path());
            }
        }
    }
    let dir = base.join(format!("run-{}", std::process::id())).join(test);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("the rig's /run/yse at {}: {e}", dir.display()));
    dir
}

/// the file system a path is on is tmpfs (statfs)
#[allow(dead_code)]
pub fn on_tmpfs(p: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    unsafe { libc::statfs(c.as_ptr(), &mut st) == 0 && st.f_type as i64 == libc::TMPFS_MAGIC as i64 }
}

/// the newest run's rig of a test (an analyser re-reading the last run)
pub fn last_rig(test: &str) -> PathBuf {
    let base = rig_base();
    fs::read_dir(&base)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_str().is_some_and(|n| n.starts_with("run-")))
        .map(|e| e.path().join(test))
        .filter(|d| d.is_dir())
        .max_by_key(|d| fs::metadata(d).and_then(|m| m.modified()).ok())
        .unwrap_or_else(|| base.join(test))
}

/// the writer's polls and the core's wakeups traced (YSE_RIG_TRACE)
pub fn trace_on() -> bool {
    std::env::var_os("YSE_RIG_TRACE").is_some()
}

/// the program `timeout` started: its pid once it has forked it
fn child_of(pid: u32) -> Option<u32> {
    let kids = format!("/proc/{pid}/task/{pid}/children");
    let t0 = Instant::now();
    loop {
        if let Some(p) = fs::read_to_string(&kids).ok().and_then(|s| s.split_whitespace().next().and_then(|x| x.parse::<u32>().ok())) {
            return Some(p);
        }
        // under a CoreELEC build `timeout` took more than 500 ms to fork the
        // client, which then ran without real-time (an xrun): it waits at
        // its go file meanwhile, so this can wait long
        if t0.elapsed() > Duration::from_secs(10) {
            return None;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// a rig process goes with the test that started it (SIGKILL at its exit,
/// a panic or a killed test run included): none is ever left running
pub trait DieWithParent {
    fn die_with_parent(&mut self) -> &mut Self;
}

impl DieWithParent for Command {
    fn die_with_parent(&mut self) -> &mut Self {
        use std::os::unix::process::CommandExt;
        unsafe {
            self.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                Ok(())
            })
        }
    }
}

/// the longest any client may run (every test client is far shorter)
pub const CLIENT_LIMIT_S: u32 = 120;

/// the client binary under `timeout`: TERM at the limit, KILL 5 s later
fn client_command() -> Command {
    let mut c = Command::new("timeout");
    c.args(["--kill-after=5", &CLIENT_LIMIT_S.to_string()]).arg(build_dir().join("yse-kodi-client"));
    c.die_with_parent();
    c
}

/// A spawned client: `timeout` is the child, so a SIGKILL would orphan the
/// client under it; kill() sends TERM (which timeout passes on) and waits,
/// and so does the drop.
pub struct ClientGuard(Option<Child>);

impl ClientGuard {
    pub fn kill(&mut self) -> std::io::Result<()> {
        if let Some(c) = self.0.as_mut() {
            unsafe { libc::kill(c.id() as i32, libc::SIGTERM) };
            let t0 = Instant::now();
            while t0.elapsed() < Duration::from_secs(8) {
                if c.try_wait()?.is_some() {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            c.kill()?;
        }
        Ok(())
    }
}

impl std::ops::Deref for ClientGuard {
    type Target = Child;
    fn deref(&self) -> &Child {
        self.0.as_ref().unwrap()
    }
}

impl std::ops::DerefMut for ClientGuard {
    fn deref_mut(&mut self) -> &mut Child {
        self.0.as_mut().unwrap()
    }
}

impl Drop for ClientGuard {
    fn drop(&mut self) {
        if let Some(c) = self.0.as_mut()
            && c.try_wait().ok().flatten().is_none()
        {
            let _ = self.kill();
            let _ = self.0.as_mut().unwrap().wait();
        }
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.stop();
        // the /run/yse files go with the rig: all of them into one that is kept (failed, or
        // YSE_RIG_KEEP); the writers' files (`writer_file`) always, the rig's directory
        // reading them through its links until the next run. A passing rig's other files
        // (what the fakes played: megabytes a test) are not copied onto the disk, whose
        // writes the rig keeps them off (`new_with_holder_env`)
        // a failed test keeps its rig (logs, client log, what the fakes
        // played) beside the next run's, which starts by clearing its own:
        // a failure is never lost to a re-run
        // YSE_RIG_KEEP: a passing one too (`.kept-<time>`), its traces read after
        let keep = std::env::var_os("YSE_RIG_KEEP").is_some();
        if let Ok(rd) = fs::read_dir(&self.run) {
            for e in rd.flatten() {
                let to = self.dir.join(e.file_name());
                let linked = fs::symlink_metadata(&to).is_ok_and(|m| m.file_type().is_symlink());
                if linked || keep || std::thread::panicking() {
                    // a link removed first: a copy through it truncates its source
                    let _ = fs::remove_file(&to);
                    let _ = fs::copy(e.path(), &to);
                }
            }
        }
        let _ = fs::remove_dir_all(&self.run);
        if std::thread::panicking() || keep {
            let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
            let kept = rig_base().join(format!("{}.{}-{t}", self.test, if std::thread::panicking() { "failed" } else { "kept" }));
            let _ = fs::rename(&self.dir, &kept);
            eprintln!("rig kept: {}", kept.display());
        }
    }
}

/// what one fake instance (one prepare + start) played
pub struct Instance {
    pub fake: String,
    pub inst: u32,
    pub rate: u32,
    pub ch: u32,
    pub fb: usize,
    pub ppm: f64,
    pub fifo: u32,
    /// when the backend prepared it (raw ns): the open, before its first write
    pub t_open: u64,
    pub t_start: u64,
    pub frames: u64,
    pub underrun: u64,
    /// (first frame, frames) where the fake played silence fill
    pub under: Vec<(u64, u64)>,
    /// (frame, ns) each snd_pcm_pause stood at: the frames from it that much later
    pub pauses: Vec<(u64, u64)>,
    pub path: PathBuf,
}

impl Instance {
    pub fn load(dir: &Path, fake: &str) -> Vec<Instance> {
        let meta = fs::read_to_string(dir.join(format!("{fake}.meta"))).unwrap_or_default();
        let mut by: HashMap<u32, Instance> = HashMap::new();
        for line in meta.lines() {
            let w: Vec<&str> = line.split_whitespace().collect();
            match w.first() {
                Some(&"open") => {
                    let n: u32 = w[1].parse().unwrap();
                    by.insert(
                        n,
                        Instance {
                            fake: fake.into(),
                            inst: n,
                            rate: w[3].parse().unwrap(),
                            ch: w[5].parse().unwrap(),
                            fb: w[7].parse().unwrap(),
                            ppm: w[9].parse().unwrap(),
                            fifo: w[11].parse().unwrap(),
                            t_open: w.get(13).and_then(|x| x.parse().ok()).unwrap_or(0),
                            t_start: 0,
                            frames: 0,
                            underrun: 0,
                            under: Vec::new(),
                            pauses: Vec::new(),
                            path: dir.join(format!("{fake}.{n}.raw")),
                        },
                    );
                }
                Some(&"start") => {
                    if let Some(i) = by.get_mut(&w[1].parse().unwrap()) {
                        i.t_start = w[2].parse().unwrap();
                    }
                }
                Some(&"under") => {
                    if let Some(i) = by.get_mut(&w[1].parse().unwrap()) {
                        i.under.push((w[2].parse().unwrap(), w[3].parse().unwrap()));
                    }
                }
                Some(&"pause") => {
                    if let Some(i) = by.get_mut(&w[1].parse().unwrap()) {
                        let (k, t): (u64, u64) = (w[2].parse().unwrap(), w[3].parse().unwrap());
                        i.pauses.push((k, t));
                    }
                }
                Some(&"resume") => {
                    if let Some(i) = by.get_mut(&w[1].parse().unwrap())
                        && let Some(p) = i.pauses.last_mut()
                    {
                        // the pause's length, in place of its instant
                        p.1 = w[2].parse::<u64>().unwrap().saturating_sub(p.1);
                    }
                }
                // the fake's own defect: what it played is not in its file (pcm_yfake.c)
                Some(&"lost") => panic!(
                    "{fake} instance {}: {} frames written over in the fake's buffer before its sink took them (its thread more than the buffer behind the DMA): the reference is void, a rig defect, not the engine's",
                    w[1],
                    w[2]
                ),
                Some(&"stop") => {
                    if let Some(i) = by.get_mut(&w[1].parse().unwrap()) {
                        i.frames = w[3].parse().unwrap();
                        i.underrun = w[5].parse().unwrap();
                    }
                }
                _ => {}
            }
        }
        let mut v: Vec<Instance> = by.into_values().collect();
        v.sort_by_key(|i| i.inst);
        v
    }

    pub fn data(&self) -> Vec<u8> {
        fs::read(&self.path).unwrap_or_default()
    }

    /// frames per second of this instance's clock
    pub fn real_rate(&self) -> f64 {
        self.rate as f64 * (1.0 + self.ppm * 1e-6)
    }

    /// when frame k reached the driver point (CLOCK_MONOTONIC_RAW)
    pub fn time_of(&self, k: u64) -> f64 {
        let stood: u64 = self.pauses.iter().filter(|p| p.0 <= k).map(|p| p.1).sum();
        self.t_start as f64 + stood as f64 + k as f64 * 1e9 / self.real_rate()
    }
}

/// the Kodi-pattern client's log
#[derive(Default, Debug)]
pub struct ClientLog {
    pub samples: Vec<DelaySample>,
    pub events: Vec<(String, f64, u64, u64, u32)>, // (what, arg, t, written, seg)
    pub opens: Vec<(u32, u32, usize, u64, u64)>,   // (rate, ch, fb, period, buffer)
    pub drain_ms: f64,
    /// each snd_pcm_drain alone, in order: (the delay told just before it,
    /// frames written in its generation, ms it took)
    pub drains: Vec<(i64, u64, f64)>,
    /// (time, frames written) of each write that returned an error
    pub xruns: Vec<(u64, u64)>,
    pub negative: u64,
    pub write_errors: u64,
    pub end_t: u64,
    /// when the first write returned (the client starts right after it)
    pub first_write: Option<u64>,
}

#[derive(Clone, Copy, Debug)]
pub struct DelaySample {
    pub t1: u64,
    pub t2: u64,
    pub seg: u32,
    pub written: u64,
    pub delay: i64,
    /// snd_pcm_avail after it (the client's --log-avail)
    pub avail: Option<i64>,
    pub open: usize, // index into opens
}

impl ClientLog {
    pub fn parse(s: &str) -> ClientLog {
        let mut c = ClientLog::default();
        for line in s.lines() {
            let w: Vec<&str> = line.split_whitespace().collect();
            if w.first() == Some(&"d") {
                c.samples.push(DelaySample {
                    t1: w[1].parse().unwrap(),
                    t2: w[2].parse().unwrap(),
                    seg: w[3].parse().unwrap(),
                    written: w[4].parse().unwrap(),
                    delay: w[5].parse().unwrap(),
                    avail: w.get(6).and_then(|x| x.parse().ok()),
                    open: c.opens.len().saturating_sub(1),
                });
            } else if w.len() >= 2 && w[0] == "#" {
                match w[1] {
                    "open" => c.opens.push((w[3].parse().unwrap(), w[5].parse().unwrap(), w[7].parse().unwrap(), w[9].parse().unwrap(), w[11].parse().unwrap())),
                    "event" => c.events.push((w[2].into(), w[3].parse().unwrap(), w[5].parse().unwrap(), w[7].parse().unwrap(), w[9].parse().unwrap())),
                    "drain_ms" => {
                        c.drain_ms = w[2].parse().unwrap();
                        c.negative = w[4].parse().unwrap();
                        c.write_errors = w[6].parse().unwrap();
                    }
                    "drain" if w.get(2) == Some(&"told") => c.drains.push((w[3].parse().unwrap(), w[5].parse().unwrap(), w[7].parse().unwrap())),
                    "end" => c.end_t = w[7].parse().unwrap(),
                    "first_write" => c.first_write = Some(w[2].parse().unwrap()),
                    "xrun" => c.xruns.push((w[4].parse().unwrap(), w[6].parse().unwrap())),
                    _ => {}
                }
            }
        }
        c
    }
}

/// the PCM content index the client writes: (seg, index) or None (silence, pad). Channel 1
/// (a frame with room for it) carries the tag's complement, or the client's ramp (`--ramp`:
/// [`ramp_of`]); a frame read between two (the HDMI copy's speed) is neither, to the bit
pub fn content(frame: &[u8]) -> Option<(u32, u32)> {
    let v = u32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]);
    if v & 0x8000_0000 == 0 {
        return None;
    }
    if frame.len() >= 8 {
        let w = u32::from_le_bytes([frame[4], frame[5], frame[6], frame[7]]);
        if w != !v && w as i32 != ramp_of(v & 0xff_ffff) {
            return None;
        }
    }
    Some(((v >> 24) & 0x7f, v & 0xff_ffff))
}

/// The ramp's period, frames (`--ramp`, test/yse_kodi_client.c RAMP_PERIOD)
pub const RAMP_PERIOD: u32 = 4096;
/// The ramp's step, a frame (test/yse_kodi_client.c RAMP_STEP)
pub const RAMP_STEP: i32 = 256;

/// The client's ramp for content index `idx` (`--ramp`, S32 with 2 channels or more, on channel
/// 1 in place of the tag's complement): the index's place in its period of `RAMP_PERIOD` frames,
/// `RAMP_STEP` a frame, centred on 0. A stream read between its frames (the HDMI copy's sinc)
/// reads a ramp as the place it read at, where the tag, its 32 bits read as one sample near full
/// scale, comes out anywhere in the index (the sinc's gain at 0 Hz is 1 to 5.8e-6 a row, which
/// at full scale is some 12 000 of the tag's steps, its segment bits included:
/// `a_ramp_read_between_its_frames_says_where` measures both). Small, the ramp keeps that to a
/// small part of a frame, and its step keeps the output's own rounding (half a step) as small
pub fn ramp_of(idx: u32) -> i32 {
    (idx % RAMP_PERIOD) as i32 * RAMP_STEP - (RAMP_PERIOD as i32 / 2) * RAMP_STEP
}

/// How far from the ramp's wrap a frame read between two is read as a place: the sinc reads
/// `HALF` frames each side (resample.rs), so within them of the wrap it reads across it
pub const RAMP_EDGE: f64 = yse_core::resample::HALF as f64 + 1.0;

/// The most a place read off a ramp is off where it was read, frames: 0.0135 measured at the
/// copy's speeds (`a_ramp_read_between_its_frames_says_where`), the sinc's gain at 0 Hz times the
/// ramp's half period its most
pub const RAMP_READ_OFF: f64 = 0.05;

/// What one frame played is, before the frames around it are read (`places`)
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Read {
    /// a frame of the content as written (seg, index): its tag's complement in channel 1 (no
    /// `--ramp`), or its ramp (`ramp_form`)
    Written(u32, u32, bool),
    /// a frame read between two, its ramp's phase in its period (frames), and the place its tag
    /// names where the tag agrees with the ramp to within a frame (seg, place): a frame read
    /// linearly between two (the stand-in renderer's resampler) reads its tag as the nearer
    /// frame's, so it names its own period; under the HDMI copy's sinc the tag is thousands of
    /// frames off (`ramp_of`) and names none
    Ramp(f64, Option<(u32, f64)>),
    /// silence to the bit (pads, a placement's silence)
    Silence,
    /// anything else (a fade, a frame read across the ramp's wrap, no content)
    Other,
}

pub fn read_of(frame: &[u8]) -> Read {
    if let Some((s, i)) = content(frame) {
        let ramp_form = frame.len() >= 8 && u32::from_le_bytes([frame[4], frame[5], frame[6], frame[7]]) != !u32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]);
        return Read::Written(s, i, ramp_form);
    }
    if frame.iter().all(|&b| b == 0) {
        return Read::Silence;
    }
    if frame.len() < 8 || u32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]) & 0x8000_0000 == 0 {
        return Read::Other;
    }
    let r = i32::from_le_bytes([frame[4], frame[5], frame[6], frame[7]]);
    let period = RAMP_PERIOD as f64;
    let f = (r as f64 + period / 2.0 * RAMP_STEP as f64) / RAMP_STEP as f64;
    if !(RAMP_EDGE..=period - RAMP_EDGE).contains(&f) {
        return Read::Other;
    }
    let v = u32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]);
    let (s, i) = ((v >> 24) & 0x7f, v & 0xff_ffff);
    let mut d = f - (i % RAMP_PERIOD) as f64;
    d -= (d / period).round() * period;
    Read::Ramp(f, (d.abs() < 1.0).then_some((s, i as f64 + d)))
}

/// A ramp phase `f` read `since` frames after the place `at`: the place, where the frames
/// since moved it by one each to the speed's most (`resample::MOST`)
fn on_track(at: f64, since: u64, f: f64) -> Option<f64> {
    let period = RAMP_PERIOD as f64;
    let guess = at + since as f64;
    let mut d = f - guess.rem_euclid(period);
    d -= (d / period).round() * period;
    (d.abs() <= since as f64 * yse_core::resample::MOST + RAMP_READ_OFF).then_some(guess + d)
}

/// Where the frames a device played one after another were read (`reads`, in order): each
/// (seg, place, as written) or None. A frame as written is its index; a ramp frame read between
/// two (`--ramp`, the HDMI copy's speed) is the place its ramp says, in the period of the place
/// read before it (a tag read between two cannot name the period: `ramp_of`). Each frame played
/// moves the place by one to the speed's most, silence by none.
///
/// A frame read between two can pass for one as written: its tag is anywhere, and where the
/// sinc reads across the ramp's wrap its ramp is anything, now and then the very ramp of that
/// tag (one in some 125 000 frames of a stall's catch-up). So a ramp frame as written that
/// is not where the place read before says counts only if the frames after it are read on
/// from it (a placement: the copy's first frame is one as written, the next ones on from it);
/// one the frames after it do not follow is no place
pub fn places(reads: &[Read]) -> Vec<Option<(u32, f64, bool)>> {
    let next_follows = |k: usize, s: u32, i: f64| {
        let mut since = 0u64;
        for r in &reads[k + 1..] {
            match *r {
                Read::Silence => {}
                Read::Other => since += 1,
                Read::Ramp(f, _) => return on_track(i, since + 1, f).is_some(),
                Read::Written(s2, i2, _) => return s2 == s && (i2 as f64 - (i + (since + 1) as f64)).abs() <= (since + 1) as f64 * yse_core::resample::MOST + RAMP_READ_OFF,
            }
        }
        false
    };
    let mut out = vec![None; reads.len()];
    let mut track: Option<(u32, f64, u64)> = None;
    for (k, r) in reads.iter().enumerate() {
        if *r == Read::Silence {
            continue;
        }
        if let Some(t) = track.as_mut() {
            t.2 += 1;
        }
        match *r {
            Read::Ramp(f, named) => {
                if let Some(t) = track.as_mut()
                    && let Some(x) = on_track(t.1, t.2, f)
                {
                    *t = (t.0, x, 0);
                    out[k] = Some((t.0, x, false));
                } else if let Some((s, x)) = named
                    && next_follows(k, s, x)
                {
                    // (a frame that names its place where the track does not reach: after a
                    // gap, a cut, a hold, as a frame as written would)
                    track = Some((s, x, 0));
                    out[k] = Some((s, x, false));
                }
            }
            Read::Written(s, i, ramp_form) => {
                let agrees = track.is_some_and(|t| t.0 == s && ((i as f64) - (t.1 + t.2 as f64)).abs() <= t.2 as f64 * yse_core::resample::MOST + RAMP_READ_OFF);
                if !ramp_form || agrees || next_follows(k, s, i as f64) {
                    track = Some((s, i as f64, 0));
                    out[k] = Some((s, i as f64, true));
                }
            }
            _ => {}
        }
    }
    out
}

/// The output as one sequence of written frames across instances (route
/// changes and reopens), with where each content frame landed. Silence
/// fill (nothing written) is not a frame of the sequence: it is gap time,
/// like the time between two instances.
pub struct Played {
    /// (time of the piece's first frame, global index of it, frames, real rate)
    pub inst: Vec<(f64, u64, u64, f64)>,
    /// runs (seg, idx_start, global_start, len) of consecutive content, a frame read between
    /// two as the content frame nearest its place
    pub runs: Vec<(u32, u32, u64, u64)>,
    /// runs of places (seg, first place, last place, first global, last global): frame after
    /// frame, each moving the place by one to the speed's most (`resample::MOST`), a frame as
    /// written or read between two (a renderer's resampler, the HDMI copy's speed) alike
    pub place_runs: Vec<(u32, f64, f64, u64, u64)>,
    pub underrun: u64,
    /// silence fill before an instance's last client frame (an underrun
    /// inside the stream; after its last frame it is the stream's end)
    pub inner_underrun: u64,
    /// frames written to a backend that were not the client's (holder or core
    /// pads), before the last client frame (the carrier after a close is not counted)
    pub pad_frames: u64,
    /// (global start, frames) of every run of written frames that are not the client's
    pub pad_runs: Vec<(u64, u64)>,
    /// every frame read as a place of the content ([`position`]): (global, seg, place)
    pub pos: Vec<(u64, u32, f64)>,
    /// (global start, frames) of every run of written frames that are silence to the bit (the
    /// holder's pads, a placement's silence): not frames read between two of the content
    pub zero_runs: Vec<(u64, u64)>,
    pub total: u64,
}

impl Played {
    pub fn new(out: &[Instance]) -> Played {
        let mut p = Played { inst: Vec::new(), runs: Vec::new(), place_runs: Vec::new(), underrun: 0, inner_underrun: 0, pad_frames: 0, pad_runs: Vec::new(), pos: Vec::new(), zero_runs: Vec::new(), total: 0 };
        let mut cum = 0u64;
        let mut pads = 0u64;
        let mut reads: Vec<(u64, Read)> = Vec::new();
        for i in out {
            let d = i.data();
            let n = (d.len() / i.fb) as u64;
            p.underrun += i.underrun;
            // the written pieces between silence-fill runs
            let mut pieces = Vec::new();
            let mut at = 0u64;
            for &(s, l) in &i.under {
                if s > at {
                    pieces.push((at, s - at));
                }
                at = s + l;
            }
            if n > at {
                pieces.push((at, n - at));
            }
            // and at each pause (snd_pcm_pause): the frames from it that much later
            for &(kp, _) in &i.pauses {
                if let Some(j) = pieces.iter().position(|&(a, l)| kp > a && kp < a + l) {
                    let (a, l) = pieces[j];
                    pieces[j] = (a, kp - a);
                    pieces.insert(j + 1, (kp, a + l - kp));
                }
            }
            // the instance's last client frame
            let mut last_content = 0u64;
            for k in (0..n).rev() {
                if content(&d[k as usize * i.fb..(k as usize + 1) * i.fb]).is_some() {
                    last_content = k;
                    break;
                }
            }
            // silence inside a stream: with that stream's content on both
            // sides. A backend that carries one stream after another (kept as
            // a carrier) has silence between them: that is gap time, as
            // after a backend's last frame
            let seg_at = |k: u64| content(&d[k as usize * i.fb..(k as usize + 1) * i.fb]).map(|c| c.0);
            let before = |k: u64| (0..k).rev().find_map(&seg_at);
            let after = |k: u64| (k..n).find_map(&seg_at);
            p.inner_underrun += i
                .under
                .iter()
                .filter(|u| u.0 < last_content && before(u.0).is_some_and(|b| after(u.0 + u.1) == Some(b)))
                .map(|u| u.1)
                .sum::<u64>();
            for (k0, len) in pieces {
                p.inst.push((i.time_of(k0), cum, len, i.real_rate()));
                for k in k0..k0 + len {
                    let f = &d[k as usize * i.fb..(k as usize + 1) * i.fb];
                    let c = content(f);
                    let g = cum + (k - k0);
                    let r = read_of(f);
                    if r == Read::Silence {
                        match p.zero_runs.last_mut() {
                            Some(z) if z.0 + z.1 == g => z.1 += 1,
                            _ => p.zero_runs.push((g, 1)),
                        }
                    }
                    reads.push((g, r));
                    if c.is_none() {
                        pads += 1;
                        match p.pad_runs.last_mut() {
                            Some(r) if r.0 + r.1 == g => r.1 += 1,
                            _ => p.pad_runs.push((g, 1)),
                        }
                    } else {
                        p.pad_frames = pads;
                    }
                }
                cum += len;
            }
        }
        // the content's places, read over the whole sequence: its frames as written (`runs`),
        // and every place read (`pos`)
        let at = places(&reads.iter().map(|x| x.1).collect::<Vec<_>>());
        let zero_runs = p.zero_runs.clone();
        let zeros = |a: u64, b: u64| zero_runs.iter().map(|&(s, l)| (s + l).min(b).saturating_sub(s.max(a))).sum::<u64>();
        for (&(g, _), place) in reads.iter().zip(at) {
            let Some((seg, x, _)) = place else { continue };
            p.pos.push((g, seg, x));
            // (frames between two places not read as one, a frame read across the ramp's wrap,
            // were read at the speed: the run goes on over them; silence to the bit is no frame
            // read, as in `content_steps`)
            match p.place_runs.last_mut() {
                Some(r) if r.0 == seg && g > r.4 && {
                    let read = (g - r.4 - zeros(r.4 + 1, g)) as f64;
                    (x - (r.2 + read)).abs() <= read * yse_core::resample::MOST + RAMP_READ_OFF
                } => (r.2, r.4) = (x, g),
                _ => p.place_runs.push((seg, x, x, g, g)),
            }
            // (a frame read between two, by a renderer's resampler or the HDMI copy's speed,
            // counts as the content frame nearest its place: frame for frame in its run while
            // the place moves by one, a run of its own where the speed has moved it a whole
            // frame; `place_runs` and `content_holes` judge what was left out or said twice)
            let idx = x.round() as u32;
            match p.runs.last_mut() {
                Some(r) if r.0 == seg && r.1 + r.3 as u32 == idx && r.2 + r.3 == g => r.3 += 1,
                _ => p.runs.push((seg, idx, g, 1)),
            }
        }
        p.total = cum;
        p
    }

    /// the global frame at the driver point at t (fractional; held in a gap)
    pub fn driver_at(&self, t: f64) -> f64 {
        let mut g = 0.0;
        for &(t0, cum, n, r) in &self.inst {
            if t < t0 {
                return g; // in a gap the driver point holds after the last written frame
            }
            let k = ((t - t0) * r / 1e9).min(n as f64);
            g = cum as f64 + k;
        }
        g
    }

    /// where content (seg, idx) played, globally: the first such frame
    /// playing at or after `after` (segments repeat across client runs)
    pub fn global_of_after(&self, seg: u32, idx: u32, after: f64) -> Option<u64> {
        self.runs
            .iter()
            .filter(|r| r.0 == seg && idx >= r.1 && idx < r.1 + r.3 as u32)
            .map(|r| r.2 + (idx - r.1) as u64)
            .find(|&g| self.time_of(g).is_some_and(|t| t >= after))
    }

    /// Between each two runs of places of one content (`place_runs`): the content's frames more
    /// than the frames read between them (positive: left out, negative: said again). Silence to
    /// the bit is no frame read ([`Played::zero_runs`]); any other frame not read as a place was
    /// read at the speed: a frame read between the content and silence (a resampler's at the
    /// edge of a hold) is that content's, partly heard
    pub fn run_steps(&self) -> Vec<f64> {
        let zeros = |a: u64, b: u64| self.zero_runs.iter().map(|&(s, l)| (s + l).min(b).saturating_sub(s.max(a))).sum::<u64>();
        let mut v = Vec::new();
        for w in self.place_runs.windows(2) {
            let (a, b) = (w[0], w[1]);
            if a.0 != b.0 {
                continue;
            }
            let read = (b.3 - a.4 - zeros(a.4 + 1, b.3)) as f64;
            let off = (b.1 - a.2) - read;
            if off.abs() > read * yse_core::resample::MOST + RAMP_READ_OFF {
                v.push(off);
            }
        }
        v
    }

    /// where the content went back (said again), by how many frames each time (`run_steps`)
    pub fn back(&self) -> Vec<u64> {
        self.run_steps().into_iter().filter(|&o| o < 0.0).map(|o| (-o).round() as u64).collect()
    }

    pub fn global_of(&self, seg: u32, idx: u32) -> Option<u64> {
        self.global_of_after(seg, idx, f64::MIN)
    }

    /// When content (seg, idx) played, the first time at or after `after`: between the two
    /// frames read on either side of its place, next to each other in one instance and one frame
    /// of content apart to the speed's most (`resample::MOST`): a frame as written is heard at
    /// its own frame, one read between two (a renderer's resampler, the HDMI copy's speed:
    /// `--ramp`, [`position`]) where its place fell. Found by the frame nearest it
    /// ([`global_of_after`]), else looked for among every place read
    pub fn time_of_content(&self, seg: u32, idx: u32, after: f64) -> Option<f64> {
        let x = idx as f64;
        let between = |w: &[(u64, u32, f64)]| {
            let ((g0, s0, p0), (g1, s1, p1)) = (w[0], w[1]);
            if s0 != seg || s1 != seg || g1 != g0 + 1 || x < p0 || x >= p1 || (p1 - p0 - 1.0).abs() > yse_core::resample::MOST {
                return None;
            }
            let i = self.inst.iter().find(|i| g0 >= i.1 && g1 < i.1 + i.2)?;
            let t = i.0 + ((g0 - i.1) as f64 + (x - p0) / (p1 - p0)) * 1e9 / i.3;
            (t >= after).then_some(t)
        };
        if let Some(g) = self.global_of_after(seg, idx, after) {
            let k = self.pos.partition_point(|e| e.0 < g);
            let near = &self.pos[k.saturating_sub(2)..(k + 2).min(self.pos.len())];
            return near.windows(2).find_map(between).or_else(|| self.time_of(g));
        }
        self.pos.windows(2).find_map(between)
    }

    /// Where content (seg, idx) was read, as a global frame and its fraction: between the two
    /// frames read on either side of its place, as [`time_of_content`] finds them (the first)
    pub fn global_of_content(&self, seg: u32, idx: u32) -> Option<f64> {
        let x = idx as f64;
        let between = |w: &[(u64, u32, f64)]| {
            let ((g0, s0, p0), (g1, s1, p1)) = (w[0], w[1]);
            (s0 == seg && s1 == seg && g1 == g0 + 1 && x >= p0 && x < p1 && (p1 - p0 - 1.0).abs() <= yse_core::resample::MOST).then(|| g0 as f64 + (x - p0) / (p1 - p0))
        };
        if let Some(g) = self.global_of(seg, idx) {
            let k = self.pos.partition_point(|e| e.0 < g);
            let near = &self.pos[k.saturating_sub(2)..(k + 2).min(self.pos.len())];
            if let Some(v) = near.windows(2).find_map(between) {
                return Some(v);
            }
        }
        self.pos.windows(2).find_map(between)
    }

    /// Where the content read stepped other than one frame of content a frame read, to the
    /// speed's most (`resample::MOST`), over the frames from `g_from` to `g_to`: each (global
    /// frame, frames of content more than read: positive left out, negative played again).
    /// Between two places read, silence to the bit (the holder's pads, [`Played::zero_runs`])
    /// is no frame read; anything else not read as a place (a frame read across the ramp's wrap)
    /// was read at the speed
    pub fn content_steps(&self, g_from: u64, g_to: u64) -> Vec<(u64, f64)> {
        let zeros = |a: u64, b: u64| self.zero_runs.iter().map(|&(s, l)| (s + l).min(b).saturating_sub(s.max(a))).sum::<u64>();
        let mut v = Vec::new();
        let in_range: Vec<&(u64, u32, f64)> = self.pos.iter().filter(|x| x.0 >= g_from && x.0 < g_to).collect();
        for w in in_range.windows(2) {
            let ((g0, s0, p0), (g1, s1, p1)) = (*w[0], *w[1]);
            if s0 != s1 {
                continue;
            }
            let read = (g1 - g0 - zeros(g0 + 1, g1)) as f64;
            let off = (p1 - p0) - read;
            if off.abs() > read * yse_core::resample::MOST + RAMP_READ_OFF {
                v.push((g1, off));
            }
        }
        v
    }

    /// the time a global frame reached the driver point
    pub fn time_of(&self, g: u64) -> Option<f64> {
        self.inst.iter().find(|i| g >= i.1 && g < i.1 + i.2).map(|i| i.0 + (g - i.1) as f64 * 1e9 / i.3)
    }
}

#[derive(Debug, Default, Clone)]
pub struct DelayErrors {
    pub n: usize,
    pub skipped_unplayed: usize,
    pub clamped: usize,
    /// samples whose delay call took longer than a frame: the instant it
    /// refers to is not known to a frame, so they cannot judge one frame
    pub wide: usize,
    pub max_abs: f64,
    pub p99_abs: f64,
    pub mean: f64,
    pub over_one_frame: usize,
    pub worst: Option<(u64, i64, f64)>,
    pub all: Vec<f64>,
}

/// told − reference for every delay sample: the reference is the number of
/// frames the fakes played between the sample's time and the frame the
/// client writes next. `clamp(open)` is the plugin's floor for that open.
pub fn delay_errors(p: &Played, log: &ClientLog, clamp: impl Fn(usize) -> i64) -> DelayErrors {
    delay_errors_with(p, log, clamp, false)
}

/// As [`delay_errors`], every sample judged at its call's return (t2), long
/// calls too: the plugin reads its clock after its timeline copy, so a call
/// that waited out the holder's timeline write tells the delay as at its
/// end, within the microsecond its return takes (pcm_yse.c told_frames)
pub fn delay_errors_at_return(p: &Played, log: &ClientLog, clamp: impl Fn(usize) -> i64) -> DelayErrors {
    delay_errors_with(p, log, clamp, true)
}

fn delay_errors_with(p: &Played, log: &ClientLog, clamp: impl Fn(usize) -> i64, at_return: bool) -> DelayErrors {
    let mut e = DelayErrors::default();
    let mut errs = Vec::new();
    for s in &log.samples {
        let Some(g) = p.global_of_after(s.seg, (s.written & 0xff_ffff) as u32, s.t1 as f64) else {
            e.skipped_unplayed += 1;
            continue;
        };
        let rate = log.opens[s.open].0 as f64;
        if (s.t2 - s.t1) as f64 * rate / 1e9 > 1.0 {
            e.wide += 1;
            if !at_return {
                continue;
            }
        }
        let t = if at_return { s.t2 as f64 } else { (s.t1 as f64 + s.t2 as f64) / 2.0 };
        let reference = g as f64 - p.driver_at(t);
        if s.delay == clamp(s.open) && reference < s.delay as f64 {
            e.clamped += 1;
            continue;
        }
        let err = s.delay as f64 - reference;
        if std::env::var_os("YSE_DUMP").is_some() {
            eprintln!("sample t {} seg {} written {} told {} ref {:.2} err {:.2}", s.t1, s.seg, s.written, s.delay, reference, err);
        }
        if err.abs() >= 1.0 {
            e.over_one_frame += 1;
        }
        if e.worst.is_none_or(|w| err.abs() > w.2.abs()) {
            e.worst = Some((s.t1, s.delay, err));
        }
        errs.push(err);
    }
    e.n = errs.len();
    e.all = errs.clone();
    if e.n > 0 {
        e.mean = errs.iter().sum::<f64>() / e.n as f64;
        let mut a: Vec<f64> = errs.iter().map(|x| x.abs()).collect();
        a.sort_by(|x, y| x.partial_cmp(y).unwrap());
        e.max_abs = *a.last().unwrap();
        e.p99_abs = a[(a.len() * 99 / 100).min(a.len() - 1)];
    }
    e
}

/// the plugin's floor: one period + 2 ms (pcm_yse.c CLAMP_MARGIN_NS)
pub fn floor_of(log: &ClientLog, open: usize) -> i64 {
    let (rate, _, _, period, _) = log.opens[open];
    period as i64 + (2_000_000u64 * rate as u64).div_ceil(1_000_000_000) as i64
}

/// the plugin raises nothing any more: no sample is set aside
pub fn clamp_of(_log: &ClientLog) -> impl Fn(usize) -> i64 + '_ {
    |_| i64::MIN
}

/// the IEC bursts the client wrote carry seq + CRC-32; check what played
pub fn crc32(p: &[u8]) -> u32 {
    let mut c = 0xffff_ffffu32;
    for &b in p {
        c ^= b as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
        }
    }
    !c
}

#[derive(Debug, Default)]
pub struct Bursts {
    pub ok: u64,
    pub bad_crc: u64,
    pub seqs: Vec<u32>,
}

/// every data burst the structure check found: CRC of its payload, and its seq
pub fn check_bursts(data: &[u8], fb: usize, s: &yse_core::iec::Structure) -> Bursts {
    let mut b = Bursts::default();
    for (off, h) in &s.data {
        let a = *off as usize * fb + 8;
        let len = h.payload_bytes();
        if a + len > data.len() {
            continue; // cut off by the end of the capture
        }
        if len < 8 {
            b.bad_crc += 1;
            continue;
        }
        let p = &data[a..a + len];
        let c = u32::from_le_bytes([p[len - 4], p[len - 3], p[len - 2], p[len - 1]]);
        if crc32(&p[..len - 4]) == c {
            b.ok += 1;
            b.seqs.push(u32::from_le_bytes([p[0], p[1], p[2], p[3]]));
        } else {
            b.bad_crc += 1;
        }
    }
    b
}

/// The holder's own measured lateness, from its exit lines (holder.log):
/// ticks that came past its 1 ms allowance, and the longest gap between two
/// ticks. A holder started again in the rig writes them again: the counts add
/// up, the longest gap is the longest of all
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HolderLate {
    pub over: u64,
    pub max_gap_ms: f64,
}

pub fn holder_late(log: &str) -> HolderLate {
    let mut h = HolderLate::default();
    for l in log.lines() {
        if let Some(r) = l.split("tick gaps: max ").nth(1)
            && let Some(ms) = r.split_whitespace().next().and_then(|v| v.parse::<f64>().ok())
        {
            h.max_gap_ms = h.max_gap_ms.max(ms);
        }
        if l.contains("tick lateness: max ")
            && let Some(r) = l.rsplit(", ").next()
            && let Some(n) = r.strip_suffix(" over 1 ms").and_then(|v| v.parse::<u64>().ok())
        {
            h.over += n;
        }
    }
    h
}

/// Whether `silence` frames of silence fill inside a stream (at `rate`) are
/// the holder's own late ticks, by what it measured itself: none is the
/// engine's to excuse; with ticks past the allowance, as much as those gaps
/// lasted beyond the tick they replaced (the longest gap, for each late tick),
/// and no more. A host whose kernel holds a real-time thread off (this one:
/// voluntary preemption, a FIFO thread woken waits for the running task's
/// next preemption point) runs a backend dry by that much; anything past it,
/// or any silence with no late tick, is the engine's
pub fn silence_explained(silence: u64, late: HolderLate, rate: u32) -> bool {
    if silence == 0 {
        return true;
    }
    if late.over == 0 {
        return false;
    }
    let per = ((late.max_gap_ms - 1.0).max(0.0) * rate as f64 / 1000.0).ceil() as u64;
    silence <= per * late.over
}

/// The holes (`content_holes`) are the silence written and nothing else: no frame said twice,
/// and the frames left out that silence's, to its two edges. Silence the player wrote counts as
/// a hole (its frames play nothing of the content's ramp), and a renderer's resampler reads one
/// frame across each of its edges, part content, part silence: that frame names no place, so
/// each edge reads up to a frame either way (the rig 12-11: 191998.8 places for 192000 frames
/// of silence, the content's last place read 47998.75 and its first after it 240000.54)
pub fn holes_are_the_silence(holes: (u64, u64), silence: u64) -> bool {
    holes.1 == 0 && holes.0.abs_diff(silence) <= 2
}

/// frames missing between consecutive runs of one client run's content, and
/// runs that go back (played twice or out of order); the last frames of a run
/// (drained, then dropped) are not counted
pub fn content_holes(p: &Played) -> (u64, u64) {
    let steps = p.run_steps();
    (steps.iter().filter(|&&o| o > 0.0).map(|o| o.round() as u64).sum(), steps.iter().filter(|&&o| o < 0.0).count() as u64)
}

/// A stderr that stalls as the journal's socket does when journald is slow:
/// a one-page pipe whose reader (copying into `log`) stops for `stall`
/// every `every` with the pipe filled, so a write to it then blocks for the
/// rest of that stall. The filler (0x01 bytes) is not copied.
pub struct StallingStderr {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    threads: Vec<std::thread::JoinHandle<()>>,
    pub stalls: std::sync::Arc<std::sync::atomic::AtomicU32>,
}

impl StallingStderr {
    pub fn new(log: &Path, every: Duration, stall: Duration) -> (StallingStderr, Stdio) {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        let (r, w) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        unsafe { libc::fcntl(w.as_raw_fd(), libc::F_SETPIPE_SZ, 4096) };
        // our own open of the write end, non-blocking (a dup would make the child's so too)
        let fill = fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(format!("/proc/self/fd/{}", w.as_raw_fd()))
            .unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        let stalls = Arc::new(AtomicU32::new(0));
        let mut out = fs::OpenOptions::new().create(true).append(true).open(log).unwrap();
        let reader = {
            let (stop, paused) = (stop.clone(), paused.clone());
            std::thread::spawn(move || {
                use std::io::Write;
                let mut buf = [0u8; 4096];
                loop {
                    if paused.load(Ordering::Acquire) {
                        std::thread::sleep(Duration::from_micros(200));
                        continue;
                    }
                    let mut pfd = libc::pollfd { fd: r.as_raw_fd(), events: libc::POLLIN, revents: 0 };
                    if unsafe { libc::poll(&mut pfd, 1, 5) } <= 0 {
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                        continue;
                    }
                    if pfd.revents & libc::POLLIN == 0 {
                        break; /* the writers gone */
                    }
                    let n = unsafe { libc::read(r.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
                    if n <= 0 {
                        break;
                    }
                    let kept: Vec<u8> = buf[..n as usize].iter().copied().filter(|&b| b != 1).collect();
                    let _ = out.write_all(&kept);
                }
            })
        };
        let staller = {
            let (stop, paused, stalls) = (stop.clone(), paused.clone(), stalls.clone());
            std::thread::spawn(move || {
                use std::io::Write;
                let mut fill = fill;
                let page = [1u8; 4096];
                while !stop.load(Ordering::Acquire) {
                    std::thread::sleep(every);
                    paused.store(true, Ordering::Release);
                    std::thread::sleep(Duration::from_millis(2)); // the reader out of its read
                    let mut left = &page[..];
                    while !left.is_empty() {
                        match fill.write(left) {
                            Ok(n) => left = &left[n..],
                            Err(_) => break, // full
                        }
                    }
                    stalls.fetch_add(1, Ordering::Relaxed);
                    std::thread::sleep(stall);
                    paused.store(false, Ordering::Release);
                }
            })
        };
        (StallingStderr { stop, threads: vec![reader, staller], stalls }, Stdio::from(w))
    }

    /// the stalls end; what was written is in the log once the writer exited
    pub fn end(mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

/// The player's waits in its writes: the time between two of its looks at the delay (one after
/// each write) with none of its own events (a seek's caching, its wait for an answer, a pause)
/// between them, in ms
pub fn write_waits(log: &ClientLog) -> Vec<f64> {
    let ev: Vec<u64> = log.events.iter().map(|e| e.2).collect();
    log.samples.windows(2).filter(|w| !ev.iter().any(|&t| t > w[0].t2 && t <= w[1].t1)).map(|w| w[1].t1.saturating_sub(w[0].t2) as f64 / 1e6).collect()
}

/// The longest a player's write may wait while the frames it is told played are taken at that
/// pace (a hold for the renderer's latency), from the hold's mechanics: a write of `chunk`
/// frames on a full ring returns once that many are free, the plugin waking it a period at a
/// time (avail_min): at most `chunk` and a period at the told pace; the core takes them at its
/// tick and the holder wakes the plugin at its own (1 ms each, engine.rs Config). The rig's
/// E-AC-3 (6144-frame bursts, a 9600-frame period at 192 kHz) 84 ms, its PCM (2400-frame writes
/// and period at 48 kHz) 102 ms; a write held by anything else (a hold that takes nothing)
/// waits past it
pub fn write_wait_bound_ms(log: &ClientLog, chunk: u64) -> f64 {
    let (rate, _, _, period, _) = log.opens[0];
    (chunk + period) as f64 * 1e3 / rate as f64 + 1.0 + 1.0
}
