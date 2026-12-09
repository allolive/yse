// SPDX-License-Identifier: GPL-2.0-or-later
//! What the engine's device advertises while Virtual Sound renders.
//!
//! The player learns what it may send from the advertised capabilities (the
//! plugin hands them to it at each open: formats, rates, channel range, and
//! the channel maps `query_chmaps` lists). Without a renderer they are the
//! card's as probed; a card that offers none (or stereo only) had Kodi send
//! the renderer a stereo downmix. (The AML card's maps are a fixed table on
//! its TDM PCM, not the HDMI sink's ELD; its SPDIF PCM offers none.)
//!
//! While a renderer renders, a player stream goes to it, not to the card: the
//! advertised set is then the card's formats, rates and channel range widened
//! to what the renderer takes (2 to 8 channels, every IEC 61937 carrier rate:
//! 32 to 192 kHz, 8 channels at 192 kHz for TrueHD and DTS-HD MA), and the
//! channel maps are the renderer's only. Its input reads channel i of an
//! n-channel stream as Kodi's legacy ALSA order's i-th (the
//! renderer's: FL FR RL RR FC LFE SL SR), so its maps are exactly
//! that order's prefixes for 2, 4, 5, 6 and 8 channels: a player writes its
//! channels where the renderer reads them, the core passes them through
//! unchanged. A TV map in the CEA order (FL FR LFE FC RL RR) would be read
//! wrong by it, so none is offered beside them. 2.1 and 3.0 reach it in the
//! 6- and 5-channel maps, 6.1 and 7.0 in the 8-channel one (the player
//! fills the channels it does not have with silence, or folds a back centre
//! into the back pair, as it does on any device that offers those maps).
//!
//! Formats are the card's (never one it lacks: a stream outlives a switch
//! Off, and then plays on the card until the player reopens), S16 always
//! (IEC 61937 is 16-bit).
//!
//! While HDMI plays alongside the renderer (its output is not the HDMI: engine/beside.rs), the
//! player is offered what it is offered with no renderer, so it sends the format the HDMI gets
//! with Virtual Sound off: the card's formats, rates and channel range, not widened, and the
//! card's layouts, each as the renderer's map of the fewest channels that holds its positions
//! (a side pair the card names as its rear centre pair, as its 7.1 does). The player writes its
//! channels where the renderer reads them; the HDMI copy puts them back where the card plays
//! them (`card_map_for`). A card with no maps offers none: stereo, as with no renderer.
//!
//! When the advertised set changes for the renderer (it came or went, or the
//! card's changed while it renders), the renderer's file says so
//! (`caps_generation`): the player's open device has the old set, and it
//! reopens it. With no renderer the advertised set is the card's exactly, as
//! before, and nothing more is said.

use super::*;

/// SND_CHMAP_* positions
const FL: u32 = 3;
const FR: u32 = 4;
const RL: u32 = 5;
const RR: u32 = 6;
const FC: u32 = 7;
const LFE: u32 = 8;
const SL: u32 = 9;
const SR: u32 = 10;
const RLC: u32 = 11;
const RRC: u32 = 12;

/// the renderer's input order (Kodi's legacy ALSA map)
const RENDER_ORDER: [u32; 8] = [FL, FR, RL, RR, FC, LFE, SL, SR];
/// the channel counts the renderer reads in its order: 2.0, 4.0, 5.0, 5.1, 7.1
pub(crate) const RENDER_MAP_CHANNELS: [u32; 5] = [2, 4, 5, 6, 8];
/// every rate a player sends PCM or IEC 61937 at; the renderer resamples to its own
const RENDER_RATES: [u32; 7] = [32000, 44100, 48000, 88200, 96000, 176400, 192000];

/// The renderer's channel map for `n` channels, None for a count it does not read in order
pub(crate) fn render_map(n: u32) -> Option<Chmap> {
    if !RENDER_MAP_CHANNELS.contains(&n) {
        return None;
    }
    let mut pos = [0u32; MAX_CH];
    pos[..n as usize].copy_from_slice(&RENDER_ORDER[..n as usize]);
    Some(Chmap { n, pos })
}

/// a position as the renderer reads it: the card's rear centre pair is the side pair its 7.1
/// carries (the AML card's 7.1 map: FL FR LFE FC RL RR RLC RRC)
fn as_renderer(p: u32) -> u32 {
    match p {
        RLC => SL,
        RRC => SR,
        p => p,
    }
}

/// a position as the card plays it, among the positions `card` offers (`as_renderer` back)
fn as_card(p: u32, card: &[u32]) -> u32 {
    if card.contains(&p) {
        return p;
    }
    match p {
        SL if card.contains(&RLC) => RLC,
        SR if card.contains(&RRC) => RRC,
        p => p,
    }
}

/// The renderer's map of the fewest channels holding every position of `card`'s map, None when
/// it reads one of them nowhere
pub(crate) fn render_map_holding(card: &Chmap) -> Option<Chmap> {
    let pos: Vec<u32> = card.pos[..card.n as usize].iter().map(|&p| as_renderer(p)).collect();
    RENDER_MAP_CHANNELS.iter().filter_map(|&n| render_map(n)).find(|m| pos.iter().all(|p| m.pos[..m.n as usize].contains(p)))
}

/// The card's map that plays a stream written in `stream`'s map (one the renderer reads, as
/// `with_card_layouts` offers them): the card's map of the fewest channels holding every
/// position of it that carries sound, and for each of its channels the stream's channel that
/// goes there (None: silence). None when the card has no maps, or none holds them
pub(crate) fn card_map_for(stream: &Chmap, card: &Caps) -> Option<(Chmap, Vec<Option<usize>>)> {
    let mut best: Option<&Chmap> = None;
    for m in &card.chmaps[..card.chmaps_n as usize] {
        let cm = &m.pos[..m.n as usize];
        let holds = stream.pos[..stream.n as usize].iter().all(|&p| cm.contains(&as_card(p, cm)));
        if holds && best.is_none_or(|b| m.n < b.n) {
            best = Some(m);
        }
    }
    let m = *best?;
    let cm = &m.pos[..m.n as usize];
    let from = cm.iter().map(|&p| stream.pos[..stream.n as usize].iter().position(|&q| as_card(q, cm) == p)).collect();
    Some((m, from))
}

/// What is advertised while HDMI plays alongside the renderer: the card's, its layouts in the
/// renderer's order (each the renderer's map of the fewest channels holding it)
pub(crate) fn with_card_layouts(card: &Caps) -> Caps {
    let mut c = *card;
    c.chmaps = [Chmap::default(); 8];
    c.chmaps_n = 0;
    let mut maps: Vec<Chmap> = card.chmaps[..card.chmaps_n as usize].iter().filter_map(render_map_holding).collect();
    maps.sort_by_key(|m| m.n);
    maps.dedup();
    for m in maps.into_iter().take(c.chmaps.len()) {
        c.chmaps[c.chmaps_n as usize] = m;
        c.chmaps_n += 1;
    }
    c
}

/// What is advertised while a renderer renders, from what the card offers
pub(crate) fn with_renderer(card: &Caps) -> Caps {
    let mut c = *card;
    if !c.formats[..c.formats_n as usize].contains(&fmt::S16_LE) && (c.formats_n as usize) < c.formats.len() {
        c.formats[c.formats_n as usize] = fmt::S16_LE;
        c.formats_n += 1;
    }
    for r in RENDER_RATES {
        if !c.rates[..c.rates_n as usize].contains(&r) && (c.rates_n as usize) < c.rates.len() {
            c.rates[c.rates_n as usize] = r;
            c.rates_n += 1;
        }
    }
    c.rates[..c.rates_n as usize].sort();
    c.ch_min = c.ch_min.min(2);
    c.ch_max = c.ch_max.max(MAX_CH as u32);
    c.chmaps = [Chmap::default(); 8];
    c.chmaps_n = 0;
    for n in RENDER_MAP_CHANNELS {
        c.chmaps[c.chmaps_n as usize] = render_map(n).unwrap();
        c.chmaps_n += 1;
    }
    c
}

impl Engine {
    /// a renderer renders (Virtual Sound On; a lost one still counts: its
    /// streams stay on its route until it is back or turned off)
    pub(super) fn renders(&self) -> bool {
        self.renderer.as_ref().is_some_and(|r| r.attached)
    }

    /// HDMI plays alongside the renderer (its HELLO or SET said so): a lost renderer too, as
    /// `renders` (its streams play direct meanwhile, on the card anyway)
    pub(super) fn beside(&self) -> bool {
        self.renderer.as_ref().is_some_and(|r| r.attached && r.beside)
    }

    /// what the configured backends offer, as probed (None before a probe found any)
    pub(super) fn card_caps(&self) -> Option<Caps> {
        let c: Caps = rd!(self.sess, card_caps);
        (c.valid != 0).then_some(c)
    }

    /// The card's capabilities as probed, kept, and what follows from them advertised
    pub(super) fn set_card_caps(&mut self, caps: Caps) {
        wr!(self.sess, caps, card_caps);
        self.advertise();
    }

    /// The advertised capabilities: the card's, widened to the renderer's
    /// while one renders. A change made for the renderer is said to the player.
    pub(super) fn advertise(&mut self) {
        let Some(card) = self.card_caps() else { return };
        let vs = self.renders();
        let beside = self.beside();
        let caps = if beside {
            with_card_layouts(&card)
        } else if vs {
            with_renderer(&card)
        } else {
            card
        };
        let was: Caps = rd!(self.sess, caps);
        let said_vs = self.advertised_vs;
        self.advertised_vs = vs;
        self.advertised_beside = beside;
        if was == caps {
            return;
        }
        wr!(self.sess, caps, caps);
        log!(
            "advertising formats {:?}, rates {:?}, channels {}..{}, {} channel maps{}",
            &caps.formats[..caps.formats_n as usize],
            &caps.rates[..caps.rates_n as usize],
            caps.ch_min,
            caps.ch_max,
            caps.chmaps_n,
            if beside {
                " (the card's, in the renderer's order: HDMI plays alongside Virtual Sound)"
            } else if vs {
                " (the renderer's: Virtual Sound renders)"
            } else {
                ""
            }
        );
        // the card's own changes with no renderer are today's: nothing said
        if (vs || said_vs)
            && let Some(r) = self.renderer.as_ref()
        {
            r.caps_moved();
            log!("the advertised capabilities changed for the renderer: a player's open device has the old ones (it reopens)");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(maps: &[&[u32]]) -> Caps {
        let mut c = Caps { valid: 1, ..Default::default() };
        for (k, f) in [fmt::S16_LE, fmt::S24_LE, fmt::S32_LE].into_iter().enumerate() {
            c.formats[k] = f;
        }
        c.formats_n = 3;
        for (k, r) in RENDER_RATES.into_iter().enumerate() {
            c.rates[k] = r;
        }
        c.rates_n = 7;
        (c.ch_min, c.ch_max) = (2, 8);
        for m in maps {
            let mut pos = [0; MAX_CH];
            pos[..m.len()].copy_from_slice(m);
            c.chmaps[c.chmaps_n as usize] = Chmap { n: m.len() as u32, pos };
            c.chmaps_n += 1;
        }
        c
    }

    fn maps(c: &Caps) -> Vec<Vec<u32>> {
        c.chmaps[..c.chmaps_n as usize].iter().map(|m| m.pos[..m.n as usize].to_vec()).collect()
    }

    /// The TV off (no ELD: no maps): under Virtual Sound the renderer's maps,
    /// each a prefix of the order it reads its input in
    #[test]
    fn with_no_maps_from_the_card_the_renderer_s_are_advertised() {
        let c = with_renderer(&card(&[]));
        assert_eq!(
            maps(&c),
            vec![vec![FL, FR], vec![FL, FR, RL, RR], vec![FL, FR, RL, RR, FC], vec![FL, FR, RL, RR, FC, LFE], vec![FL, FR, RL, RR, FC, LFE, SL, SR]]
        );
        assert_eq!((c.ch_min, c.ch_max), (2, 8));
        assert_eq!(&c.rates[..c.rates_n as usize], &RENDER_RATES);
        assert_eq!(c.valid, 1);
    }

    /// A display that offers stereo only, in the CEA order or any other: the
    /// renderer's maps replace them (a CEA 5.1 map would be read wrong by it)
    #[test]
    fn the_card_s_maps_are_replaced_never_merged() {
        let cea51 = [FL, FR, LFE, FC, RL, RR];
        for m in [&[FL, FR][..], &cea51[..]] {
            let c = with_renderer(&card(&[m]));
            assert_eq!(c.chmaps_n, 5);
            assert!(maps(&c).iter().all(|m| RENDER_ORDER.starts_with(m)), "{:?}", maps(&c));
        }
    }

    /// What IEC 61937 passthrough needs is there whatever the card says: S16,
    /// 2 channels at every carrier rate, 8 at 192 kHz; the card's formats kept
    /// (nothing it cannot play once Virtual Sound is off)
    #[test]
    fn passthrough_needs_are_always_advertised() {
        let mut narrow = card(&[]);
        narrow.formats[0] = fmt::S32_LE;
        narrow.formats_n = 1;
        narrow.rates[0] = 48000;
        narrow.rates_n = 1;
        (narrow.ch_min, narrow.ch_max) = (2, 2);
        let c = with_renderer(&narrow);
        assert_eq!(&c.formats[..c.formats_n as usize], &[fmt::S32_LE, fmt::S16_LE]);
        assert_eq!(&c.rates[..c.rates_n as usize], &RENDER_RATES);
        assert_eq!((c.ch_min, c.ch_max), (2, 8));
        // nothing narrower than the card
        let mut wide = card(&[]);
        (wide.ch_min, wide.ch_max) = (1, 8);
        assert_eq!(with_renderer(&wide).ch_min, 1);
    }

    /// HDMI alongside: the card's capabilities as they are (no widening: the player sends what
    /// it sends the card with Virtual Sound off), its layouts in the renderer's order: the AML
    /// card's 2.0, 3.1, 5.1 and 7.1 (FL FR LFE FC RL RR RLC RRC) as the renderer's 2, 6 and 8
    #[test]
    fn alongside_the_card_s_layouts_are_offered_in_the_renderer_s_order() {
        let aml = [&[FL, FR][..], &[FL, FR, LFE, FC], &[FL, FR, LFE, FC, RL, RR], &[FL, FR, LFE, FC, RL, RR, RLC, RRC]];
        let mut narrow = card(&aml);
        (narrow.ch_min, narrow.ch_max) = (2, 8);
        narrow.rates[..2].copy_from_slice(&[44100, 48000]);
        narrow.rates_n = 2;
        let c = with_card_layouts(&narrow);
        assert_eq!(maps(&c), vec![vec![FL, FR], vec![FL, FR, RL, RR, FC, LFE], vec![FL, FR, RL, RR, FC, LFE, SL, SR]]);
        assert_eq!(&c.rates[..c.rates_n as usize], &[44100, 48000], "the card's rates, not widened");
        assert_eq!((&c.formats, c.formats_n, c.ch_min, c.ch_max), (&narrow.formats, narrow.formats_n, 2, 8));
        // no maps (the TV off): none, as with no renderer (stereo)
        assert_eq!(with_card_layouts(&card(&[])).chmaps_n, 0);
    }

    /// The HDMI copy's channels: each of the renderer's maps the player wrote goes on the card's
    /// map of the fewest channels holding it, every channel where the card plays it
    #[test]
    fn the_hdmi_copy_puts_each_channel_where_the_card_plays_it() {
        let aml = card(&[&[FL, FR], &[FL, FR, LFE, FC], &[FL, FR, LFE, FC, RL, RR], &[FL, FR, LFE, FC, RL, RR, RLC, RRC]]);
        let (m, from) = card_map_for(&render_map(6).unwrap(), &aml).unwrap();
        assert_eq!(&m.pos[..6], &[FL, FR, LFE, FC, RL, RR]);
        // the stream FL FR RL RR FC LFE
        assert_eq!(from, vec![Some(0), Some(1), Some(5), Some(4), Some(2), Some(3)]);
        let (m, from) = card_map_for(&render_map(8).unwrap(), &aml).unwrap();
        assert_eq!(&m.pos[..8], &[FL, FR, LFE, FC, RL, RR, RLC, RRC]);
        assert_eq!(from, vec![Some(0), Some(1), Some(5), Some(4), Some(2), Some(3), Some(6), Some(7)]);
        // 5.0 and 4.0 in the renderer's maps: the card's 5.1, its LFE silent
        let (m, from) = card_map_for(&render_map(5).unwrap(), &aml).unwrap();
        assert_eq!((m.n, from[2]), (6, None));
        let (m, from) = card_map_for(&render_map(4).unwrap(), &aml).unwrap();
        assert_eq!((m.n, from), (6, vec![Some(0), Some(1), None, None, Some(2), Some(3)]));
        // stereo: as it is
        assert_eq!(card_map_for(&render_map(2).unwrap(), &aml).unwrap().1, vec![Some(0), Some(1)]);
        // a card with no maps: none (the copy plays as written)
        assert!(card_map_for(&render_map(6).unwrap(), &card(&[])).is_none());
        // the fake card's 7.1 (FL FR FC LFE SL SR RL RR): its own sides, no rear centres
        let fake = card(&[&[FL, FR, FC, LFE, SL, SR, RL, RR]]);
        let (_, from) = card_map_for(&render_map(8).unwrap(), &fake).unwrap();
        assert_eq!(from, vec![Some(0), Some(1), Some(4), Some(5), Some(6), Some(7), Some(2), Some(3)]);
    }

    #[test]
    fn the_renderer_reads_only_its_order_s_prefixes() {
        assert!(render_map(3).is_none() && render_map(7).is_none() && render_map(1).is_none());
        assert_eq!(render_map(6).unwrap().pos[..6], [FL, FR, RL, RR, FC, LFE]);
    }
}
