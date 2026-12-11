// SPDX-License-Identifier: GPL-2.0-or-later
/* prints the layout of yse_shm.h, one "struct.field offset" or "struct size"
 * per line; core/tests/layout.rs compares the Rust mirror against it */
#include <stddef.h>
#include <stdio.h>
#include "yse_shm.h"

#define SZ(s) printf(#s " %zu\n", sizeof(struct s))
#define OF(s, f) printf(#s "." #f " %zu\n", offsetof(struct s, f))

int main(void)
{
	SZ(yse_latch); OF(yse_latch, kind); OF(yse_latch, gen); OF(yse_latch, wpos); OF(yse_latch, hide); OF(yse_latch, insert); OF(yse_latch, keep);
	SZ(yse_timeline); OF(yse_timeline, seq); OF(yse_timeline, running); OF(yse_timeline, gen);
	OF(yse_timeline, latch_applied); OF(yse_timeline, x0); OF(yse_timeline, t0_ns); OF(yse_timeline, ns_per_frame_q32);
	OF(yse_timeline, e); OF(yse_timeline, c_e); OF(yse_timeline, e_client); OF(yse_timeline, pub_ns); OF(yse_timeline, x_end); OF(yse_timeline, hide_shift);
	OF(yse_timeline, repay_from); OF(yse_timeline, repay_ppb); OF(yse_timeline, repay_left_q32);
	SZ(yse_stream); OF(yse_stream, magic); OF(yse_stream, rate); OF(yse_stream, format); OF(yse_stream, iec);
	OF(yse_stream, codec); OF(yse_stream, aes); OF(yse_stream, chmap_n); OF(yse_stream, chmap); OF(yse_stream, ring_off);
	OF(yse_stream, map_len); OF(yse_stream, client_pid); OF(yse_stream, state); OF(yse_stream, gen); OF(yse_stream, wpos);
	OF(yse_stream, latch_seq); OF(yse_stream, latch); OF(yse_stream, owner); OF(yse_stream, ack_gen);
	OF(yse_stream, latch_done); OF(yse_stream, rpos); OF(yse_stream, hide_next); OF(yse_stream, notified); OF(yse_stream, tl);
	OF(yse_stream, promise_keep); OF(yse_stream, pr_seq); OF(yse_stream, pr_gen); OF(yse_stream, pr_wpos); OF(yse_stream, pr_e); OF(yse_stream, role); OF(yse_stream, core_waits); OF(yse_stream, tl_latch); OF(yse_stream, tl_b);
	OF(yse_stream, spot_seq); OF(yse_stream, spot_pub_ns); OF(yse_stream, spot_at_ns);
	SZ(yse_kpage); OF(yse_kpage, seq); OF(yse_kpage, flush_gen); OF(yse_kpage, gen); OF(yse_kpage, sync_state);
	OF(yse_kpage, start_seq); OF(yse_kpage, start_kind); OF(yse_kpage, start_frame); OF(yse_kpage, start_grid_ns); OF(yse_kpage, start_period_ns); OF(yse_kpage, start_offset_ns);
	SZ(yse_start_answer); OF(yse_start_answer, seq); OF(yse_start_answer, at_ns); OF(yse_start_answer, leadin_ms); OF(yse_start_answer, leadin_cfg_ms);
	OF(yse_kpage, display_mode); OF(yse_kpage, session_active); OF(yse_kpage, aim_ns); OF(yse_kpage, t_vblank_mono_ns);
	OF(yse_kpage, pts_us); OF(yse_kpage, clock_us); OF(yse_kpage, clock_raw_ns); OF(yse_kpage, clock_speed);
	OF(yse_kpage, pair_mono_ns); OF(yse_kpage, pair_raw_ns); OF(yse_kpage, err_k_us); OF(yse_kpage, pub_count);
	SZ(yse_caps); OF(yse_caps, formats_n); OF(yse_caps, formats); OF(yse_caps, rates_n); OF(yse_caps, rates);
	OF(yse_caps, ch_min); OF(yse_caps, ch_max); OF(yse_caps, chmaps_n); OF(yse_caps, chmaps);
	SZ(yse_probe);
	SZ(yse_backend); OF(yse_backend, req_seq); OF(yse_backend, req_op); OF(yse_backend, pcm); OF(yse_backend, format);
	OF(yse_backend, rate); OF(yse_backend, slot_frames); OF(yse_backend, pause_rep_frames); OF(yse_backend, start_frames); OF(yse_backend, low_frames); OF(yse_backend, stream_slot);
	OF(yse_backend, prev_backend); OF(yse_backend, fifo_frames_cfg); OF(yse_backend, chmap_n); OF(yse_backend, chmap);
	OF(yse_backend, ring_off); OF(yse_backend, ring_frames); OF(yse_backend, pad_frames); OF(yse_backend, pad_off);
	OF(yse_backend, ack_seq); OF(yse_backend, status); OF(yse_backend, hstate); OF(yse_backend, fifo_frames);
	OF(yse_backend, probe); OF(yse_backend, core_r); OF(yse_backend, cut_done); OF(yse_backend, pads);
	OF(yse_backend, pad_total); OF(yse_backend, hw_appl); OF(yse_backend, hw_total); OF(yse_backend, hw_ns); OF(yse_backend, hw_core_end); OF(yse_backend, hw_seq); OF(yse_backend, xruns);
	OF(yse_backend, cseq); OF(yse_backend, c_gen); OF(yse_backend, core_w); OF(yse_backend, c_e);
	OF(yse_backend, latch_applied); OF(yse_backend, cut_seq); OF(yse_backend, cut_from); OF(yse_backend, write_closed);
	OF(yse_backend, any_boundary); OF(yse_backend, hide_shift); OF(yse_backend, ub_w); OF(yse_backend, ub);
	OF(yse_backend, ctl_n); OF(yse_backend, aes_set); OF(yse_backend, ctl); OF(yse_backend, aes); OF(yse_backend, fifo_live_mframes);
	OF(yse_backend, hold_seq); OF(yse_backend, hold_on); OF(yse_backend, hold_t_ns); OF(yse_backend, hold_done); OF(yse_backend, hold_cut_lead); OF(yse_backend, hold_lead); OF(yse_backend, hold_replay); OF(yse_backend, hw_frac_mframes); OF(yse_backend, hold_pad); OF(yse_backend, place_seq); OF(yse_backend, place_from); OF(yse_backend, place_at);
	SZ(yse_stream_slot); OF(yse_stream_slot, used); OF(yse_stream_slot, id); OF(yse_stream_slot, owner_req);
	OF(yse_stream_slot, backend); OF(yse_stream_slot, closed); OF(yse_stream_slot, core_tl);
	SZ(yse_session); OF(yse_session, map_len); OF(yse_session, core_beat_ns); OF(yse_session, core_pid);
	OF(yse_session, core_attached); OF(yse_session, takeovers); OF(yse_session, caps); OF(yse_session, streams);
	OF(yse_session, be); OF(yse_session, card_hdmi); OF(yse_session, card_surround71); OF(yse_session, soc_family); OF(yse_session, card_ready); OF(yse_session, delta_seq); OF(yse_session, delta_prev); OF(yse_session, card_caps);
	OF(yse_session, holder_late); OF(yse_session, holder_run); OF(yse_session, core_late); OF(yse_session, core_run);
	OF(yse_session, dry_events); OF(yse_session, dry_frames); OF(yse_session, cover_frames);
	OF(yse_session, holder_late_play_ns); OF(yse_session, late_play_reset); OF(yse_session, render_input_ended); OF(yse_session, core_late_play_ns); OF(yse_session, holder_tick_ns);
	SZ(yse_msg); OF(yse_msg, a); OF(yse_msg, b); OF(yse_msg, caps);
	SZ(yse_render); OF(yse_render, floor_us); OF(yse_render, ring_frames); OF(yse_render, ring_off); OF(yse_render, map_len); OF(yse_render, w);
	OF(yse_render, rel); OF(yse_render, cut_seq); OF(yse_render, closed); OF(yse_render, cut_to); OF(yse_render, r);
	OF(yse_render, cut_ack); OF(yse_render, mseq); OF(yse_render, running); OF(yse_render, valid); OF(yse_render, k);
	OF(yse_render, t_k); OF(yse_render, declared_ns); OF(yse_render, rate_ask_ppb); OF(yse_render, rate_applied_ppb);
	OF(yse_render, reland_seq); OF(yse_render, cut_skip); OF(yse_render, reland); OF(yse_render, cut);
	OF(yse_render, resumed_seq); OF(yse_render, stood); OF(yse_render, resumed_t_ns); OF(yse_render, resumed_ns); OF(yse_render, session);
	SZ(yse_cut); OF(yse_cut, seq); OF(yse_cut, skip); OF(yse_cut, to);
	SZ(yse_reland); OF(yse_reland, mark); OF(yse_reland, count); OF(yse_reland, vs_offset_ns); OF(yse_reland, kind);
	SZ(yse_renderer_file); OF(yse_renderer_file, generation); OF(yse_renderer_file, codecs); OF(yse_renderer_file, caps_generation);
	SZ(yse_rmsg); OF(yse_rmsg, codecs); OF(yse_rmsg, slot); OF(yse_rmsg, id); OF(yse_rmsg, vs_offset_ns);
	OF(yse_rmsg, lead_ns); OF(yse_rmsg, declared_ns); OF(yse_rmsg, flags); OF(yse_rmsg, t_ns); OF(yse_rmsg, shift_ns);
	/* the constants the Rust mirror carries too (shm.rs) */
#define K(c) printf(#c " %llu\n", (unsigned long long)(c))
	K(YSE_PROTO); K(YSE_PROTO_RENDERER_MIN); K(YSE_RELANDS); K(YSE_CUTS); K(YSE_MAX_CH); K(YSE_LATCHES); K(YSE_MAX_BACKENDS);
	K(YSE_MAX_STREAMS); K(YSE_UB); K(YSE_PCM_NAME); K(YSE_MAX_CTLS); K(YSE_CTL_NAME); K(YSE_DELTA_MODES);
	K(YSE_RING_BYTES); K(YSE_PAD_HALF); K(YSE_CUT_MARGIN_NS); K(YSE_CUT_SKIP_SAID);
	/* the promise's formula, at a few ticks and rates (shm.rs promise_frames) */
	K(YSE_PROMISE_FRAMES(1000000, 48000)); K(YSE_PROMISE_FRAMES(2000000, 44100)); K(YSE_PROMISE_FRAMES(1500000, 192000)); K(YSE_PROMISE_FRAMES(333333, 32000));
	return 0;
}
