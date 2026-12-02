// SPDX-License-Identifier: GPL-2.0-or-later
//! The plugin's direct fallback routes by include/yse_route.h, the core by
//! route.rs: the same rule (Kodi's), checked case by case.
mod common;

use yse_core::route::{self, CardPcms, Family, Role, StreamFormat};
use yse_core::shm::{codec, fmt};

#[test]
fn the_c_route_rule_is_the_cores() {
    let out = std::process::Command::new(common::build_dir().join("yse-route-table")).output().unwrap();
    let pcms = CardPcms { hdmi: Some("h".into()), surround71: Some("s".into()) };
    let mut n = 0;
    for l in String::from_utf8(out.stdout).unwrap().lines() {
        let v: Vec<u32> = l.split(' ').map(|x| x.parse().unwrap()).collect();
        let (family, iec, c, ch) = (v[0], v[1] == 1, v[2], v[3]);
        let f = StreamFormat { format: fmt::S16_LE, rate: 48000, channels: ch, iec, codec: if iec { c } else { codec::UNKNOWN } };
        let r = route::route(Family(family), &pcms, &f).unwrap_or_else(|e| panic!("{l}: {e:?}"));
        let role = if r.role == Role::Surround71 { 1 } else { 0 };
        assert_eq!((role, r.source as u32, r.codec), (v[4], v[5], v[6]), "family {family:#x} iec {iec} codec {c} channels {ch}");
        assert_eq!(r.controls.len(), 4);
        n += 1;
    }
    assert!(n > 200, "{n} cases");
}
