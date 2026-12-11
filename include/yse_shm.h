// SPDX-License-Identifier: GPL-2.0-or-later
/* yacer sync engine: shared memory and socket protocol.
 *
 * One definition for the three parties:
 *   plugin  pcm_yse (C, inside the player's process)
 *   holder  yse-holder (C): owns the backend PCMs, publishes the timeline
 *   core    yse-core (Rust): routing, bitstream handling, landing; it mirrors
 *           these structs in core/src/shm.rs and a test checks the layout
 *
 * Clock: CLOCK_MONOTONIC_RAW everywhere.
 *
 * Positions:
 *   client frames  counted by the plugin since its last prepare ("gen")
 *   stream frames  ("S") every frame put on the backends for one plugin
 *                  stream, in output order, whatever backend carried it;
 *                  holder pads and inserted H count, dropped frames do not
 *
 * The told delay (plugin, every snd_pcm_delay):
 *   X(t)  = x0 + (t - t0) / ns_per_frame        stream frame at the driver point
 *   exact = max(e - X(t), 0) + (wpos - c_e)     frames until frame wpos is there
 *   told  = exact - hide - hide_shift + pending (H and the live re-lands are not told)
 * e and c_e are the end of everything committed and the client frame that
 * follows it; frames still in the plugin ring follow without gaps.
 */
#ifndef YSE_SHM_H
#define YSE_SHM_H

#include <stdint.h>
#ifdef __cplusplus
#include <atomic>
#define YSE_ATOMIC(t) std::atomic<t>
#else
#include <stdatomic.h>
#define YSE_ATOMIC(t) _Atomic t
#endif

/* 3: the render ring's rate (rate_ask_ppb, rate_applied_ppb)
 * 4: the renderer's input made deeper in the pause hold (YSE_RMSG_DEEPEN)
 * 5: the live re-land: a SET that moves vs_offset_ns moves a playing stream's content at once
 *    (yse_timeline.hide_shift, yse_latch.keep, yse_backend.hide_shift, yse_render.reland).
 *    The plugin, the holder and the core are one package and speak YSE_PROTO only (the
 *    newest here). A renderer may speak any proto from YSE_PROTO_RENDERER_MIN (4) to
 *    YSE_PROTO: it is taken, its messages and rings carry its own, and one of 4 re-lands
 *    nothing at a SET (the offset goes in at the next landing, as before 5)
 * 6: the render ring's cut records (yse_render.cut: each cut its own, taken in order) and the
 *    renderer's word on where its held output went on after a RESUME (yse_render.resumed_*).
 *    A renderer of 4 or 5 reads the one cut record (cut_to, cut_skip) and says nothing
 * 7: the timeline's repay (yse_timeline.repay_*): what a repay under way takes off the frames
 *    the player wrote after the timeline was published. The renderer's rings are as in 6 */
#define YSE_PROTO 7
#define YSE_PROTO_RENDERER_MIN 4
#define YSE_RELANDS 16
#define YSE_CUTS 16
#define YSE_MAX_CH 8
#define YSE_LATCHES 16
#define YSE_MAX_BACKENDS 4
#define YSE_MAX_STREAMS 4
#define YSE_UB 256
#define YSE_PCM_NAME 96
#define YSE_MAX_CTLS 4
#define YSE_CTL_NAME 44
#define YSE_DELTA_MODES 16

#define YSE_HOLDER_SOCK_DEFAULT "@yse-holder"

/* per backend in the session: the core ring (1.5 s of 192 kHz x 8 x 32 bit:
 * room for a landing insertion on top of the fill target), then two halves
 * of pad pattern of one MAT slot each */
#define YSE_RING_BYTES (192000u * 32u * 3u / 2u)
#define YSE_PAD_HALF 61440u

/* a cut of the DMA tail keeps this much past the DMA pointer: the DMA moves while the
 * holder rewinds (yse_holder.c cut_dma_to). The core keeps its promises and a re-placement
 * that far ahead too, beyond the holder's tick */
#define YSE_CUT_MARGIN_NS 1000000u
/* how far ahead of the driver point a promise (a carrier's pads a player's next frame cuts
 * back to) still lies so the holder can cut to it: a holder tick and the cut margin, frames
 * rounded up. The holder pads to it (past its start fill), the core keeps it
 * (yse_stream.promise_keep): one formula, the core's mirror shm.rs promise_frames */
#define YSE_PROMISE_FRAMES(tick_ns, rate) \
	((((uint64_t)(tick_ns) + YSE_CUT_MARGIN_NS) * (uint64_t)(rate) + 999999999u) / 1000000000u)

/* IEC958_mode_codec as Kodi's AESinkALSA.h numbers it (the "Audio Codec" items) */
enum yse_codec {
	YSE_CODEC_STEREO_PCM = 0,
	YSE_CODEC_DTS_RAW = 1,
	YSE_CODEC_DOLBY_DIGITAL = 2,
	YSE_CODEC_DTS = 3,
	YSE_CODEC_DD_PLUS = 4,
	YSE_CODEC_DTS_HD = 5,
	YSE_CODEC_MULTI_CHANNEL_LPCM = 6,
	YSE_CODEC_TRUEHD = 7,
	YSE_CODEC_DTS_HD_MA = 8,
	YSE_CODEC_HIGH_SR_STEREO_LPCM = 9,
	YSE_CODEC_COUNT = 10,
	YSE_CODEC_UNKNOWN = 0xffffffffu,
};

/* ------------------------------------------------------------------------
 * The stream page: one per plugin hw_params. The plugin creates it (memfd),
 * the holder and the core map it. Header, then the ring at ring_off.
 */
#define YSE_STREAM_MAGIC 0x31535359u /* "YSS1" */

enum yse_state {
	YSE_ST_SETUP = 0,
	YSE_ST_PREPARED = 1,
	YSE_ST_RUNNING = 2,
	YSE_ST_DRAINING = 3,
	YSE_ST_CLOSED = 4,
	/* snd_pcm_pause(1): nothing more is taken; what is written stays for the
	 * resume (the carrier holds the output meanwhile) */
	YSE_ST_PAUSED = 5,
};

enum yse_latch_kind {
	YSE_LATCH_GEN = 1,   /* prepare: client frames restart at 0; cut what is left */
	YSE_LATCH_FLUSH = 2, /* the player flushed (page): cut the tail before wpos, land H */
	YSE_LATCH_DROP = 3,  /* snd_pcm_drop: cut everything not yet past the driver point */
	YSE_LATCH_LAND = 4,  /* a page generation without a flush: land H, cut nothing */
	YSE_LATCH_SPOT = 5,  /* the timed start (kind SPOT): `insert` frames of the carrier ahead of
			      * the generation's first client frame, so it plays at the instant the
			      * engine answered; H unchanged, nothing cut. Its wpos: that first
			      * client frame (a position latch, as LAND) */
};

enum yse_owner {
	YSE_OWNER_NONE = 0,
	YSE_OWNER_CORE = 1,
	YSE_OWNER_HOLDER = 2,
};

struct yse_latch {
	uint32_t kind;
	uint32_t gen;  /* the prepare generation it belongs to */
	uint64_t wpos; /* first client frame after it */
	int64_t hide;   /* H in force for the told delay from this latch on (frames) */
	int64_t insert; /* frames the consumer inserts before wpos (> 0) or drops from wpos on (< 0):
			 * hide minus the hide before (GEN: hide itself), so the told delay stays continuous */
	/* proto 5: 1 when the latch keeps the H in force (a DROP; a LAND in the display mode H was
	 * taken for): the live re-lands' shift stays in force across it. 0: it lands H whole (GEN,
	 * FLUSH: their cut takes the shift; a LAND into another mode: its insertion less the shift
	 * goes in, so H is the latch's after it) */
	uint32_t keep;
	uint32_t _r;
};

struct yse_timeline {
	YSE_ATOMIC(uint32_t) seq; /* seqlock, holder-written */
	uint32_t running;         /* 1: the driver point advances; 2: soft-held, it stands and
				   * the delay counts from it with no pad (no promise is kept) */
	uint32_t gen;             /* the generation c_e counts in */
	uint32_t latch_applied;   /* the newest latch whose H is inside e */
	int64_t x0;               /* stream frame at the driver point at t0 */
	uint64_t t0_ns;
	uint64_t ns_per_frame_q32; /* Q32.32 */
	int64_t e;                /* stream frame just after everything committed */
	uint64_t c_e;             /* client frame that follows e */
	int64_t e_client;         /* stream frame just after the last committed client frame
				   * (e without the carrier pads after it): what a drain waits for */
	uint64_t pub_ns;          /* when the holder published this */
	int64_t x_end;            /* stream frame the driver point stops at, running or not:
				   * past the last frame written to the backend playing, only
				   * its silence fill plays and no frame passes (INT64_MAX: none) */
	/* proto 5: frames the live re-lands moved the content by since the last landing
	 * (positive: later), published with the e and c_e that moved by them, so the told
	 * delay (exact - hide - hide_shift + pending) does not move. 0 from a GEN or FLUSH's
	 * cut on (the latch's H lands whole, once) */
	int64_t hide_shift;
	/* proto 7: a repay under way (the renderer route's release placed late, owed back: the
	 * renderer reads its content faster). x0 counts it up to client frame repay_from (the
	 * player's write position at the publish); the frames written past it are each heard
	 * sooner than their count says, n of them n * r / (1 + r) frames sooner at r =
	 * repay_ppb / 1e9, up to repay_left_q32 (frames, Q32.32) in all: the told delay is that
	 * much shorter. repay_ppb 0: none (every other writer: the holder, the backend route) */
	uint64_t repay_from;
	int64_t repay_ppb;
	uint64_t repay_left_q32;
};

struct yse_stream {
	/* fixed by the plugin before the attach */
	uint32_t magic;
	uint32_t proto;
	uint32_t rate;
	uint32_t channels;
	int32_t format; /* snd_pcm_format_t */
	uint32_t frame_bytes;
	uint32_t ring_frames; /* the ALSA buffer size */
	uint32_t period_frames;
	uint32_t iec;   /* 1: IEC 61937 (AES0 bit 1, non-audio) */
	uint32_t codec; /* enum yse_codec, read from "Audio Codec" at hw_params */
	uint8_t aes[4];
	uint32_t chmap_n; /* set_chmap, before prepare; 0 = none set */
	uint32_t chmap[YSE_MAX_CH];
	uint64_t ring_off;
	uint64_t map_len;
	uint32_t client_pid;
	uint32_t _r0;

	/* plugin-written */
	YSE_ATOMIC(uint32_t) state;
	YSE_ATOMIC(uint32_t) gen;
	YSE_ATOMIC(uint64_t) wpos;
	YSE_ATOMIC(uint32_t) latch_seq;
	uint32_t _r1;
	struct yse_latch latch[YSE_LATCHES];

	/* consumer-written: the core, or the holder while it owns the stream */
	YSE_ATOMIC(uint32_t) owner;
	YSE_ATOMIC(uint32_t) ack_gen;
	YSE_ATOMIC(uint32_t) latch_done;
	uint32_t promise_keep; /* core: frames a promise must still lie ahead of the driver point */
	YSE_ATOMIC(uint64_t) rpos;
	YSE_ATOMIC(int64_t) hide_next; /* the core's H for the next latch */
	YSE_ATOMIC(uint64_t) notified; /* rpos at the last eventfd wakeup */

	/* holder-written */
	struct yse_timeline tl;

	/* plugin-written (seqlock pr_seq): the promise. While every frame written
	 * is committed, the delay tells the player where its next frame goes: the
	 * end pr_e of the timeline it read. Pads the holder adds after that (the
	 * carrier) are cut back to pr_e when the first frames after it arrive, so
	 * every pad is either told or cut. */
	YSE_ATOMIC(uint32_t) pr_seq;
	uint32_t pr_gen;    /* the generation, */
	uint64_t pr_wpos;   /* the client frame after pr_e (the timeline's c_e), */
	int64_t pr_e;       /* and the stream frame it goes at */

	/* fixed by the plugin before the attach */
	uint32_t role; /* enum yse_stream_role: a player's stream, or the renderer's own output */
	/* core-written, every tick, while the core owns the stream: why it takes nothing of
	 * it on purpose (enum yse_core_wait, a bit each), 0 while it takes the stream as it
	 * plays. The plugin's stall bound counts only while it is 0 (or the core does not
	 * own the stream: the holder takes over from a gone core, whatever it said last).
	 * Was reserved (_r3): a core before it leaves 0 */
	YSE_ATOMIC(uint32_t) core_waits;

	/* written with tl, by its writer: the timeline's latch, for a reader
	 * that cannot wait out a write (the core's real-time tick; the plugin
	 * reads tl and waits). Two copies, as the kernel's seqcount_latch_t
	 * (include/linux/seqlock.h, raw_write_seqcount_latch): tl_latch odd
	 * while tl is written (tl_b holds the timeline before), even while
	 * tl_b is (tl holds the new one). A reader takes the copy tl_latch & 1
	 * names and retries only if tl_latch moved meanwhile: a writer stopped
	 * inside a write leaves the other copy whole, the timeline one publish
	 * older (its pub_ns says when). No proto of its own: the fields lie in
	 * the page before ring_off (sizeof under 4096, ring_off page-aligned),
	 * zero in a page a plugin before them maps, and a writer before them
	 * leaves tl_latch 0, which names tl: read under tl's seqlock as well,
	 * that is the read before the latch */
	YSE_ATOMIC(uint32_t) tl_latch;
	uint32_t _r4;
	struct yse_timeline tl_b;

	/* core-written: a timed start (the page's start_kind SPOT): the stream's
	 * next content start (the first write of a generation, or the first after
	 * the page's flush mark) is told and placed to play at spot_at_ns
	 * (CLOCK_MONOTONIC_RAW, as the told delay counts: H hidden). Asked at
	 * spot_pub_ns: a content start before it is not this one. A seqlock: spot_seq
	 * 0, a release fence, spot_pub_ns and spot_at_ns, then spot_seq (the request
	 * answered) with release; the reader reads spot_seq (acquire), the fields,
	 * an acquire fence and spot_seq again, the answer whole if both say the same
	 * nonzero seq. The plugin takes it once, with a SPOT latch. In the page before ring_off as
	 * tl_latch is: zero for a core before it */
	YSE_ATOMIC(uint32_t) spot_seq;
	uint32_t _r5;
	uint64_t spot_pub_ns;
	int64_t spot_at_ns;
};

/* ------------------------------------------------------------------------
 * The player page (Kodi's AML writer). Read-only for the plugin
 * (flush and generation marks) and the core (landing). A file the writer
 * creates; the plugin and the core open it by path.
 */
#define YSE_KPAGE_MAGIC 0x31475059u /* "YPG1" */

enum yse_sync_state {
	YSE_SYNC_NONE = 0,
	YSE_SYNC_STARTING = 1,
	YSE_SYNC_SETTLED = 2,
};

struct yse_kpage {
	uint32_t magic;
	uint32_t proto;
	YSE_ATOMIC(uint32_t) seq; /* seqlock */
	uint32_t flush_gen;       /* bumped right after the audio flush returns */
	uint32_t gen;             /* pause/resume, speed, stream change, display reset, discontinuity */
	uint32_t sync_state;      /* enum yse_sync_state */
	uint32_t display_mode;    /* an id per display mode: delta_prev is kept per mode */
	uint32_t session_active;  /* a player session is open: the carrier is held */
	int64_t aim_ns;           /* Kodi's audio delay setting */
	/* the frame named by pts_video and the vblank it started drawing at */
	int64_t t_vblank_mono_ns; /* CLOCK_MONOTONIC */
	int64_t pts_us;
	/* Kodi's master clock, CDVDClock::GetClock at clock_raw_ns */
	int64_t clock_us;
	int64_t clock_raw_ns;
	double clock_speed;
	/* a paired read of both clocks, to bring t_vblank to MONOTONIC_RAW */
	int64_t pair_mono_ns;
	int64_t pair_raw_ns;
	int64_t err_k_us; /* E_k: Kodi's own audio error (logged only) */
	uint64_t pub_count;
	/* proto 2 (128 bytes): the timed start. Outside the seqlock: the writer
	 * sets start_kind and start_frame, then start_seq with release; the core
	 * reads start_seq with acquire, then the two */
	YSE_ATOMIC(uint32_t) start_seq; /* +1 per request (0: never asked) */
	uint32_t start_kind;            /* enum yse_start_kind */
	uint64_t start_frame;           /* UNPAUSE: 0 (the engine's hold point); SPOT: 0, the new stream's first frame */
	/* proto 3 (144 bytes): the display's grid the anchor lands on, written
	 * with start_kind and start_frame, before start_seq */
	int64_t start_grid_ns;   /* G, CLOCK_MONOTONIC_RAW: the clock reading its start value here gives genlock phase 0 */
	int64_t start_period_ns; /* P, the vblank period; 0: no grid */
	/* proto 4 (152 bytes), SPOT: the first frame plays this long after at_ns (the
	 * clock reads its start value at at_ns: the first frame's time is that value
	 * plus this; 0: the first frame is the start value) */
	int64_t start_offset_ns;
};

#define YSE_KPAGE_PROTO_START 2u /* the first page proto with the start fields */
#define YSE_KPAGE_PROTO_GRID 3u  /* and the grid */
#define YSE_KPAGE_PROTO_OFFSET 4u /* and the first frame's offset (SPOT) */

enum yse_start_kind {
	YSE_START_NONE = 0,
	YSE_START_UNPAUSE = 1, /* the hold point plays at at_ns, nothing played again (no lead-in) */
	YSE_START_SPOT = 2,    /* a start (film, seek, saved spot): the new stream's first frame plays
				* at at_ns + start_offset_ns, at_ns the instant the clock reads its start */
};

/* The engine's answer, a file (default /run/yse/start) written whole (tmp +
 * rename): one per start_seq, and one with seq 0 at the core's start that
 * carries the configured lead-in only */
#define YSE_START_MAGIC 0x31545359u /* "YST1" */
#define YSE_START_PROTO 1u
#define YSE_START_FILE_DEFAULT "/run/yse/start"
struct yse_start_answer {
	uint32_t magic;
	uint32_t proto;
	uint32_t seq;           /* the start_seq answered (0: the core's start) */
	uint32_t leadin;        /* client frames replayed before the anchored frame (0: an un-pause replays nothing) */
	int64_t at_ns;          /* CLOCK_MONOTONIC_RAW: the instant the player's clock reads its stop (UNPAUSE) or its start value (SPOT) */
	uint32_t leadin_ms;     /* the lead-in as played */
	uint32_t leadin_cfg_ms; /* the configured lead-in (YSE_LEADIN_MS): how far ahead of a saved spot the player starts its sound */
};

/* ------------------------------------------------------------------------
 * The session: created by the holder (memfd), mapped by the core. It lives
 * as long as the holder, so a restarted core attaches to it as it is.
 */
#define YSE_SESSION_MAGIC 0x53455359u /* "YSES" */

struct yse_caps {
	uint32_t valid;
	uint32_t formats_n;
	int32_t formats[16];
	uint32_t rates_n;
	uint32_t rates[16];
	uint32_t ch_min;
	uint32_t ch_max;
	uint32_t chmaps_n;
	uint32_t _r0;
	struct {
		uint32_t n;
		uint32_t pos[YSE_MAX_CH];
	} chmaps[8];
};

enum yse_be_op {
	YSE_BE_NONE = 0,
	YSE_BE_OPEN = 1,  /* open + hw_params + sw_params + prepare */
	YSE_BE_CLOSE = 2, /* stop and close now */
	YSE_BE_PROBE = 3, /* open, read what it offers, close */
	YSE_BE_ASSIGN = 4, /* a new stream (stream_slot) continues on this running backend */
	YSE_BE_SETPAD = 5, /* take slot_frames, pause_rep_frames, pad_frames, pad_off (the core alternates two halves) */
};

enum yse_be_state {
	YSE_BE_CLOSED = 0,
	YSE_BE_PREPARED = 1,
	YSE_BE_RUNNING = 2,
	YSE_BE_DRAINED = 3, /* write-closed and played out; closed */
	YSE_BE_FAILED = 4,
};

struct yse_probe {
	uint32_t ok;
	uint32_t formats_n;
	int32_t formats[16];
	uint32_t rates_n;
	uint32_t rates[16];
	uint32_t ch_min;
	uint32_t ch_max;
	uint32_t chmaps_n;
	uint32_t _r0;
	struct {
		uint32_t n;
		uint32_t pos[YSE_MAX_CH];
	} chmaps[8];
};

struct yse_backend {
	/* core-written request; the holder acts when req_seq moves */
	YSE_ATOMIC(uint32_t) req_seq;
	uint32_t req_op;
	char pcm[YSE_PCM_NAME];
	int32_t format;
	uint32_t rate;
	uint32_t channels;
	uint32_t frame_bytes;
	uint32_t period_frames;
	uint32_t buffer_frames;
	uint32_t codec;
	uint32_t iec;
	uint32_t slot_frames;   /* IEC: the data-burst period, the holder's pad unit; 0 for PCM */
	uint32_t pause_rep_frames; /* IEC: one pause burst (the pad pattern starts with one); 0 for PCM */
	uint32_t start_frames;  /* the DMA fill the backend starts at and pads refill to */
	uint32_t low_frames;    /* the holder pads under this (core late): its tick and wakeup lateness */
	uint32_t stream_slot;   /* the stream it carries */
	uint32_t prev_backend;  /* backend this one follows in the stream (route change), or ~0 */
	int32_t fifo_frames_cfg; /* -1: read "FRDDR FIFO Bytes" from the card */
	uint32_t chmap_n;
	uint32_t chmap[YSE_MAX_CH];
	uint64_t ring_off;      /* core ring, in the session */
	uint32_t ring_frames;
	uint32_t pad_frames;    /* length of the pad pattern */
	uint64_t pad_off;       /* pad pattern: whole pause bursts (IEC) or zeros (PCM) */

	/* holder-written status */
	YSE_ATOMIC(uint32_t) ack_seq;
	int32_t status; /* 0 or -errno for the last request */
	YSE_ATOMIC(uint32_t) hstate;
	uint32_t fifo_frames;
	struct yse_probe probe;
	YSE_ATOMIC(uint64_t) core_r; /* core frames taken */
	YSE_ATOMIC(uint32_t) cut_done;
	YSE_ATOMIC(uint32_t) hw_seq; /* seqlock over hw_total, hw_ns and hw_frac_mframes */
	YSE_ATOMIC(uint64_t) pads;       /* holder pad units */
	YSE_ATOMIC(uint64_t) pad_total;  /* holder pad frames */
	YSE_ATOMIC(uint64_t) hw_appl;    /* frames committed to the PCM */
	YSE_ATOMIC(uint64_t) hw_total;   /* frames the PCM took (pointer) */
	YSE_ATOMIC(uint64_t) hw_ns;      /* when (RAW) the pointer was hw_total, 0 while stopped */
	YSE_ATOMIC(uint64_t) hw_core_end; /* appl after the last core frame: pads past it are cut or told */
	YSE_ATOMIC(uint64_t) xruns;

	/* core-written ring state (seqlock cseq): the owner writes it */
	YSE_ATOMIC(uint32_t) cseq;
	uint32_t c_gen;
	uint64_t core_w;       /* core frames written */
	uint64_t c_e;          /* client frame after core_w */
	uint32_t latch_applied;
	uint32_t cut_seq;      /* bumped to ask for a tail cut */
	uint64_t cut_from;     /* core position where the frames after the cut begin */
	uint32_t write_closed; /* no frames after core_w: play out, then close */
	uint32_t any_boundary; /* PCM: every frame is a unit boundary */
	int64_t hide_shift;    /* proto 5: the timeline's hide_shift with this commit (the holder publishes it) */
	/* unit starts (core positions), so a cut never breaks a burst */
	YSE_ATOMIC(uint64_t) ub_w;
	uint64_t ub[YSE_UB];

	/* core-written with an OPEN: the card's controls set before the prepare,
	 * in order (Kodi's aml_configure_simple_control: the HDMI TX source and
	 * the codec, which auge applies only at prepare), and the IEC958 channel
	 * status the card's alsa configuration hooks onto its hdmi device */
	uint32_t ctl_n;
	uint32_t aes_set; /* 1: write aes to "IEC958 Playback Default" */
	struct {
		char name[YSE_CTL_NAME];
		uint32_t value;
	} ctl[YSE_MAX_CTLS];
	uint8_t aes[4];
	/* holder-written: the FRDDR FIFO's mean fill (frames x 1000) over the
	 * live readings, 0 while none; the driver point counts it, else fifo_frames */
	YSE_ATOMIC(uint32_t) fifo_live_mframes;

	/* The soft hold: the player's clock stopped (the page's speed-0 publish)
	 * while the player still writes for a while before its snd_pcm_pause.
	 * Core-written: hold_on and hold_t_ns, then hold_seq (release). On: the
	 * holder rewinds the DMA tail to the first unit start past the driver
	 * point, takes the core frames it rewound back into the core ring
	 * (core_r moves back), copies no core frame and plays the carrier until
	 * the release; the frames held are told as lying hold_lead past the
	 * driver point. Off: the first held frame goes at the driver point of
	 * hold_t_ns (the clock's restart) plus hold_lead, so the content keeps
	 * the place on the clock it had at the stop. */
	YSE_ATOMIC(uint32_t) hold_seq;
	uint32_t hold_on;
	uint64_t hold_t_ns; /* RAW: the clock's stop (on) or restart (off) */
	/* holder-written */
	YSE_ATOMIC(uint32_t) hold_done; /* the hold_seq acted on */
	/* core-written with an on: the lead held frames are told with once a cut
	 * took what the stop held (new content, no place on the clock to keep):
	 * the engine's pipeline target, so its release always lands as told */
	uint32_t hold_cut_lead;
	YSE_ATOMIC(int64_t) hold_lead; /* frames from the driver point at the stop to the first held
					* frame, in thousandths (the first frame not heard, to a frame) */
	/* core-written with an off: core frames before the first held frame
	 * played again at the release's place, the held frames after them (the
	 * engine writes 0: an un-pause replays nothing) */
	uint64_t hold_replay;
	/* holder-written with hw_total and hw_ns, under hw_seq: the fraction of a
	 * frame (thousandths, 0 to 1000) the pointer's line (the holder's driver
	 * line, its fit through the pointer's samples) lies past hw_total at
	 * hw_ns. The pointer is an integer: the position it says lies anywhere
	 * in [hw_total, hw_total + 1) */
	YSE_ATOMIC(uint32_t) hw_frac_mframes;
	/* holder-written with hold_lead: frames past hold_lead told while stopped (thousandths):
	 * the latest a release acted on after its restart can place the first held frame, the
	 * core's tick and both daemons' worst wake lateness after the restart, the FIFO and the
	 * rewind's millisecond. Told only: a release places the first held frame hold_lead past
	 * the restart's driver point, later only by as much as it really comes too late for
	 * that, so the delay told while stopped is long by the pad it did not need until the
	 * release, and exact from then on. hold_lead stays what was heard past the stop */
	YSE_ATOMIC(int64_t) hold_pad;
	/* core-written with a commit (under cseq): a placement. The core frame at place_from goes
	 * at DMA frame place_at: the holder takes the core frames before it as they come, then
	 * pads up to place_at, or takes back its own pads past it (never a core frame, never
	 * inside its rewind margin: then the frame goes as early as the DMA allows, said).
	 * place_seq moves with each placement; place_at 0 is none (an open writes it). The frame
	 * lands where the core placed it however many holder ticks pass between the core's read
	 * of the DMA and its commit: a placement told as "after the frames written" moves by each
	 * pad the holder adds in between */
	uint32_t place_seq;
	uint64_t place_from;
	uint64_t place_at;
};

struct yse_stream_slot {
	YSE_ATOMIC(uint32_t) used;  /* holder: a plugin stream is attached */
	uint32_t id;                /* holder: increments per attach */
	YSE_ATOMIC(uint32_t) owner_req; /* core: asks the holder for the stream */
	YSE_ATOMIC(uint32_t) backend;   /* core: the backend that carries it now, or ~0 */
	YSE_ATOMIC(uint32_t) closed;    /* holder: the plugin closed */
	uint32_t _r0;
	/* the stream on the renderer route: the core asks for its timeline (1), the holder
	 * acknowledges at its next publish (2) and publishes no more; the core publishes it
	 * from then (from the renderer's mapping); 0: the holder's */
	YSE_ATOMIC(uint32_t) core_tl;
	uint32_t _r1;
};

/* A tick lateness histogram: bin k counts the ticks at or under
 * yse_lat_edge_us[k] (the last bin: over the one before it). */
#define YSE_LAT_BINS 16
static const uint32_t yse_lat_edge_us[YSE_LAT_BINS] = {
	250, 500, 1000, 1500, 2000, 2500, 3000, 4000, 5000, 6000, 8000, 10000, 15000, 20000, 50000, UINT32_MAX,
};
struct yse_lat {
	YSE_ATOMIC(uint64_t) n;
	YSE_ATOMIC(uint64_t) max_ns;
	YSE_ATOMIC(uint64_t) bin[YSE_LAT_BINS];
};

struct yse_session {
	uint32_t magic;
	uint32_t proto;
	uint64_t map_len;
	YSE_ATOMIC(uint64_t) core_beat_ns;
	YSE_ATOMIC(uint32_t) core_pid;
	YSE_ATOMIC(uint32_t) core_attached;
	YSE_ATOMIC(uint64_t) takeovers; /* times the holder took a stream from a dead core */
	struct yse_caps caps; /* core-written */
	struct yse_stream_slot streams[YSE_MAX_STREAMS];
	struct yse_backend be[YSE_MAX_BACKENDS];
	/* holder-written at start, before the core attaches: the AML card's
	 * hdmi and surround71 PCMs as the card's alsa configuration resolves
	 * them to hw devices ("" when the card has none), and the SoC family id
	 * (Kodi's aml_get_cpufamily_id: /proc/cpuinfo Serial's first byte) */
	char card_hdmi[YSE_PCM_NAME];
	char card_surround71[YSE_PCM_NAME];
	uint32_t soc_family;
	YSE_ATOMIC(uint32_t) card_ready; /* the three above are set */
	/* core-written: the settled picture residual per display mode (delta_prev),
	 * kept here so a restarted core lands with it; stamp 0 =
	 * empty, the oldest stamp is replaced */
	YSE_ATOMIC(uint32_t) delta_seq;
	uint32_t _r2;
	struct yse_delta {
		uint32_t mode;
		uint32_t stamp;
		double delta_ns;
	} delta_prev[YSE_DELTA_MODES];
	/* core-written: what the configured backends offer, as probed (the AML
	 * card's from the HDMI sink's ELD). `caps` is what is advertised: these
	 * while no renderer renders, these with the renderer's layouts while one
	 * does. Kept here so a restarted core advertises from the card's again */
	struct yse_caps card_caps;
	/* The real-time ticks' lateness, each written by the one that ticks: the
	 * holder's and the core's wake lateness (how much longer than a tick
	 * since the last tick started) and each tick's own run. The engine's
	 * lead is sized from the worst measured (yse_lat.max_ns), never less. */
	struct yse_lat holder_late, holder_run, core_late, core_run;
	/* holder-written, per backend, defects only (each said loudly in the
	 * log): a core-owned stream running and the DMA ran dry (frames of the
	 * hardware's silence fill played inside it), and frames of a stream
	 * the holder carried for a gone core (taken unplayed, the carrier
	 * played in their place) */
	YSE_ATOMIC(uint64_t) dry_events[YSE_MAX_BACKENDS];
	YSE_ATOMIC(uint64_t) dry_frames[YSE_MAX_BACKENDS];
	YSE_ATOMIC(uint64_t) cover_frames[YSE_MAX_BACKENDS];
	/* holder-written: its worst wake lateness while a stream the core owns
	 * plays on a started backend (what the lead is sized from: never a tick
	 * at the boot or in the menus with nothing playing), since the core last
	 * asked it back to 0 (late_play_reset moved: a player session's end) */
	YSE_ATOMIC(uint64_t) holder_late_play_ns;
	YSE_ATOMIC(uint32_t) late_play_reset;
	/* core-written: the renderer route's programme has ended, 1 while every player stream on
	 * it is draining with all its frames taken, released to the renderer and read by it. The
	 * renderer's output running dry then is the programme's end (the hardware's silence fill
	 * after its last frame), not a defect; while a player plays (an idle one included) it is */
	YSE_ATOMIC(uint32_t) render_input_ended;
	/* core-written: its worst wake lateness while a stream plays (a player's or the
	 * renderer's, running), back to 0 where it moves late_play_reset: with
	 * holder_late_play_ns, what a pause hold's release is sized from (the holder's
	 * hold_margin), never a tick at the boot or with nothing playing */
	YSE_ATOMIC(uint64_t) core_late_play_ns;
	/* holder-written before the session is handed out: its tick (--tick-us), ns. The core
	 * sizes from it what lands within a holder tick (its targets, the DMA's low mark, the
	 * promise a carrier keeps: YSE_PROMISE_FRAMES), never from a tick of its own */
	uint64_t holder_tick_ns;
	/* core rings and pad patterns follow at be[i].ring_off / pad_off */
};

/* ------------------------------------------------------------------------
 * Socket messages (SOCK_SEQPACKET, fds over SCM_RIGHTS).
 */
enum yse_msg_type {
	YSE_MSG_HELLO = 1,      /* plugin -> holder: reply CAPS or NOTREADY */
	YSE_MSG_CAPS = 2,
	YSE_MSG_NOTREADY = 3,
	YSE_MSG_ATTACH = 4,     /* plugin -> holder, fds: stream memfd, eventfd */
	YSE_MSG_ATTACHED = 5,   /* holder -> plugin: slot */
	YSE_MSG_ERROR = 6,      /* a = -errno */
	YSE_MSG_CORE_HELLO = 7, /* core -> holder: reply SESSION with the session memfd */
	YSE_MSG_SESSION = 8,
	YSE_MSG_STREAM = 9,     /* holder -> core: a = slot, b = id; fds: stream memfd, eventfd */
	YSE_MSG_STREAM_GONE = 10, /* holder -> core: a = slot, b = id */
	YSE_MSG_KICK = 11,      /* core -> holder: a soft hold changed, act now rather than at the next tick */
};

struct yse_msg {
	uint32_t type;
	uint32_t proto;
	int64_t a;
	int64_t b;
	struct yse_caps caps;
};

/* ------------------------------------------------------------------------
 * The renderer link (Virtual Sound). The renderer connects to the
 * core's socket while it renders: that is Virtual Sound On. For each player
 * stream the core sends it a render ring (memfd) holding what the core would
 * have put on a backend: PCM or IEC 61937 in the player's format, landing
 * insertions and cuts included. The renderer reads it like a capture, up to
 * `rel`, which the core advances at the renderer's own output clock, and
 * publishes where a content frame leaves its output (the mapping). The core
 * tells the player its delay from that mapping. The renderer's own output (a
 * YSE PCM with role RENDER) goes to a backend like any stream, never back to
 * the renderer.
 */
#define YSE_RENDER_SOCK_DEFAULT "@yse-render"
#define YSE_RENDER_MAGIC 0x31525259u /* "YRR1" */

/* yse_stream.core_waits */
enum yse_core_wait {
	/* the renderer route held until the renderer says when it plays (its latency
	 * measured): its silence goes, none of the player's content; the player's frames
	 * told played are taken at that pace and dropped, as the landing drops them (the
	 * core's render::Hold: a Virtual Sound On under a bitstream, a seek on the renderer
	 * route, a take-over of an idle player); on the box 3.0 s at an On */
	YSE_WAIT_RENDER_LATENCY = 1u << 0,
};

/* The longest the core waits on purpose (core_waits): its renderer-latency hold ends once
 * the renderer has said nothing for 6 s (core render.rs HOLD_FIRST_MAP_NS, HOLD_MAP_GAP_NS
 * shorter). A wait said for longer is a core's defect: the player's plugin counts its stall
 * bound from there, so no player waits without bound on a word the core never takes back */
#define YSE_CORE_WAIT_MOST_NS 6000000000ull

enum yse_stream_role {
	YSE_ROLE_PLAYER = 0,
	YSE_ROLE_RENDER = 1,
};

/* Proto 5: a record of the render ring's (yse_render.reland): from ring frame `mark` on, the
 * content is fed early by `vs_offset_ns` */
struct yse_reland {
	uint64_t mark;        /* ring (content) frame the change takes effect at */
	int64_t count;        /* LIVE: frames of silence inserted at mark (> 0), or the player's
			       * frames dropped at mark (< 0: the frame at mark is the one after
			       * them); LANDING: frames a LAND inserted (> 0) or dropped (< 0) in
			       * the programme at mark (a cut's landing: 0); START: 0 */
	int64_t vs_offset_ns; /* the offset the content is fed early by from mark on: LIVE, the
			       * SET's; LANDING and START, the one its H realises (to half a frame) */
	uint32_t kind;        /* enum yse_reland_kind */
	uint32_t _r;
};

enum yse_reland_kind {
	YSE_RELAND_LIVE = 1,    /* a SET moved the offset: count frames in or out at mark, 10 ms faded before it (PCM) */
	YSE_RELAND_LANDING = 2, /* a landing (a seek, a generation, a LAND into another mode) from mark on */
	YSE_RELAND_START = 3,   /* the ring's first content (mark 0): the offset the stream carries onto the route */
};

struct yse_render {
	/* fixed by the core */
	uint32_t magic;
	uint32_t proto;
	uint32_t rate;
	uint32_t channels;
	int32_t format; /* snd_pcm_format_t */
	uint32_t frame_bytes;
	uint32_t iec;
	uint32_t codec; /* enum yse_codec */
	uint32_t ring_frames;
	uint32_t slot; /* the player stream's slot and attach id */
	uint32_t stream_id;
	/* core-written, every tick: what the renderer's own output must hold
	 * past its driver point when it writes, so the engine never runs it
	 * dry before its frames reach the DMA (us): the output's FIFO, a core
	 * and a holder tick and the worst lateness of each measured so far. It
	 * only grows. 0: not said (an older core) */
	YSE_ATOMIC(uint32_t) floor_us;
	uint64_t ring_off;
	uint64_t map_len;

	/* core-written */
	YSE_ATOMIC(uint64_t) w;       /* content frames written */
	YSE_ATOMIC(uint64_t) rel;     /* content frames released: read up to here, no further */
	YSE_ATOMIC(uint32_t) cut_seq; /* moved: drop all content before cut_to, in hand too, and read on from cut_to */
	YSE_ATOMIC(uint32_t) closed;  /* the player stream ended: nothing comes after w */
	YSE_ATOMIC(uint64_t) cut_to;

	/* renderer-written */
	YSE_ATOMIC(uint64_t) r;       /* content frames read */
	YSE_ATOMIC(uint32_t) cut_ack; /* the cut_seq the renderer has applied */
	YSE_ATOMIC(uint32_t) mseq;    /* seqlock over the mapping */
	uint32_t running;             /* the output plays: k advances with time from t_k */
	uint32_t valid;               /* a mapping is there */
	int64_t k;                    /* content frame k */
	uint64_t t_k;                 /* leaves the output's driver point at this CLOCK_MONOTONIC_RAW ns */
	int64_t declared_ns;          /* the renderer's latency for this stream's format, before measured */

	/* Proto 3: the renderer's rate. Its output's clock drifts against the
	 * picture (a USB DAC's crystal; an AML route the clock trim does not
	 * reach); the core measures the drift from the mapping and, where its
	 * clock trim cannot move that clock, asks the renderer to play the
	 * content at 1 + ask (parts per billion, positive: faster, the content
	 * heard earlier): it resamples what it renders by that before its output
	 * and says the rate it applies. The mapping stays where content frames
	 * are heard (the resampler's ratio and latency in it). Never asked: as it
	 * is, no resampling at all (on a route the trim reaches the core asks
	 * none: the content bit-exact); once asked the renderer may keep its
	 * resampler for the stream's life, at 1 when asked 0 */
	YSE_ATOMIC(int64_t) rate_ask_ppb;     /* core-written */
	YSE_ATOMIC(int64_t) rate_applied_ppb; /* renderer-written */

	/* Proto 5 (a ring of proto 4 has them too; its renderer does not read them): where the
	 * offset the content is fed early by changes. Core-written: record reland_seq %
	 * YSE_RELANDS whole, then reland_seq (release); before any frame from its mark is
	 * released. The renderer reads reland_seq (acquire), then each record it has not seen,
	 * oldest first, before it reads past the record's mark. A record is overwritten
	 * YSE_RELANDS later only once the renderer's reads (r) are past its mark: the core
	 * waits for that before a live re-land. The reading rules: README.md, "The live re-land" */
	YSE_ATOMIC(uint32_t) reland_seq; /* the newest record, 0: none */
	/* Proto 4 and 5 (a renderer reading the newest cut alone; one of 6 reads `cut`, and the
	 * core writes no cut_skip on its ring).
	 * Core-written before cut_seq (release), with each cut: YSE_CUT_SKIP_SAID | the
	 * frames the release moved on by since the last cut the renderer took (cut_to less the
	 * release at that cut ack: every cut since, untaken, is in it, the record being one), for a
	 * renderer that keeps its latency across a cut (YSE_RFLAG_KEEPS); 0: none kept. One record
	 * for several cuts cannot be read right by a renderer that took one of them and had not
	 * acknowledged it yet when the next came: proto 6 gives each cut its own */
	YSE_ATOMIC(uint32_t) cut_skip;
	struct yse_reland reland[YSE_RELANDS];
	/* Proto 6: each cut's own record, cut `q` at cut[q % YSE_CUTS], written whole before
	 * cut_seq moves to q (release). The renderer takes every cut after the last it
	 * acknowledged, oldest first, each by its record, then acknowledges the newest (cut_ack):
	 * one taken before its acknowledgement and another cut after it read the same either way.
	 * A record is a seqlock: the core stores seq 0, the record, then seq q (release); read
	 * seq, the record, seq again (acquire), and it is cut q's if both say q. One no longer
	 * cut q's (the renderer YSE_CUTS cuts behind: the core told that cut not kept, so it
	 * starts over there): the renderer takes the newest cut alone, not kept.
	 * skip: YSE_CUT_SKIP_SAID | the frames the release moved on by at this cut (to less the
	 * release just before it), for a renderer that keeps its latency across a cut
	 * (YSE_RFLAG_KEEPS), PCM or bitstream; 0: the core keeps no latency across it (the
	 * renderer starts over, its latency measured again). Such a renderer plays silence in
	 * place of everything it held of before the cut, at the same depth, then what it had not
	 * read of the release before it (to - skip - r, its read position before the cut: also
	 * silence), and reads on from to: frame `to` is heard where the frame released first
	 * after the cut would have been, and its mapping's offset (t_k - k npf) moves by -skip
	 * npf, which the core takes into its fit at once */
	struct yse_cut {
		YSE_ATOMIC(uint32_t) seq;
		uint32_t skip;
		uint64_t to;
	} cut[YSE_CUTS];
	/* Proto 6, renderer-written: its held output, on a device of its own (not the engine's,
	 * which the core measures), went on resumed_ns after the instant its RESUME asked (that
	 * instant plus as long as the output paused after the clock's stop; + late, - early),
	 * for the RESUME whose t_ns it echoes in resumed_t_ns: once for each RESUME that no cut
	 * ended. Said before the output goes on and before any mapping published after the
	 * RESUME, as a seqlock: resumed_seq odd while written, even (release) once whole. The
	 * core takes the word whose tag is the instant of the RESUME it sent last (a word of
	 * another release is not this one's), moves the ring's timing by it (the told delay with
	 * it), and owes back what is late, as for a release it measured itself */
	YSE_ATOMIC(uint32_t) resumed_seq;
	/* Core-written, every tick: 1 while the player's session is open and its clock stands
	 * (paused, or opened and not started yet; the player's page: session_active, its clock's
	 * speed 0), 0 while it runs or no session is open (an older core: always 0). A ring with
	 * nothing written while it says 1 is the player's stream waiting for its clock, not a sink
	 * kept open with nothing to play (after a stop: no session): a ring the player opens while
	 * paused (a seek, an audio stream change, Virtual Sound on) reads as both otherwise */
	YSE_ATOMIC(uint32_t) stood;
	int64_t resumed_t_ns;
	int64_t resumed_ns;
	/* Core-written, every tick, while the player's page is there: YSE_SESSION_SAID |
	 * YSE_SESSION_OPEN while the player's session is open (the page's session_active: from
	 * its OnPlay/OnAVStart to its OnStop, a film, music or an add-on's player), YSE_SESSION_SAID
	 * alone while none is; 0: not said (no page read yet, or an older core: the header is
	 * zeroed at the ring's creation and an older one never writes past resumed_ns). Content
	 * on a ring with no session open is the player's own sounds (a menu's click), not a
	 * stream it plays: a renderer with another input of its own keeps that one */
	YSE_ATOMIC(uint32_t) session;
};

/* The renderer's file, read by the player (/run/yse/renderer): created by the
 * core at its start, never removed. codecs = 1 << enum yse_codec for each
 * bitstream the attached renderer decodes, 0 with none attached, and 0 while
 * the HDMI plays alongside it (YSE_RFLAG_BESIDE: the player sends what its own
 * settings say, as with no renderer). The core
 * writes codecs, then the generation (release). caps_generation moves after
 * the session's advertised capabilities changed for the renderer (it came or
 * went, or they changed while it renders): a player that opened its device
 * before has the old ones and reopens it. A player reading the first 16
 * bytes only is unaffected. */
#define YSE_RENDERER_FILE_DEFAULT "/run/yse/renderer"
#define YSE_RENDERER_MAGIC 0x31525359u /* "YSR1" */
/* the player reads this file (Kodi's AML sink): its own version, not YSE_PROTO */
#define YSE_RENDERER_PROTO 1

struct yse_renderer_file {
	uint32_t magic;
	uint32_t proto;
	YSE_ATOMIC(uint32_t) generation;
	YSE_ATOMIC(uint32_t) codecs;
	YSE_ATOMIC(uint32_t) caps_generation;
};

enum yse_rmsg_type {
	YSE_RMSG_HELLO = 1,  /* renderer -> core: it renders (Virtual Sound On) */
	YSE_RMSG_SET = 2,    /* renderer -> core: new codecs, offset, lead or latency */
	YSE_RMSG_STREAM = 3, /* core -> renderer: slot, id; fd: the render ring */
	YSE_RMSG_GONE = 4,   /* core -> renderer: slot, id: that ring is done */
	YSE_RMSG_BYE = 5,    /* renderer -> core: it stops rendering (Virtual Sound Off) */
	/* The pause hold on the renderer route. The player's clock stopped while
	 * a stream it renders played: the holder holds the renderer's own output
	 * (role RENDER) as it holds a player's stream, the core releases nothing
	 * more of the ring, and the renderer freezes: it renders nothing new and
	 * reads nothing, its state (filter histories, reverb tails, the
	 * interpolation's position) kept as it is, its output PCM paused
	 * (snd_pcm_pause), so what it wrote before is held, not played out. Its
	 * head tracking goes on; only the audio is frozen. */
	YSE_RMSG_PAUSE = 6,  /* core -> renderer: slot, id; t_ns: the clock's stop */
	/* the hold is over: the renderer goes on from its frozen state. t_ns: the
	 * instant its held output plays again from where it stopped (the clock's
	 * restart, or the timed start's anchor), shift_ns: that less the stop
	 * (its mapping moves by it). YSE_RFLAG_CUT: the hold ended by a cut (a
	 * seek, a close, the session's end): what was held never plays */
	YSE_RMSG_RESUME = 7,
	/* Proto 4. Renderer -> core, under the pause hold: slot, id; frames: its
	 * input is to hold that many frames more of the stream from the resume
	 * on (the renderer's capture-paced player turned linked for a second
	 * listener). The core releases them ahead of what the renderer plays;
	 * the renderer reads them into its input while its output stays paused,
	 * and reads nothing in the hold before the grant. The core
	 * takes it once the player has written all of it past the release (at
	 * once, or as it writes in the hold; refused once it writes no more: the
	 * player may restart its clock itself, which nothing can place later),
	 * and grants it once all is released; one not granted by the hold's end
	 * is withdrawn (refused). The timed start then places the release, the held output
	 * and the clock's restart that much later: the picture and the sound
	 * resume together with nothing silent and nothing skipped, the told delay
	 * from the mapping (longer by that much once the player filled its ring
	 * again). Core -> renderer: the same, frames granted and rel_to, the
	 * release they take rel to (all of it released: read in one read);
	 * 0 frames: refused or withdrawn, nothing released for it. */
	YSE_RMSG_DEEPEN = 8,
};

/* yse_rmsg.flags */
#define YSE_RFLAG_PAUSES 1u /* HELLO, SET: the renderer takes PAUSE and RESUME */
#define YSE_RFLAG_CUT 2u    /* RESUME: ended by a cut */
#define YSE_RFLAG_KEEPS 4u  /* HELLO, SET: the renderer keeps its latency across a cut, PCM or bitstream (yse_render.cut_skip) */
/* HELLO, SET: HDMI plays alongside the renderer. The renderer's output is not the HDMI (an
 * analog, S/PDIF or USB output of its own), and the player's streams on the renderer route play
 * on the HDMI too, exactly as with no renderer: the player is offered what the card offers
 * (its passthrough and speaker settings obeyed, the renderer's file says no codec), each stream
 * goes on the card's PCM in that format and lands on the picture as on a backend (the told
 * timeline plus the picture's delta: Virtual Sound's own offset not in it), while the renderer
 * keeps its own delay. Without it the HDMI is left alone. An older core ignores the bit */
#define YSE_RFLAG_BESIDE 8u
#define YSE_CUT_SKIP_SAID 0x80000000u
/* yse_render.session: said (the core writes it), and the player's session open */
#define YSE_SESSION_SAID 0x80000000u
#define YSE_SESSION_OPEN 1u

struct yse_rmsg {
	uint32_t type;
	uint32_t proto;
	uint32_t codecs; /* 1 << enum yse_codec per bitstream it decodes */
	uint32_t slot;
	uint32_t id;
	uint32_t flags; /* YSE_RFLAG_* */
	union {
		int64_t vs_offset_ns; /* HELLO, SET: the one global Virtual Sound offset: positive plays the sound earlier.
				       * Proto 5: a SET that moves it re-lands each playing stream at once
				       * (yse_render.reland, kind LIVE) */
		int64_t t_ns;         /* PAUSE, RESUME (CLOCK_MONOTONIC_RAW) */
		int64_t rel_to;       /* DEEPEN, core -> renderer: the release the frames granted take `rel` to */
	};
	union {
		int64_t lead_ns;  /* HELLO, SET: content released ahead of its reads when a ring starts */
		int64_t shift_ns; /* RESUME */
		int64_t frames;   /* DEEPEN */
	};
	int64_t declared_ns; /* HELLO, SET: its latency before it measures one */
};

#endif
