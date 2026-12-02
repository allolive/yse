// SPDX-License-Identifier: GPL-2.0-or-later
//! Backend route classes: which AML PCM carries a stream and how
//! the card is set for it.
//!
//! The rule is Kodi's own (AESinkALSA.cpp, CoreELEC/xbmc fc5468cc):
//! - the device split, `CAESinkALSA::EnumerateDevice` lines 1909-1940: from
//!   S5 (and on T7) TrueHD and DTS-HD MA go to `surround71`, the other
//!   bitstreams to `hdmi`; multichannel PCM goes to `surround71` on every
//!   family (Kodi lists it as "HDMI Multi Ch PCM"), two channels to `hdmi`;
//! - the HDMI TX source and codec controls, `aml_configure_simple_control`
//!   lines 641-740: TDM_B for TrueHD/DTS-HD MA from S5, TDM_C for them on
//!   T7, SPDIF_B otherwise; the codec goes to "Audio spdif_b format",
//!   "Audio I2S to HDMITX Format" and "Audio spdif format".
//!
//! Which hw device is `hdmi` and which is `surround71` is the card's (its
//! alsa configuration), not a table here: the caller passes [`CardPcms`].

use crate::shm::codec;

/// Amlogic SoC families by the id Kodi's AMLUtils.h gives them
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Family(pub u32);

impl Family {
    pub const GXBB: Family = Family(0x1F);
    pub const GXL: Family = Family(0x21);
    pub const GXM: Family = Family(0x22);
    pub const G12A: Family = Family(0x28);
    pub const G12B: Family = Family(0x29);
    pub const SM1: Family = Family(0x2B);
    pub const SC2: Family = Family(0x32);
    pub const T7: Family = Family(0x36);
    pub const S4: Family = Family(0x37);
    pub const S5: Family = Family(0x3E);
    pub const S7: Family = Family(0x46);
    pub const S7D: Family = Family(0x47);
    pub const S6: Family = Family(0x48);

    pub fn from_name(s: &str) -> Option<Family> {
        Some(match s.to_ascii_lowercase().as_str() {
            "gxbb" => Self::GXBB,
            "gxl" => Self::GXL,
            "gxm" => Self::GXM,
            "g12a" => Self::G12A,
            "g12b" => Self::G12B,
            "sm1" => Self::SM1,
            "sc2" => Self::SC2,
            "t7" => Self::T7,
            "s4" => Self::S4,
            "s5" => Self::S5,
            "s7" => Self::S7,
            "s7d" => Self::S7D,
            "s6" => Self::S6,
            n => return n.strip_prefix("0x").and_then(|h| u32::from_str_radix(h, 16).ok()).map(Family),
        })
    }

    /// Kodi's `soc_id >= AML_S5 || soc_id == AML_T7`
    pub fn splits_hbr(self) -> bool {
        self.0 >= Self::S5.0 || self == Self::T7
    }
}

/// HDMI TX audio source, Kodi's `enum spdif_id` (sound/soc/amlogic/auge/card.h)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Spdif = 0,
    SpdifB = 1,
    TdmA = 2,
    TdmB = 3,
    TdmC = 4,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Hdmi,
    Surround71,
}

/// the PCMs the card offers for each role (from its alsa configuration)
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CardPcms {
    pub hdmi: Option<String>,
    pub surround71: Option<String>,
}

impl CardPcms {
    pub fn get(&self, r: Role) -> Option<&str> {
        match r {
            Role::Hdmi => self.hdmi.as_deref(),
            Role::Surround71 => self.surround71.as_deref(),
        }
    }
}

/// what the plugin stream asks for
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamFormat {
    pub format: i32,
    pub rate: u32,
    pub channels: u32,
    pub iec: bool,
    pub codec: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteClass {
    pub role: Role,
    pub pcm: String,
    pub format: i32,
    pub rate: u32,
    pub channels: u32,
    pub codec: u32,
    pub iec: bool,
    pub source: Source,
    /// mixer controls to set before the prepare, in order
    pub controls: Vec<(&'static str, u32)>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RouteError {
    NoPcm(Role),
    UnknownCodec,
}

pub fn route(f: Family, pcms: &CardPcms, s: &StreamFormat) -> Result<RouteClass, RouteError> {
    let codec = if s.iec {
        if s.codec == codec::UNKNOWN {
            return Err(RouteError::UnknownCodec);
        }
        s.codec
    } else if s.channels > 2 {
        codec::MULTI_CHANNEL_LPCM
    } else {
        codec::STEREO_PCM
    };
    let hbr = matches!(codec, codec::TRUEHD | codec::DTS_HD_MA);
    let role = if s.iec {
        if f.splits_hbr() && hbr { Role::Surround71 } else { Role::Hdmi }
    } else if s.channels > 2 {
        Role::Surround71
    } else {
        Role::Hdmi
    };
    let source = if hbr && f.0 >= Family::S5.0 {
        Source::TdmB
    } else if hbr && f == Family::T7 {
        Source::TdmC
    } else {
        Source::SpdifB
    };
    let pcm = pcms.get(role).ok_or(RouteError::NoPcm(role))?.to_string();
    Ok(RouteClass {
        role,
        pcm,
        format: s.format,
        rate: s.rate,
        channels: s.channels,
        codec,
        iec: s.iec,
        source,
        controls: vec![
            ("HDMITX Audio Source Select", source as u32),
            ("Audio spdif_b format", codec),
            ("Audio I2S to HDMITX Format", codec),
            ("Audio spdif format", codec),
        ],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shm::fmt;

    fn pcms() -> CardPcms {
        CardPcms { hdmi: Some("hw:CARD=AMLAUGESOUND,DEV=0".into()), surround71: Some("hw:CARD=AMLAUGESOUND,DEV=3".into()) }
    }
    fn bits(c: u32, rate: u32, ch: u32) -> StreamFormat {
        StreamFormat { format: fmt::S16_LE, rate, channels: ch, iec: true, codec: c }
    }
    fn pcm(ch: u32) -> StreamFormat {
        StreamFormat { format: fmt::S32_LE, rate: 48000, channels: ch, iec: false, codec: codec::UNKNOWN }
    }

    #[test]
    fn g12b_sends_every_bitstream_to_spdif_b_on_hdmi() {
        for (c, rate, ch) in [
            (codec::DOLBY_DIGITAL, 48000, 2),
            (codec::DD_PLUS, 192000, 2),
            (codec::DTS, 48000, 2),
            (codec::TRUEHD, 192000, 8),
            (codec::DTS_HD_MA, 192000, 8),
        ] {
            let r = route(Family::G12B, &pcms(), &bits(c, rate, ch)).unwrap();
            assert_eq!(r.role, Role::Hdmi, "{c}");
            assert_eq!(r.source, Source::SpdifB);
            assert_eq!(r.codec, c);
        }
    }

    #[test]
    fn from_s5_truehd_and_dts_hd_ma_take_surround71_on_tdm_b() {
        for f in [Family::S5, Family::S7, Family::S7D, Family::S6] {
            for c in [codec::TRUEHD, codec::DTS_HD_MA] {
                let r = route(f, &pcms(), &bits(c, 192000, 8)).unwrap();
                assert_eq!((r.role, r.source), (Role::Surround71, Source::TdmB), "{f:?} {c}");
                assert_eq!(r.pcm, "hw:CARD=AMLAUGESOUND,DEV=3");
            }
            for c in [codec::DOLBY_DIGITAL, codec::DD_PLUS, codec::DTS, codec::DTS_HD] {
                let r = route(f, &pcms(), &bits(c, 48000, 2)).unwrap();
                assert_eq!((r.role, r.source), (Role::Hdmi, Source::SpdifB), "{f:?} {c}");
            }
        }
    }

    #[test]
    fn t7_uses_tdm_c_for_the_high_bitrate_codecs() {
        let r = route(Family::T7, &pcms(), &bits(codec::TRUEHD, 192000, 8)).unwrap();
        assert_eq!((r.role, r.source), (Role::Surround71, Source::TdmC));
    }

    #[test]
    fn pcm_splits_on_channels_on_every_family() {
        for f in [Family::G12A, Family::G12B, Family::SM1, Family::S4, Family::S5, Family::S6] {
            let r2 = route(f, &pcms(), &pcm(2)).unwrap();
            assert_eq!((r2.role, r2.codec), (Role::Hdmi, codec::STEREO_PCM));
            let r8 = route(f, &pcms(), &pcm(8)).unwrap();
            assert_eq!((r8.role, r8.codec, r8.source), (Role::Surround71, codec::MULTI_CHANNEL_LPCM, Source::SpdifB));
            let r6 = route(f, &pcms(), &pcm(6)).unwrap();
            assert_eq!(r6.role, Role::Surround71);
        }
    }

    #[test]
    fn a_card_without_the_role_is_an_error_not_a_guess() {
        let only_hdmi = CardPcms { hdmi: pcms().hdmi, surround71: None };
        assert_eq!(route(Family::G12B, &only_hdmi, &pcm(8)), Err(RouteError::NoPcm(Role::Surround71)));
        assert_eq!(route(Family::S6, &only_hdmi, &bits(codec::TRUEHD, 192000, 8)), Err(RouteError::NoPcm(Role::Surround71)));
        let mut unknown = bits(codec::UNKNOWN, 48000, 2);
        unknown.iec = true;
        assert_eq!(route(Family::G12B, &pcms(), &unknown), Err(RouteError::UnknownCodec));
    }

    #[test]
    fn the_codec_reaches_every_codec_control() {
        let r = route(Family::S6, &pcms(), &bits(codec::DD_PLUS, 192000, 2)).unwrap();
        assert_eq!(
            r.controls,
            vec![
                ("HDMITX Audio Source Select", Source::SpdifB as u32),
                ("Audio spdif_b format", codec::DD_PLUS),
                ("Audio I2S to HDMITX Format", codec::DD_PLUS),
                ("Audio spdif format", codec::DD_PLUS),
            ]
        );
    }

    #[test]
    fn family_names_and_ids() {
        assert_eq!(Family::from_name("S6"), Some(Family::S6));
        assert_eq!(Family::from_name("0x29"), Some(Family::G12B));
        assert!(Family::S6.splits_hbr() && Family::T7.splits_hbr() && !Family::G12B.splits_hbr() && !Family::S4.splits_hbr());
    }
}
