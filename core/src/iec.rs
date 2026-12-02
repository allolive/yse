// SPDX-License-Identifier: GPL-2.0-or-later
//! IEC 61937 bursts as the player packs them (Kodi's CAEPackIEC61937), and
//! the pause bursts the engine substitutes for silence.
//!
//! Units: frames are ALSA frames of the stream (2 ch x 16 bit for AC-3,
//! E-AC-3 and DTS; 8 ch x 16 bit for TrueHD/MAT and DTS-HD MA), so one IEC
//! 60958 frame pair is 4 bytes and an 8-channel frame carries four.

use crate::shm::codec;

pub const PA: u16 = 0xF872;
pub const PB: u16 = 0x4E1F;

pub const T_NULL: u8 = 0;
pub const T_AC3: u8 = 1;
pub const T_PAUSE: u8 = 3;
pub const T_DTS1: u8 = 11;
pub const T_DTS2: u8 = 12;
pub const T_DTS3: u8 = 13;
pub const T_DTSHD: u8 = 17;
pub const T_EAC3: u8 = 21;
pub const T_TRUEHD: u8 = 22;

fn le16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

/// Pa Pb at the start of these bytes
pub fn sync_at(b: &[u8]) -> bool {
    b.len() >= 4 && le16(b, 0) == PA && le16(b, 2) == PB
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub pc: u16,
    pub pd: u16,
}

impl Header {
    pub fn parse(b: &[u8]) -> Option<Header> {
        if b.len() < 8 || !sync_at(b) {
            return None;
        }
        Some(Header { pc: le16(b, 4), pd: le16(b, 6) })
    }

    pub fn data_type(&self) -> u8 {
        (self.pc & 0x7f) as u8
    }

    pub fn is_data(&self) -> bool {
        !matches!(self.data_type(), T_NULL | T_PAUSE)
    }

    /// payload bytes after the 8-byte header (Pd counts bits for AC-3, DTS
    /// and pause bursts, bytes for E-AC-3, TrueHD and DTS-HD)
    pub fn payload_bytes(&self) -> usize {
        match self.data_type() {
            T_EAC3 | T_TRUEHD | T_DTSHD => self.pd as usize,
            _ => (self.pd as usize).div_ceil(8),
        }
    }

    /// the repetition period in bytes, from the type alone
    pub fn slot_bytes(&self) -> Option<usize> {
        slot_bytes(self.pc)
    }
}

/// the data-burst repetition period in bytes for a Pc word
pub fn slot_bytes(pc: u16) -> Option<usize> {
    let pairs = match (pc & 0x7f) as u8 {
        T_AC3 => 1536,
        T_EAC3 => 6144,
        T_TRUEHD => 15360,
        T_DTS1 => 512,
        T_DTS2 => 1024,
        T_DTS3 => 2048,
        T_DTSHD => {
            let sub = (pc >> 8) & 0x7;
            if sub > 5 {
                return None;
            }
            512usize << sub
        }
        _ => return None,
    };
    Some(pairs * 4)
}

/// Kodi's pause-burst repetition (CAEBitstreamPacker::PackPause): 4 frames
/// for TrueHD and E-AC-3, 3 for the others
pub fn pause_rep(iec_type: u8) -> u32 {
    match iec_type {
        T_TRUEHD | T_EAC3 => 4,
        _ => 3,
    }
}

/// the IEC type family the "Audio Codec" value announces (the low 7 bits of Pc)
pub fn types_for_codec(c: u32) -> &'static [u8] {
    match c {
        codec::DOLBY_DIGITAL => &[T_AC3],
        codec::DD_PLUS => &[T_EAC3],
        codec::TRUEHD => &[T_TRUEHD],
        codec::DTS => &[T_DTS1, T_DTS2, T_DTS3],
        codec::DTS_HD | codec::DTS_HD_MA => &[T_DTSHD, T_DTS1, T_DTS2, T_DTS3],
        _ => &[],
    }
}

/// the burst type to assume before the first data burst arrives
pub fn default_pc_for_codec(c: u32) -> Option<u16> {
    match c {
        codec::DOLBY_DIGITAL => Some(T_AC3 as u16),
        codec::DD_PLUS => Some(T_EAC3 as u16),
        codec::TRUEHD => Some(T_TRUEHD as u16),
        codec::DTS => Some(T_DTS1 as u16),
        // Kodi's DTS-HD MA period at 192 kHz: 2048 frames x 4 = 8192 pairs, subtype 4
        codec::DTS_HD | codec::DTS_HD_MA => Some(T_DTSHD as u16 | (4 << 8)),
        _ => None,
    }
}

/// One pause burst header: Pa Pb Pc=3 Pd=32 (bits), then the gap word.
fn put_pause(dst: &mut [u8], gap: u16) {
    dst[0..2].copy_from_slice(&PA.to_le_bytes());
    dst[2..4].copy_from_slice(&PB.to_le_bytes());
    dst[4..6].copy_from_slice(&(T_PAUSE as u16).to_le_bytes());
    dst[6..8].copy_from_slice(&32u16.to_le_bytes());
    dst[8..10].copy_from_slice(&gap.to_le_bytes());
}

/// Fill `dst` (exactly `frames` frames) with a pause run: a pause burst every
/// `rep` frames, the last one stuffed with zeros to the end. Shorter than one
/// burst, it is zero stuffing (valid after any burst). `gap` goes into the
/// first burst, as Kodi does.
pub fn pause_run(dst: &mut [u8], frames: usize, frame_bytes: usize, rep: usize, gap: u16) {
    let bytes = frames * frame_bytes;
    let dst = &mut dst[..bytes];
    dst.fill(0);
    if frames < rep || rep * frame_bytes < 10 {
        return;
    }
    let bursts = frames / rep;
    for k in 0..bursts {
        put_pause(&mut dst[k * rep * frame_bytes..], if k == 0 { gap } else { 0 });
    }
}

/// The stream families Kodi packs pauses for (CAEBitstreamPacker::PackPause,
/// CAEStreamInfo::GetDuration, AEBitstreamPacker.cpp GetOutputRate and
/// GetOutputChannelMap; CoreELEC/xbmc fc5468cc).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kodi {
    Ac3,
    Eac3,
    TrueHd,
    Dts512,
    Dts1024,
    Dts2048,
    DtsHd,
    DtsHdMa,
}

pub const KODI_MAX_PACKET: usize = 61440; // MAX_IEC61937_PACKET

impl Kodi {
    /// the family a data burst belongs to (DTS-HD MA is the 8-channel one)
    pub fn from_burst(pc: u16, channels: usize) -> Option<Kodi> {
        Some(match (pc & 0x7f) as u8 {
            T_AC3 => Kodi::Ac3,
            T_EAC3 => Kodi::Eac3,
            T_TRUEHD => Kodi::TrueHd,
            T_DTS1 => Kodi::Dts512,
            T_DTS2 => Kodi::Dts1024,
            T_DTS3 => Kodi::Dts2048,
            T_DTSHD if channels >= 8 => Kodi::DtsHdMa,
            T_DTSHD => Kodi::DtsHd,
            _ => return None,
        })
    }

    pub fn channels(self) -> u32 {
        match self {
            Kodi::TrueHd | Kodi::DtsHdMa => 8,
            _ => 2,
        }
    }

    pub fn rep(self) -> u32 {
        match self {
            Kodi::TrueHd | Kodi::Eac3 => 4,
            _ => 3,
        }
    }

    pub fn out_rate(self, sr: u32) -> u32 {
        match self {
            Kodi::Eac3 => sr * 4,
            Kodi::TrueHd => {
                if matches!(sr, 48000 | 96000 | 192000) {
                    192000
                } else {
                    176400
                }
            }
            Kodi::DtsHd | Kodi::DtsHdMa => 192000,
            _ => sr,
        }
    }

    /// pause_burst_ms: GetDuration() into an int (ActiveAEBuffer.h)
    pub fn pause_ms(self, sr: u32) -> u32 {
        let f = sr as f64;
        let ms = match self {
            Kodi::Ac3 => 1536.0 / f * 1000.0,
            Kodi::Eac3 => 6144.0 / f / 4.0 * 1000.0,
            Kodi::TrueHd => 3840.0 / self.out_rate(sr) as f64 * 1000.0,
            Kodi::Dts512 | Kodi::DtsHd | Kodi::DtsHdMa => 512.0 / f * 1000.0,
            Kodi::Dts1024 => 1024.0 / f * 1000.0,
            Kodi::Dts2048 => 2048.0 / f * 1000.0,
        };
        ms as i32 as u32
    }

    /// the codec rate (m_sampleRate) when the stream rate gives it; TrueHD and
    /// DTS-HD carry it in the payload ([`codec_rate_in`])
    pub fn rate_from_stream(self, stream_rate: u32) -> Option<u32> {
        match self {
            Kodi::Ac3 | Kodi::Dts512 | Kodi::Dts1024 | Kodi::Dts2048 => Some(stream_rate),
            Kodi::Eac3 => Some(stream_rate / 4),
            Kodi::TrueHd | Kodi::DtsHd | Kodi::DtsHdMa => None,
        }
    }
}

/// CAEPackIEC61937::PackPause, the same arithmetic: `periods` pause bursts of
/// `rep` frames, Pc 3, Pd 32, the gap word (encodedRate * millis / 1000, in
/// 16 bits) in the first burst only, zeros elsewhere
pub fn kodi_pack_pause(millis: u32, frame_bytes: u32, samplerate: u32, rep: u32, encoded_rate: u32) -> Vec<u8> {
    let period_bytes = (rep * frame_bytes) as usize;
    let period_ms = rep as f64 / samplerate as f64 * 1000.0;
    let mut periods = (millis as f64 / period_ms) as i32;
    let max = (KODI_MAX_PACKET / period_bytes) as i32;
    if periods > max {
        periods = max;
    }
    if periods <= 0 {
        return Vec::new();
    }
    let gap = encoded_rate.wrapping_mul(millis) / 1000;
    let mut v = vec![0u8; periods as usize * period_bytes];
    put_pause(&mut v[..], 0);
    for k in 1..periods as usize {
        let (a, b) = v.split_at_mut(k * period_bytes);
        b[..period_bytes].copy_from_slice(&a[..period_bytes]);
    }
    v[8..10].copy_from_slice(&(gap as u16).to_le_bytes());
    v
}

/// the pause chunk Kodi writes for a family at a codec rate (m_sampleOfSilence)
pub fn kodi_pause_chunk(k: Kodi, codec_rate: u32) -> Vec<u8> {
    kodi_pack_pause(k.pause_ms(codec_rate), k.channels() * 2, k.out_rate(codec_rate), k.rep(), codec_rate)
}

/// the codec rate Kodi's parser reads from the payload of a data burst
/// (AEStreamInfo.cpp): TrueHD from a major sync's rate nibble, DTS-HD from
/// its DTS core header's SFREQ. The payload is little-endian words of
/// big-endian data (PackTrueHD, PackDTSHD SwapEndian).
pub fn codec_rate_in(k: Kodi, payload: &[u8]) -> Option<u32> {
    let byte = |i: usize| payload.get(i ^ 1).copied();
    match k {
        Kodi::TrueHd => {
            let n = payload.len().saturating_sub(8);
            for i in 0..n {
                if byte(i)? == 0xF8 && byte(i + 1)? == 0x72 && byte(i + 2)? == 0x6F && byte(i + 3)? == 0xBA {
                    let r = (byte(i + 4)? & 0xF0) >> 4;
                    if r == 0xF {
                        continue;
                    }
                    return Some(if r & 0x8 != 0 { 44100 } else { 48000 } << (r & 0x7));
                }
            }
            None
        }
        Kodi::DtsHd | Kodi::DtsHdMa => {
            // dtshd_start_code (10 bytes), the size (2), then the DTS frame
            let f = 12;
            if [byte(f)?, byte(f + 1)?, byte(f + 2)?, byte(f + 3)?] != [0x7F, 0xFE, 0x80, 0x01] {
                return None;
            }
            const RATES: [u32; 16] = [0, 8000, 16000, 32000, 64000, 128000, 11025, 22050, 44100, 88200, 176400, 12000, 24000, 48000, 96000, 192000];
            let sf = ((byte(f + 8)? & 0x3C) >> 2) as usize;
            (sf != 0).then_some(RATES[sf])
        }
        _ => None,
    }
}

/// A pause run of exactly `frames` frames built only from what Kodi writes:
/// whole Kodi chunks, then the bursts of a chunk's tail (gap 0), then zero
/// stuffing under one burst. Without a chunk (codec rate not known yet),
/// tail bursts only. Returns the frames written as whole chunks.
pub fn kodi_pause_run(dst: &mut [u8], frames: usize, frame_bytes: usize, rep: usize, chunk: Option<&[u8]>) -> usize {
    let mut at = 0usize;
    if let Some(c) = chunk {
        let cf = c.len() / frame_bytes;
        if cf > 0 {
            while frames - at >= cf {
                dst[at * frame_bytes..(at + cf) * frame_bytes].copy_from_slice(c);
                at += cf;
            }
        }
    }
    pause_run(&mut dst[at * frame_bytes..], frames - at, frame_bytes, rep, 0);
    at
}

/// A check of a byte stream's burst structure, used by the tests on what
/// the fake backend received: every burst starts with Pa Pb at a frame
/// start, no burst starts inside another's header and payload, nothing but
/// zeros lies between bursts, and no stretch without a burst is longer than
/// the stuffing a burst may carry.
#[derive(Debug, Default, Clone)]
pub struct Structure {
    pub data_bursts: u64,
    pub pause_bursts: u64,
    pub garbage_bytes: u64,
    pub overlaps: u64,
    /// the longest distance between two burst starts beyond what the earlier
    /// burst's slot (data) or two pause periods (pause) allow, in frames
    pub worst_gap_excess: i64,
    pub gaps_over: u64,
    pub leading_zero_frames: u64,
    pub trailing_zero_frames: u64,
    /// (offset in frames, header) of every data burst
    pub data: Vec<(u64, Header)>,
}

pub fn check_structure(b: &[u8], frame_bytes: usize, pause_rep_frames: u64) -> Structure {
    let mut s = Structure::default();
    let nframes = b.len() / frame_bytes;
    let mut f = 0usize;
    let mut last: Option<(u64, Header)> = None;
    let mut busy_until = 0usize; // byte offset where the current burst's payload ends
    while f < nframes {
        let off = f * frame_bytes;
        if let Some(h) = Header::parse(&b[off..]) {
            if off < busy_until {
                s.overlaps += 1;
            }
            if let Some((p, ph)) = last {
                let allowed = if ph.is_data() {
                    ph.slot_bytes().map(|x| x / frame_bytes).unwrap_or(0) as i64 + pause_rep_frames as i64 - 1
                } else {
                    2 * pause_rep_frames as i64 - 1
                };
                let excess = (f as i64 - p as i64) - allowed;
                if excess > 0 {
                    s.gaps_over += 1;
                }
                s.worst_gap_excess = s.worst_gap_excess.max(excess);
            } else {
                s.leading_zero_frames = f as u64;
            }
            if h.is_data() {
                s.data_bursts += 1;
                s.data.push((f as u64, h));
            } else {
                s.pause_bursts += 1;
            }
            busy_until = off + 8 + h.payload_bytes();
            last = Some((f as u64, h));
            f += 1;
            continue;
        }
        // a header cut off by the end of the capture is not garbage
        let truncated = b.len() - off < 8 && b.len() - off >= 4 && sync_at(&b[off..]);
        if off >= busy_until && !truncated && b[off..off + frame_bytes].iter().any(|&x| x != 0) {
            s.garbage_bytes += frame_bytes as u64;
        }
        f += 1;
    }
    if let Some((p, h)) = last {
        let end = (p as usize * frame_bytes + 8 + h.payload_bytes()).div_ceil(frame_bytes);
        s.trailing_zero_frames = nframes.saturating_sub(end) as u64;
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slots_match_kodis_packer() {
        // CAEPackIEC61937 OUT_FRAMESTOBYTES(*_FRAME_SIZE) and PackDTSHD's periods
        assert_eq!(slot_bytes(T_AC3 as u16), Some(6144));
        assert_eq!(slot_bytes(T_EAC3 as u16), Some(24576));
        assert_eq!(slot_bytes(T_TRUEHD as u16), Some(61440));
        assert_eq!(slot_bytes(T_DTS1 as u16), Some(2048));
        assert_eq!(slot_bytes(T_DTSHD as u16 | 4 << 8), Some(32768));
        assert_eq!(slot_bytes(T_PAUSE as u16), None);
        // MAT: 3840 frames of 8 x 16 bit
        assert_eq!(61440 / 16, 3840);
    }

    #[test]
    fn a_pause_run_is_whole_bursts_with_the_remainder_as_stuffing() {
        for &(frames, fb, rep) in &[(512usize, 4usize, 3usize), (3840, 16, 4), (6144, 4, 4), (1536, 4, 3), (2, 4, 3), (7, 4, 3)] {
            let mut v = vec![0xAAu8; frames * fb];
            pause_run(&mut v, frames, fb, rep, 9);
            let s = check_structure(&v, fb, rep as u64);
            assert_eq!(s.overlaps, 0);
            assert_eq!(s.garbage_bytes, 0);
            assert_eq!(s.gaps_over, 0, "{frames} {fb} {rep}");
            assert_eq!(s.pause_bursts as usize, frames / rep);
            assert_eq!(s.data_bursts, 0);
        }
    }

    /// Kodi's own PackPause bytes (test/kodi_pause_ref.cpp, linked against
    /// AEPackIEC61937.cpp of the built tree): length and CRC-32 of every case
    #[test]
    fn pause_chunks_are_kodis_byte_for_byte() {
        let refs = include_str!("../../test/data/kodi_pause.txt");
        let mut n = 0;
        for line in refs.lines() {
            let w: Vec<&str> = line.split_whitespace().collect();
            let k = match w[0] {
                "ac3" => Kodi::Ac3,
                "eac3" => Kodi::Eac3,
                "truehd" => Kodi::TrueHd,
                "dts512" => Kodi::Dts512,
                "dts1024" => Kodi::Dts1024,
                "dts2048" => Kodi::Dts2048,
                "dtshd" => Kodi::DtsHd,
                "dtshd_ma" => Kodi::DtsHdMa,
                x => panic!("{x}"),
            };
            let sr: u32 = w[1].parse().unwrap();
            let len: usize = w[2].parse().unwrap();
            let crc = u32::from_str_radix(w[3], 16).unwrap();
            let c = kodi_pause_chunk(k, sr);
            assert_eq!(c.len(), len, "{line}");
            let mut x = 0xffff_ffffu32;
            for &b in &c {
                x ^= b as u32;
                for _ in 0..8 {
                    x = if x & 1 != 0 { 0xEDB8_8320 ^ (x >> 1) } else { x >> 1 };
                }
            }
            assert_eq!(!x, crc, "{line}");
            n += 1;
        }
        assert_eq!(n, 52);
    }

    #[test]
    fn the_codec_rate_comes_from_the_payload_as_kodi_reads_it() {
        // a TrueHD major sync at 96 kHz (rate 1), stored as swapped words
        let mut p = vec![0u8; 64];
        p[16..22].copy_from_slice(&[0x72, 0xF8, 0xBA, 0x6F, 0x00, 0x10]);
        assert_eq!(codec_rate_in(Kodi::TrueHd, &p), Some(96000));
        p[21] = 0x80; // 44.1 kHz
        assert_eq!(codec_rate_in(Kodi::TrueHd, &p), Some(44100));
        // a DTS core at 48 kHz (SFREQ 13) after the DTS-HD prefix
        let mut d = vec![0u8; 64];
        d[12..16].copy_from_slice(&[0xFE, 0x7F, 0x01, 0x80]);
        d[21] = 13 << 2;
        assert_eq!(codec_rate_in(Kodi::DtsHdMa, &d), Some(48000));
        assert_eq!(Kodi::Eac3.rate_from_stream(192000), Some(48000));
    }

    #[test]
    fn a_kodi_pause_run_is_whole_chunks_then_a_chunks_tail() {
        let c = kodi_pause_chunk(Kodi::Dts512, 48000); // 480 frames
        let mut v = vec![0xAAu8; 1000 * 4];
        let whole = kodi_pause_run(&mut v, 1000, 4, 3, Some(&c));
        assert_eq!(whole, 960);
        assert_eq!(&v[..1920], &c[..]);
        assert_eq!(&v[1920..3840], &c[..]);
        let s = check_structure(&v, 4, 3);
        assert_eq!((s.overlaps, s.garbage_bytes, s.gaps_over), (0, 0, 0));
        // the tail bursts carry gap 0, as every burst after a chunk's first
        assert_eq!(&v[3840 + 8..3840 + 10], &[0, 0]);
    }

    #[test]
    fn a_header_cut_by_the_end_of_the_capture_is_not_garbage() {
        let mut v = vec![0u8; 12 * 4];
        pause_run(&mut v, 12, 4, 3, 0);
        let s = check_structure(&v[..10 * 4], 4, 3); // ends one frame into the fourth burst
        assert_eq!((s.garbage_bytes, s.pause_bursts), (0, 3));
        let mut g = vec![0u8; 14 * 4];
        pause_run(&mut g, 14, 4, 3, 0); // the last burst at frame 9 is stuffed to frame 13
        g[13 * 4] = 1; // a stray byte in its stuffing is
        assert_eq!(check_structure(&g, 4, 3).garbage_bytes, 4);
    }

    #[test]
    fn payload_units_follow_the_type() {
        let ac3 = Header { pc: 1, pd: 1792 * 8 };
        assert_eq!(ac3.payload_bytes(), 1792);
        let mat = Header { pc: 22, pd: 61424 };
        assert_eq!(mat.payload_bytes(), 61424);
        let pause = Header { pc: 3, pd: 32 };
        assert_eq!(pause.payload_bytes(), 4);
    }
}
