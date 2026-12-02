// SPDX-License-Identifier: GPL-2.0-or-later
//! How a player that lists ALSA devices the way Kodi does names the engine's
//! device (CAESinkALSA::EnumerateDevice and EnumerateDevicesEx):
//! - a PCM whose snd_pcm_info has a card is named from the card's name and
//!   the PCM's ("AML-AUGESOUND" + "HDMI"); one without a card from its hint's
//!   DESC, as it stands. The plugin is an ioplug, and alsa-lib's ioplug
//!   answers snd_pcm_info with card -1 and no way for the plugin to fill it
//!   (pcm_ioplug.c, snd_pcm_ioplug_info): so the engine's device is named by
//!   its DESC, and alsa-lib's own DESC for a card's device is two lines
//!   ("YSE, HDMI" then hdmi.conf's "HDMI Audio Output"), which Kodi showed and
//!   stored whole. The yse package gives the device a one-line hint of its
//!   own (namehint.pcm) and hides the two-line one.
//! - "default" takes the DESC of the "default" hint; a default of two
//!   channels is listed as "@" instead (the card's surround mangling, which
//!   is the AML card's analog output), so the engine's default must offer
//!   more than two.
//!
//! The rig's config stands in for the package's: the same definitions, the
//! rig's holder and fakes behind them.
mod common;
use common::*;
use std::process::Command;

fn fakes() -> Vec<Fake> {
    vec![Fake { name: "yfake_a", ppm: 0.0, fifo: 32 }, Fake { name: "yfake_b", ppm: 0.0, fifo: 16 }]
}
const CORE: &[&str] = &["--pcm", "hdmi=yfake_a", "--pcm", "surround71=yfake_b", "--fifo-frames", "hdmi=32", "--fifo-frames", "surround71=16"];

/// The box's ALSA configuration around the rig's: its alsa.conf has the
/// laptop's layout, but no system conf.d is loaded (on the laptop one makes
/// PipeWire the default, after every file given here; the box has only the
/// yse package's) and the namehint switches are the box's (showall and
/// extended off: only PCMs with a hint are listed). Then the package's
/// default and the device's own hint, on the rig's holder.
fn as_the_package(rig: &Rig) -> String {
    let sys = std::fs::read_to_string("/usr/share/alsa/alsa.conf").unwrap();
    let a = sys.find("\n@hooks [").expect("alsa.conf loads its conf.d through @hooks");
    let b = a + sys[a..].find("\n]\n").expect("the end of alsa.conf's @hooks") + 3;
    let box_conf = rig.dir.join("alsa-box.conf");
    std::fs::write(
        &box_conf,
        format!("{}{}defaults.namehint.showall off\ndefaults.namehint.extended off\n", &sys[..a + 1], &sys[b..]),
    )
    .unwrap();
    let mut conf = std::fs::read_to_string(&rig.conf).unwrap();
    conf += &format!(
        "pcm.!default {{ type yse holder \"{sock}\" ctl \"yse_codec\" page \"{page}\" hint.description \"Default (YSE, HDMI)\" }}\n\
         namehint.pcm.yse \"yse_hdmi|YSE, HDMI\"\n",
        sock = rig.sock,
        page = rig.page.display()
    );
    std::fs::write(&rig.conf, conf).unwrap();
    format!("{}:{}", box_conf.display(), rig.conf.display())
}

fn hints_tool(alsa_path: &str, args: &[&str]) -> String {
    let out = Command::new(build_dir().join("yse-hints"))
        .args(args)
        .env("ALSA_CONFIG_PATH", alsa_path)
        .output()
        .unwrap();
    assert!(out.status.success(), "yse-hints {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

/// (NAME, DESC) of every hint, DESC's line breaks as "\n"
fn hints(alsa_path: &str) -> Vec<(String, String)> {
    hints_tool(alsa_path, &[])
        .lines()
        .map(|l| {
            let mut f = l.split('\t');
            (f.next().unwrap_or("").to_string(), f.next().unwrap_or("").to_string())
        })
        .collect()
}

fn info(alsa_path: &str, name: &str) -> (i32, u32) {
    let s = hints_tool(alsa_path, &["--info", name]);
    let field = |k: &str| s.lines().find_map(|l| l.strip_prefix(k)).unwrap_or_else(|| panic!("{k} in {s}")).trim().to_string();
    (field("card ").parse().unwrap(), field("channels_max ").parse().unwrap())
}

#[test]
fn the_plugin_has_no_card_so_a_player_names_it_from_its_hint() {
    let mut rig = Rig::new("name_no_card", &fakes(), CORE);
    let (card, _) = info(&rig.alsa_path(), "yse_hdmi");
    assert_eq!(card, -1, "an ioplug reports no card: Kodi takes the hint's DESC as the name");
    rig.stop();
}

#[test]
fn the_engines_device_and_default_are_listed_on_one_line_each() {
    let mut rig = Rig::new("name_hints", &fakes(), CORE);
    let path = as_the_package(&rig);
    let h = hints(&path);
    let desc = |n: &str| h.iter().find(|(name, _)| name == n).map(|(_, d)| d.clone());
    assert_eq!(desc("yse_hdmi").as_deref(), Some("YSE, HDMI"), "{h:?}");
    assert_eq!(desc("default").as_deref(), Some("Default (YSE, HDMI)"), "{h:?}");
    for n in ["yse_hdmi", "default"] {
        assert_eq!(h.iter().filter(|(name, _)| name == n).count(), 1, "{n} listed once: {h:?}");
    }
    rig.stop();
}

#[test]
fn the_engines_default_offers_more_than_two_channels() {
    let mut rig = Rig::new("name_default_channels", &fakes(), CORE);
    let path = as_the_package(&rig);
    let (card, ch) = info(&path, "default");
    assert_eq!(card, -1, "the default is the plugin");
    assert!(ch > 2, "a two-channel default is listed as \"@\", the AML card's analog: {ch}");
    rig.stop();
}

#[test]
fn the_default_plays_through_the_engine() {
    let mut rig = Rig::new("name_default_plays", &fakes(), CORE);
    let path = as_the_package(&rig);
    let log_path = rig.dir.join("c.client");
    let out = Command::new("timeout")
        .args(["--kill-after=5", "30"])
        .arg(build_dir().join("yse-kodi-client"))
        .args(["--device", "default", "--mode", "pcm", "--seconds", "2", "--codec-card", "yse_codec", "--log"])
        .arg(&log_path)
        .env("ALSA_CONFIG_PATH", &path)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let log = ClientLog::parse(&std::fs::read_to_string(&log_path).unwrap_or_default());
    assert_eq!((log.negative, log.write_errors), (0, 0));
    rig.stop();
    let played = Played::new(&rig.output());
    let segs: Vec<_> = played.runs.iter().filter(|r| r.0 == 0).collect();
    assert_eq!(segs.len(), 1, "one contiguous run: {:?}", &played.runs[..played.runs.len().min(5)]);
    assert_eq!(segs[0].3, 2 * 48000, "every frame written played, once, in order");
}
