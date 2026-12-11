// SPDX-License-Identifier: GPL-2.0-or-later
//! The Rust mirror of yse_shm.h against the C compiler's layout.
mod common;

use std::collections::HashMap;
use std::mem::{offset_of, size_of};
use yse_core::shm::*;

macro_rules! of {
    ($m:ident, $c:literal, $t:ty, $f:ident) => {
        $m.push((concat!($c, ".", stringify!($f)).to_string(), offset_of!($t, $f)))
    };
    ($m:ident, $c:literal, $t:ty, $f:ident => $cf:literal) => {
        $m.push((concat!($c, ".", $cf).to_string(), offset_of!($t, $f)))
    };
}

#[test]
fn the_rust_mirror_matches_the_c_layout() {
    let out = std::process::Command::new(common::build_dir().join("yse-layout")).output().unwrap();
    let c: HashMap<String, usize> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| {
            let (k, v) = l.rsplit_once(' ').unwrap();
            (k.to_string(), v.parse().unwrap())
        })
        .collect();
    let mut r: Vec<(String, usize)> = vec![
        ("yse_latch".into(), size_of::<Latch>()),
        ("yse_timeline".into(), size_of::<Timeline>()),
        ("yse_stream".into(), size_of::<Stream>()),
        ("yse_kpage".into(), size_of::<KPage>()),
        ("yse_start_answer".into(), size_of::<StartAnswer>()),
        ("yse_caps".into(), size_of::<Caps>()),
        ("yse_probe".into(), size_of::<Probe>()),
        ("yse_backend".into(), size_of::<Backend>()),
        ("yse_stream_slot".into(), size_of::<StreamSlot>()),
        ("yse_session".into(), size_of::<Session>()),
        ("yse_msg".into(), size_of::<Msg>()),
        ("yse_render".into(), size_of::<Render>()),
        ("yse_renderer_file".into(), size_of::<RendererFile>()),
        ("yse_rmsg".into(), size_of::<RMsg>()),
        ("yse_reland".into(), size_of::<Reland>()),
    ];
    of!(r, "yse_latch", Latch, kind);
    of!(r, "yse_latch", Latch, generation => "gen");
    of!(r, "yse_latch", Latch, wpos);
    of!(r, "yse_latch", Latch, hide);
    of!(r, "yse_latch", Latch, insert);
    of!(r, "yse_latch", Latch, keep);
    of!(r, "yse_reland", Reland, mark);
    of!(r, "yse_reland", Reland, count);
    of!(r, "yse_reland", Reland, vs_offset_ns);
    of!(r, "yse_reland", Reland, kind);
    for f in ["seq", "running", "gen", "latch_applied", "x0", "t0_ns", "ns_per_frame_q32", "e", "c_e", "e_client", "pub_ns", "x_end", "hide_shift", "repay_from", "repay_ppb", "repay_left_q32"] {
        let o = match f {
            "seq" => offset_of!(Timeline, seq),
            "running" => offset_of!(Timeline, running),
            "gen" => offset_of!(Timeline, generation),
            "latch_applied" => offset_of!(Timeline, latch_applied),
            "x0" => offset_of!(Timeline, x0),
            "t0_ns" => offset_of!(Timeline, t0_ns),
            "ns_per_frame_q32" => offset_of!(Timeline, ns_per_frame_q32),
            "e" => offset_of!(Timeline, e),
            "c_e" => offset_of!(Timeline, c_e),
            "e_client" => offset_of!(Timeline, e_client),
            "pub_ns" => offset_of!(Timeline, pub_ns),
            "hide_shift" => offset_of!(Timeline, hide_shift),
            "repay_from" => offset_of!(Timeline, repay_from),
            "repay_ppb" => offset_of!(Timeline, repay_ppb),
            "repay_left_q32" => offset_of!(Timeline, repay_left_q32),
            _ => offset_of!(Timeline, x_end),
        };
        r.push((format!("yse_timeline.{f}"), o));
    }
    of!(r, "yse_stream", Stream, magic);
    of!(r, "yse_stream", Stream, rate);
    of!(r, "yse_stream", Stream, format);
    of!(r, "yse_stream", Stream, iec);
    of!(r, "yse_stream", Stream, codec);
    of!(r, "yse_stream", Stream, aes);
    of!(r, "yse_stream", Stream, chmap_n);
    of!(r, "yse_stream", Stream, chmap);
    of!(r, "yse_stream", Stream, ring_off);
    of!(r, "yse_stream", Stream, map_len);
    of!(r, "yse_stream", Stream, client_pid);
    of!(r, "yse_stream", Stream, state);
    of!(r, "yse_stream", Stream, generation => "gen");
    of!(r, "yse_stream", Stream, wpos);
    of!(r, "yse_stream", Stream, latch_seq);
    of!(r, "yse_stream", Stream, latch);
    of!(r, "yse_stream", Stream, owner);
    of!(r, "yse_stream", Stream, ack_gen);
    of!(r, "yse_stream", Stream, latch_done);
    of!(r, "yse_stream", Stream, rpos);
    of!(r, "yse_stream", Stream, hide_next);
    of!(r, "yse_stream", Stream, notified);
    of!(r, "yse_stream", Stream, tl);
    of!(r, "yse_stream", Stream, promise_keep);
    of!(r, "yse_stream", Stream, pr_seq);
    of!(r, "yse_stream", Stream, pr_gen);
    of!(r, "yse_stream", Stream, pr_wpos);
    of!(r, "yse_stream", Stream, pr_e);
    of!(r, "yse_stream", Stream, role);
    of!(r, "yse_stream", Stream, core_waits);
    of!(r, "yse_stream", Stream, tl_latch);
    of!(r, "yse_stream", Stream, tl_b);
    of!(r, "yse_stream", Stream, spot_seq);
    of!(r, "yse_stream", Stream, spot_pub_ns);
    of!(r, "yse_stream", Stream, spot_at_ns);
    of!(r, "yse_kpage", KPage, seq);
    of!(r, "yse_kpage", KPage, flush_gen);
    of!(r, "yse_kpage", KPage, generation => "gen");
    of!(r, "yse_kpage", KPage, sync_state);
    of!(r, "yse_kpage", KPage, display_mode);
    of!(r, "yse_kpage", KPage, session_active);
    of!(r, "yse_kpage", KPage, aim_ns);
    of!(r, "yse_kpage", KPage, t_vblank_mono_ns);
    of!(r, "yse_kpage", KPage, pts_us);
    of!(r, "yse_kpage", KPage, clock_us);
    of!(r, "yse_kpage", KPage, clock_raw_ns);
    of!(r, "yse_kpage", KPage, clock_speed);
    of!(r, "yse_kpage", KPage, pair_mono_ns);
    of!(r, "yse_kpage", KPage, pair_raw_ns);
    of!(r, "yse_kpage", KPage, err_k_us);
    of!(r, "yse_kpage", KPage, pub_count);
    of!(r, "yse_kpage", KPage, start_seq);
    of!(r, "yse_kpage", KPage, start_kind);
    of!(r, "yse_kpage", KPage, start_frame);
    of!(r, "yse_kpage", KPage, start_grid_ns);
    of!(r, "yse_kpage", KPage, start_period_ns);
    of!(r, "yse_kpage", KPage, start_offset_ns);
    of!(r, "yse_start_answer", StartAnswer, seq);
    of!(r, "yse_start_answer", StartAnswer, at_ns);
    of!(r, "yse_start_answer", StartAnswer, leadin_ms);
    of!(r, "yse_start_answer", StartAnswer, leadin_cfg_ms);
    of!(r, "yse_caps", Caps, formats_n);
    of!(r, "yse_caps", Caps, formats);
    of!(r, "yse_caps", Caps, rates_n);
    of!(r, "yse_caps", Caps, rates);
    of!(r, "yse_caps", Caps, ch_min);
    of!(r, "yse_caps", Caps, ch_max);
    of!(r, "yse_caps", Caps, chmaps_n);
    of!(r, "yse_caps", Caps, chmaps);
    for (n, o) in [
        ("req_seq", offset_of!(Backend, req_seq)),
        ("req_op", offset_of!(Backend, req_op)),
        ("pcm", offset_of!(Backend, pcm)),
        ("format", offset_of!(Backend, format)),
        ("rate", offset_of!(Backend, rate)),
        ("slot_frames", offset_of!(Backend, slot_frames)),
        ("pause_rep_frames", offset_of!(Backend, pause_rep_frames)),
        ("start_frames", offset_of!(Backend, start_frames)),
        ("low_frames", offset_of!(Backend, low_frames)),
        ("stream_slot", offset_of!(Backend, stream_slot)),
        ("prev_backend", offset_of!(Backend, prev_backend)),
        ("fifo_frames_cfg", offset_of!(Backend, fifo_frames_cfg)),
        ("chmap_n", offset_of!(Backend, chmap_n)),
        ("chmap", offset_of!(Backend, chmap)),
        ("ring_off", offset_of!(Backend, ring_off)),
        ("ring_frames", offset_of!(Backend, ring_frames)),
        ("pad_frames", offset_of!(Backend, pad_frames)),
        ("pad_off", offset_of!(Backend, pad_off)),
        ("ack_seq", offset_of!(Backend, ack_seq)),
        ("status", offset_of!(Backend, status)),
        ("hstate", offset_of!(Backend, hstate)),
        ("fifo_frames", offset_of!(Backend, fifo_frames)),
        ("probe", offset_of!(Backend, probe)),
        ("core_r", offset_of!(Backend, core_r)),
        ("cut_done", offset_of!(Backend, cut_done)),
        ("pads", offset_of!(Backend, pads)),
        ("pad_total", offset_of!(Backend, pad_total)),
        ("hw_appl", offset_of!(Backend, hw_appl)),
        ("hw_total", offset_of!(Backend, hw_total)),
        ("hw_ns", offset_of!(Backend, hw_ns)),
        ("hw_core_end", offset_of!(Backend, hw_core_end)),
        ("hw_seq", offset_of!(Backend, hw_seq)),
        ("xruns", offset_of!(Backend, xruns)),
        ("cseq", offset_of!(Backend, cseq)),
        ("c_gen", offset_of!(Backend, c_gen)),
        ("core_w", offset_of!(Backend, core_w)),
        ("c_e", offset_of!(Backend, c_e)),
        ("latch_applied", offset_of!(Backend, latch_applied)),
        ("cut_seq", offset_of!(Backend, cut_seq)),
        ("cut_from", offset_of!(Backend, cut_from)),
        ("write_closed", offset_of!(Backend, write_closed)),
        ("any_boundary", offset_of!(Backend, any_boundary)),
        ("hide_shift", offset_of!(Backend, hide_shift)),
        ("ub_w", offset_of!(Backend, ub_w)),
        ("ub", offset_of!(Backend, ub)),
        ("ctl_n", offset_of!(Backend, ctl_n)),
        ("aes_set", offset_of!(Backend, aes_set)),
        ("ctl", offset_of!(Backend, ctl)),
        ("aes", offset_of!(Backend, aes)),
        ("fifo_live_mframes", offset_of!(Backend, fifo_live_mframes)),
        ("hold_seq", offset_of!(Backend, hold_seq)),
        ("hold_on", offset_of!(Backend, hold_on)),
        ("hold_t_ns", offset_of!(Backend, hold_t_ns)),
        ("hold_done", offset_of!(Backend, hold_done)),
        ("hold_cut_lead", offset_of!(Backend, hold_cut_lead)),
        ("hold_lead", offset_of!(Backend, hold_lead)),
        ("hold_replay", offset_of!(Backend, hold_replay)),
        ("hw_frac_mframes", offset_of!(Backend, hw_frac_mframes)),
        ("hold_pad", offset_of!(Backend, hold_pad)),
        ("place_seq", offset_of!(Backend, place_seq)),
        ("place_from", offset_of!(Backend, place_from)),
        ("place_at", offset_of!(Backend, place_at)),
    ] {
        r.push((format!("yse_backend.{n}"), o));
    }
    of!(r, "yse_stream_slot", StreamSlot, used);
    of!(r, "yse_stream_slot", StreamSlot, id);
    of!(r, "yse_stream_slot", StreamSlot, owner_req);
    of!(r, "yse_stream_slot", StreamSlot, backend);
    of!(r, "yse_stream_slot", StreamSlot, closed);
    of!(r, "yse_stream_slot", StreamSlot, core_tl);
    of!(r, "yse_session", Session, map_len);
    of!(r, "yse_session", Session, core_beat_ns);
    of!(r, "yse_session", Session, core_pid);
    of!(r, "yse_session", Session, core_attached);
    of!(r, "yse_session", Session, takeovers);
    of!(r, "yse_session", Session, caps);
    of!(r, "yse_session", Session, streams);
    of!(r, "yse_session", Session, be);
    of!(r, "yse_session", Session, card_hdmi);
    of!(r, "yse_session", Session, card_surround71);
    of!(r, "yse_session", Session, soc_family);
    of!(r, "yse_session", Session, card_ready);
    of!(r, "yse_session", Session, delta_seq);
    of!(r, "yse_session", Session, delta_prev);
    of!(r, "yse_session", Session, card_caps);
    of!(r, "yse_session", Session, holder_late);
    of!(r, "yse_session", Session, holder_run);
    of!(r, "yse_session", Session, core_late);
    of!(r, "yse_session", Session, core_run);
    of!(r, "yse_session", Session, dry_events);
    of!(r, "yse_session", Session, dry_frames);
    of!(r, "yse_session", Session, cover_frames);
    of!(r, "yse_session", Session, holder_late_play_ns);
    of!(r, "yse_session", Session, late_play_reset);
    of!(r, "yse_session", Session, render_input_ended);
    of!(r, "yse_session", Session, core_late_play_ns);
    of!(r, "yse_session", Session, holder_tick_ns);
    of!(r, "yse_msg", Msg, a);
    of!(r, "yse_msg", Msg, b);
    of!(r, "yse_msg", Msg, caps);
    for f in ["floor_us", "ring_frames", "ring_off", "map_len", "w", "rel", "cut_seq", "closed", "cut_to", "r", "cut_ack", "mseq", "running", "valid", "k", "t_k", "declared_ns", "rate_ask_ppb", "rate_applied_ppb", "reland_seq", "cut_skip", "reland", "cut", "resumed_seq", "stood", "resumed_t_ns", "resumed_ns", "session"] {
        let o = match f {
            "ring_frames" => offset_of!(Render, ring_frames),
            "ring_off" => offset_of!(Render, ring_off),
            "map_len" => offset_of!(Render, map_len),
            "w" => offset_of!(Render, w),
            "rel" => offset_of!(Render, rel),
            "cut_seq" => offset_of!(Render, cut_seq),
            "closed" => offset_of!(Render, closed),
            "cut_to" => offset_of!(Render, cut_to),
            "r" => offset_of!(Render, r),
            "floor_us" => offset_of!(Render, floor_us),
            "cut_ack" => offset_of!(Render, cut_ack),
            "mseq" => offset_of!(Render, mseq),
            "running" => offset_of!(Render, running),
            "valid" => offset_of!(Render, valid),
            "k" => offset_of!(Render, k),
            "t_k" => offset_of!(Render, t_k),
            "rate_ask_ppb" => offset_of!(Render, rate_ask_ppb),
            "rate_applied_ppb" => offset_of!(Render, rate_applied_ppb),
            "reland_seq" => offset_of!(Render, reland_seq),
            "reland" => offset_of!(Render, reland),
            "cut_skip" => offset_of!(Render, cut_skip),
            "cut" => offset_of!(Render, cut),
            "resumed_seq" => offset_of!(Render, resumed_seq),
            "stood" => offset_of!(Render, stood),
            "resumed_t_ns" => offset_of!(Render, resumed_t_ns),
            "resumed_ns" => offset_of!(Render, resumed_ns),
            "session" => offset_of!(Render, session),
            _ => offset_of!(Render, declared_ns),
        };
        r.push((format!("yse_render.{f}"), o));
    }
    r.push(("yse_cut".into(), size_of::<CutRec>()));
    of!(r, "yse_cut", CutRec, seq);
    of!(r, "yse_cut", CutRec, skip);
    of!(r, "yse_cut", CutRec, to);
    of!(r, "yse_renderer_file", RendererFile, generation);
    of!(r, "yse_renderer_file", RendererFile, codecs);
    of!(r, "yse_renderer_file", RendererFile, caps_generation);
    of!(r, "yse_rmsg", RMsg, codecs);
    of!(r, "yse_rmsg", RMsg, slot);
    of!(r, "yse_rmsg", RMsg, id);
    of!(r, "yse_rmsg", RMsg, vs_offset_ns);
    of!(r, "yse_rmsg", RMsg, lead_ns);
    of!(r, "yse_rmsg", RMsg, declared_ns);
    of!(r, "yse_rmsg", RMsg, flags);
    // PAUSE and RESUME: t_ns where HELLO's offset is, shift_ns where its lead is
    of!(r, "yse_rmsg", RMsg, vs_offset_ns => "t_ns");
    of!(r, "yse_rmsg", RMsg, lead_ns => "shift_ns");
    // the constants the two carry (a value hand-copied in each, held equal here)
    for (k, v) in [
        ("YSE_PROTO", PROTO as usize),
        ("YSE_PROTO_RENDERER_MIN", PROTO_RENDERER_MIN as usize),
        ("YSE_RELANDS", RELANDS),
        ("YSE_CUTS", CUTS),
        ("YSE_MAX_CH", MAX_CH),
        ("YSE_LATCHES", LATCHES),
        ("YSE_MAX_BACKENDS", MAX_BACKENDS),
        ("YSE_MAX_STREAMS", MAX_STREAMS),
        ("YSE_UB", UB),
        ("YSE_PCM_NAME", PCM_NAME),
        ("YSE_MAX_CTLS", MAX_CTLS),
        ("YSE_CTL_NAME", CTL_NAME),
        ("YSE_DELTA_MODES", DELTA_MODES),
        ("YSE_RING_BYTES", YSE_RING_BYTES as usize),
        ("YSE_PAD_HALF", YSE_PAD_HALF as usize),
        ("YSE_CUT_MARGIN_NS", CUT_MARGIN_NS as usize),
        ("YSE_CUT_SKIP_SAID", CUT_SKIP_SAID as usize),
        // the promise: one formula in each, held equal (the holder pads to it, the core keeps it)
        ("YSE_PROMISE_FRAMES(1000000, 48000)", promise_frames(1_000_000, 48000) as usize),
        ("YSE_PROMISE_FRAMES(2000000, 44100)", promise_frames(2_000_000, 44100) as usize),
        ("YSE_PROMISE_FRAMES(1500000, 192000)", promise_frames(1_500_000, 192000) as usize),
        ("YSE_PROMISE_FRAMES(333333, 32000)", promise_frames(333_333, 32000) as usize),
    ] {
        r.push((k.to_string(), v));
    }
    let mut bad = Vec::new();
    for (k, v) in &r {
        match c.get(k) {
            Some(cv) if cv == v => {}
            other => bad.push(format!("{k}: rust {v}, c {other:?}")),
        }
    }
    assert!(c.len() == r.len(), "C prints {} entries, Rust checks {}", c.len(), r.len());
    assert!(bad.is_empty(), "{bad:#?}");
}
