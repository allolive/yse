// SPDX-License-Identifier: GPL-2.0-or-later
/* A stand-in renderer for the off-box rig: what the renderer does on the
 * renderer route, with nothing in between. It connects to the core's
 * renderer socket (Virtual Sound On), takes each render ring, reads it as
 * far as the core released, and plays what it read unchanged through a YSE
 * PCM of role "render" (which the core puts on a backend). It publishes
 * where the next content frame leaves its output from that output's own
 * delay, so its mapping is exact and the rig can check the core's arithmetic
 * against what the fake backends played.
 *
 *   yse-render-stub --sock @S --out PCM [--lead-ms N] [--declared-ms N]
 *                   [--codecs MASK] [--offset-ms N] [--bye-after-ms N]
 *                   [--die-after-ms N] [--freeze-after-ms N] [--log FILE]
 *                   [--linger-ms N] [--quit-after-ms N]
 *                   [--no-pause] [--no-follow-rate] [--paced T --block B]
 *                   [--keep-out 1] [--tail N] [--buffer N] [--restart-at-resume]
 *                   [--pointer-at-pause] [--keeps] [--resume-late-ms N]
 *                   [--kept-cut-remap A:J]
 *                   [--close-before-bye-ms N] [--bye-file FILE]
 *
 * --bye-file FILE: its BYE once FILE exists (checked each pass of its loop), as --bye-after-ms
 * at a moment the rig picks from what it observed rather than a time.
 *
 * --keeps: it keeps its latency across a cut, PCM or bitstream (its HELLO says
 * YSE_RFLAG_KEEPS): at a cut the core says (cut_skip) its output plays on, the
 * frames the core had released and it had not read played as silence, and it
 * reads on from cut_to, its mapping published again at its next read. (What
 * its output held of before the cut still plays here, its timing unchanged:
 * the renderer plays silence in its place, at the same depth.)
 *
 * The rate the core asks (rate_ask_ppb) is played, as yse_shm.h requires of
 * a renderer: what is read goes out at 1 + rate (`rate_out`), PCM read
 * between its frames, linearly (the rig reads where each output frame was
 * read from, the client's --ramp, tests/common `places`); a bitstream, which
 * the stand-in cannot decode, at order zero, a frame said twice or left out
 * where the phase crosses a whole one. The rate applied is said back
 * (rate_applied_ppb).
 * --no-follow-rate: a fault, a renderer outside the contract: the content
 * played unchanged, the rate applied said to be none.
 *
 * The pause hold (YSE_RMSG_PAUSE, RESUME): as the renderer, it freezes on a
 * PAUSE (reads nothing, writes nothing, publishes no mapping) and pauses its
 * output (snd_pcm_pause), and goes on at the RESUME. --no-pause: a renderer
 * that does not take them (its HELLO says so).
 *
 * --deepen N (YSE_RMSG_DEEPEN): at a PAUSE it asks N frames more of the
 * stream, as the renderer does when its player turns linked in the hold. What
 * the core then releases is read in the hold into its own queue (its input
 * made deeper: the output stays paused) and played after what the output
 * held at the RESUME; the queue is kept from then on, so it holds N frames
 * more than before, as the renderer's linked player does. Its mapping counts
 * the queue. Unpaced, unconverted output only. --deepen-after-ms M: asked M
 * ms after the PAUSE, not with it (the renderer asks at its next pass in the
 * hold: on the box 100 ms after the clock's stop, the player's own pause
 * landed by then).
 *
 * --map-after-ms N: each ring's mapping is published only N ms after the
 * ring came (it reads and plays as before): a renderer slow to say when it
 * plays, as the renderer was on the box at a Virtual Sound On mid-film (3.0 s
 * from its first read to its latency measured).
 *
 * --declare-after-ms M:MS: M ms after the first ring came, a SET says the
 * latency declared is now MS (the renderer's declared figure moving at a film's
 * start: 127.2 ms, then 156.5 ms with a tracked set 0.5 to 2 s later).
 *
 * --offset-after-ms M:MS: M ms after the first ring came, a SET says the Virtual Sound
 * offset is now MS (the user's lip-sync change: proto 5 re-lands the playing stream).
 * Each ring's re-land records (proto 5) are logged as read ("reland SEQ kind K mark M count
 * C vs NS at T"), and for a live one the content tags of the ring frame before its fade and of
 * the first frame after its cut once released ("reland tags SEQ before X after Y at T").
 * --proto N: its messages say proto N (4: a renderer from before the live re-land).
 *
 * --beside: its HELLO says YSE_RFLAG_BESIDE (HDMI plays alongside it: its --out is then a PCM
 * of its own, not the engine's). --beside-at-ms M1,M2,...: at each M ms after the first ring
 * came a SET turns the flag over (Silent to Enabled and back, mid-stream), logged ("beside N
 * at T").
 *
 * --from-ring: --bye-after-ms, --die-after-ms, --quit-after-ms, --freeze-after-ms and
 * --gap-at-ms count from the first ring that came, none before one came. From its own start
 * they also counted whatever the rig spent before the player's stream existed: a player's
 * real-time grant that waited out rtkit's burst limit (6.7 s, the suite 12-06) started it
 * after the renderer's BYE it was meant to precede.
 */
#define _GNU_SOURCE
#include <alsa/asoundlib.h>
#include <errno.h>
#include <math.h>
#include <poll.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>
#include "yse_shm.h"

static uint64_t now_raw(void)
{
	struct timespec ts;
	clock_gettime(CLOCK_MONOTONIC_RAW, &ts);
	return (uint64_t)ts.tv_sec * 1000000000ull + ts.tv_nsec;
}

static FILE *lg;
/* YSE_STUB_UNBRACKETED (tests): publish every mapping, as the stub did
 * before a preempted delay call was set aside */
static int unbracketed;
/* YSE_STUB_TRACE (tests): every write logged with its instant */
static int trace_writes;
/* --paced T --block B: as the renderer paced by its output: a block of B
 * frames written each time the output's delay is T frames or less, its
 * delay read every pass (a millisecond); 0: everything released is written */
static long paced_t, paced_b;
/* --paced-floor: T raised to the engine's floor (yse_render.floor_us), as the renderer's */
static int paced_floor;
static long floor_seen;
/* --keep-out 1: as the renderer, one output for every stream, kept as it is at a
 * cut (nothing dropped: the core drops what it holds of the content cut) and
 * across the streams; --tail N: paced, N frames written after each block and
 * taken back (snd_pcm_rewind) before the next and before a pause, as
 * the renderer's continuation; --buffer N: the output's buffer, frames */
static int keep_out;
/* --keeps */
static int keeps;
/* --log-maps: each mapping the capture path publishes said with its sequence and the instant
 * of the output delay it was made from */
static int log_maps;
/* --pointer-at-pause: the output's pointer read (snd_pcm_avail) just before its snd_pcm_pause(1)
 * and just after its snd_pcm_pause(0), as a renderer that reads its output's room at a PAUSE and
 * writes at once at the RESUME does: the core took nothing of the output between the read before
 * and the one after (the rig under load 12-06 met that order by chance). What each says is
 * logged ("pointer at pause", "pointer at resume") */
static int pointer_at_pause;
/* --restart-at-resume: the output dropped and prepared again right after its snd_pcm_pause(0)
 * (what it held goes: a new generation), as a renderer recovering its output from an xrun the
 * pointer said there does (the rig under load 12-06, the plugin's stall bound): logged
 * ("output started over at resume") */
static int restart_at_resume;
/* --resume-late-ms N: its output goes on N ms after the RESUME's instant (a renderer not
 * scheduled then: its held output plays that much later than the release asked); N < 0:
 * that much before it (a renderer going on early) */
static double resume_late_ms;
/* --paced: a cut seen, its first block not written yet: the delays read
 * till then are logged ("after the cut"), with what the write found */
static int after_cut;
static long tail_n, tail_in, out_buffer;
/* --tail-fresh 1: the output's pointer read (snd_pcm_avail) before its rewindable, as
 * the renderer does: without it alsa-lib answers snd_pcm_rewindable from the pointer as the last
 * write left it (ioplug, mmap_emul and plug cache it), however much the engine took since */
static int tail_fresh;
/* the continuation's rewinds: asked, taken back whole, and their rewindable's lowest */
static unsigned long tail_asks, tail_whole;
static long tail_can_low = -1;
/* --tail-due T: as the renderer: the continuation put only where the
 * device will not have read it by the next write, due once T is left, with the renderer's guard
 * (64); how far it reads ahead (its delay less its rewindable, read fresh at each write's start
 * while it runs) kept at its most, and put only on an exact reading (at least the guard left
 * unread: else it reads at least all it holds, a frame more counted) */
static long tail_due, tail_reach = -1;
static int tail_exact;
static unsigned long tail_puts;
/* --capture with --tail N: the continuation after each write as the renderer paced by the capture,
 * read ahead as --tail-due's at each write's start and put where the next write is due at
 * --tail-capture-due D frames of programme (0: none left);
 * -1, as the renderer before it: at the programme this write came at. Writes that found it read
 * (taken back short, or under it and the guard) are counted as kept */
static long tail_cap_due = -1;
static unsigned long tail_kept;
static snd_pcm_t *shared_out;
/* --map-after-ms: no mapping for this long after a ring came */
static long map_after_ms;
/* --maps N: after N mappings of a running output (each its own t_k) it publishes none again (it
 * reads and plays as before): a renderer whose latency cannot be measured any more (the box
 * 12-09: 3 to 5 samples, then none, binaurald's told latency running away after a kept cut on a
 * bitstream) */
/* --stale-map-ms A: from A ms after the first ring came its mapping tells the frame it told
 * last again, heard later by the time since (it reads and plays on): binaurald's mapping after
 * its reads stopped (the box 12-09, its told latency running 1 s a second) */
static long stale_after_ms;
static int stale_on;
static int64_t stale_k;
static uint64_t stale_t, stale_at;
static long maps_most;
static long maps_n;
static uint64_t maps_last_t;
/* --kept-cut-remap A:J: at its first cut kept (--keeps) A ms or more after the first ring came
 * its output's latency moves J ms later, two mappings say so, and it publishes none again (it reads
 * and plays on): the core's fit starts over on the second and is never measured again. The
 * box (soak15 12-11): binaurald's told latency moved 161.0 -> 162.7 ms after a kept cut, 2 samples
 * came in the hold after it, then none for 6 s */
static long remap_after_ms = -1, remap_ms;
static int remap_on, remap_sent;
/* --cut-late-ms A:N: its first cut seen A ms or more after the first ring came is taken N ms
 * after it is seen, nothing read meanwhile (the box 12-09 01:07: a timed start's cut left
 * untaken 2 s, past the timed start's wait) */
static long cut_late_after, cut_late_ms;
static uint64_t cut_seen_at;
/* --proto N: the proto its messages say */
static uint32_t proto = YSE_PROTO;
/* when the first ring came (--declare-after-ms) */
static uint64_t first_ring_at;
#define LOG(...) do { if (lg) { fprintf(lg, __VA_ARGS__); fputc('\n', lg); fflush(lg); } } while (0)

struct ring {
	struct yse_render *h;
	size_t len;
	uint8_t *data;
	snd_pcm_t *out;
	uint32_t slot, id;
	uint64_t paused_at, stop_ns; /* its PAUSE: when its output paused, and the clock's stop it said (raw ns) */
	uint32_t cut_ack;
	uint64_t r;
	int fb;
	int paused;
	/* the rate followed: where the next output frame reads (`acc` frames past content frame r,
	 * or past the frame held before it), the frame the resampler holds (`held`: the one read
	 * before r, consumed from the ring and kept to read the next output frame between it and r),
	 * and the rate applied */
	double acc;
	int held;
	uint8_t hist[64];
	int64_t applied_ppb;
	uint64_t starves;
	/* --deepen: asked in this hold, granted (frames), the queue read ahead of the output */
	int deepen_asked;
	uint64_t deepened;
	uint64_t deepen_at;
	uint8_t *q;
	uint64_t q_n, q_cap;
	/* when the ring came, and its first mapping published (--map-after-ms) */
	uint64_t t_came;
	int mapped;
	/* yse_render.stood as last said (-1: not read yet) */
	int stood;
	/* yse_render.session as last said (-1: not read yet) */
	long long session;
	/* --capture: the engine's input pending and what it computed not played yet */
	uint8_t *cin, *cout;
	uint64_t cin_n, cout_n;
	int routed;
	uint64_t next_read;
	/* this second's numbers, and all of them */
	uint64_t sec_at, s_writes, s_conc, s_under, s_starve, s_topup, s_reads;
	/* the written count a starve last read all of (said once for each) */
	uint64_t end_w;
	int64_t s_qsum, s_qlow, s_qtop;
	uint64_t t_conc, t_under, t_starve, t_topup, t_reads, t_writes;
	/* the latency told: this second's reads, the last ten seconds' means */
	double lat_sum, lat_means[10];
	uint64_t lat_n, lat_k;
	double told;
	/* proto 5: the re-land records read, and a live one's tags still to log */
	uint32_t rl_seen, rl_pseq;
	int rl_pend;
	uint64_t rl_pmark;
	int64_t rl_pcount;
};

static struct ring rings[YSE_MAX_STREAMS];
static const char *out_name;
/* --out-channels N: the output has the stream's first N channels (the renderer
 * renders any stream to 2): another route class than the stream's, so the
 * output opens a backend of its own */
static unsigned out_channels;
/* --out-format s32|float: the output opened in S32_LE or FLOAT_LE whatever
 * the stream's format (float as the renderer writes: a format the engine does not
 * offer, so a plug in front must convert) */
static int out_s32, out_float;
/* --out-engine: its output is the engine's own device (the rig says so: it wrote the device's
 * configuration). Such an output says its delay rounded, and holds nothing at a pause (the
 * engine holds). Nothing the stub can ask the output says it: snd_pcm_info of an ioplug names
 * its configuration node ("yse_render"), never the plugin */
static int out_engine;
static uint8_t outbuf[1 << 20];
static int follow_rate = 1;
/* --trace-rate: each rate asked it takes, logged ("rate ask PPB at T"), as it takes it */
static int trace_rate;
static long deepen_frames;
static long deepen_after_ms;
/* --capture B (see above) */
static long cap_b, cap_low = 512, cap_set = 1504, cap_poll = -1, cap_exact, cap_skip;
static double cap_lead_ms = 10;
/* --capture-drop 1: at a cut the output's queue is dropped too (started again at its set point) */
static long cap_drop;
/* --capture-late-cut MS: the pass after a cut comes MS late (the renderer's thread held off its
 * CPU then): the frames released after the cut are there before it tops its output up */
static double cap_late_cut_ms;
/* --capture-late MS:PERMILLE: that many wakes in a thousand come MS late (a loaded box's
 * audio thread: its passes' longest gap there, 3 to 9 ms a second) */
static double cap_late_ms;
static long cap_late_pm;
static uint64_t cap_rng = 88172645463325252ull;
static double cap_declared_ms = 20;
#define CAP_LOOK_BEHIND 480
#define CAP_GUARD 64
#define CAP_IN (1u << 17)

/* --deepen: the DEEPEN sent for stream g (`deepen_after_ms` after its PAUSE) */
static void ask_deepen(int sock, struct ring *g)
{
	struct yse_rmsg d = { .type = YSE_RMSG_DEEPEN, .proto = proto, .slot = g->slot, .id = g->id, .frames = deepen_frames };
	g->deepen_asked = 1;
	g->deepen_at = 0;
	send(sock, &d, sizeof(d), MSG_NOSIGNAL);
	LOG("deepen asked %ld at %llu", deepen_frames, (unsigned long long)now_raw());
}
/* the rate's output: frames, the content each one consumed up to (cumulative),
 * and the phase after it */
#define RS_MAX 4096
static uint8_t rsbuf[RS_MAX * 64];
static uint32_t rs_used[RS_MAX + 1];
static double rs_phase[RS_MAX + 1];

/* sample s of the frame at p, as a number */
static double rs_get(const uint8_t *p, int fmt, unsigned s)
{
	if (fmt == SND_PCM_FORMAT_S16_LE) {
		int16_t v;
		memcpy(&v, p + 2 * s, 2);
		return v;
	}
	if (fmt == SND_PCM_FORMAT_FLOAT_LE) {
		float v;
		memcpy(&v, p + 4 * s, 4);
		return v;
	}
	int32_t v;
	memcpy(&v, p + 4 * s, 4);
	return v;
}

static void rs_put(uint8_t *dst, int fmt, unsigned s, double x)
{
	if (fmt == SND_PCM_FORMAT_S16_LE) {
		int16_t v = (int16_t)llround(x);
		memcpy(dst + 2 * s, &v, 2);
	} else if (fmt == SND_PCM_FORMAT_FLOAT_LE) {
		float v = (float)x;
		memcpy(dst + 4 * s, &v, 4);
	} else {
		int32_t v = (int32_t)llround(x);
		memcpy(dst + 4 * s, &v, 4);
	}
}

/* frame k of what the resampler reads: the frame it holds, if it holds one, then the n at src */
static const uint8_t *rs_frame(const struct ring *g, const uint8_t *src, uint64_t k)
{
	if (g->held)
		return k == 0 ? g->hist : src + (k - 1) * (uint64_t)g->fb;
	return src + k * (uint64_t)g->fb;
}

/* where the next output frame reads, at x (frames from the first read: the held frame, else
 * src's first): the content consumed from src to it, all of it up to the frame x reads from,
 * which is kept (held) to read between it and the next; and x from that frame */
static void rs_consumed(const struct ring *g, uint64_t n, double x, uint32_t *used, double *phase)
{
	int64_t u = (int64_t)floor(x) + 1 - g->held;
	if (u < 0)
		u = 0;
	if (u > (int64_t)n)
		u = (int64_t)n;
	*used = (uint32_t)u;
	*phase = x - (double)(g->held + u - 1);
}

/* n content frames at src (contiguous) through the rate: the output frames made (at most
 * RS_MAX), rs_used[j] the content consumed from src by the first j and rs_phase[j] where the
 * next output frame reads after them (`rs_consumed`). As a renderer's resampler (binaurald's
 * sinc): fractional, where it reads carried from one call to the next and the frame before
 * that point held (`acc`, `held`), no frame said twice or left out; each output frame read
 * between two content frames, linearly. With none made, rs_used[0] is what it took in to hold.
 * The rig reads such frames as places (the client's --ramp, tests/common `places`). A
 * bitstream cannot be read between its frames and the stand-in has no decoder: played at order
 * zero, a frame said twice or left out where the phase crosses one (a renderer decodes it first) */
static uint64_t rate_out(struct ring *g, const uint8_t *src, uint64_t n, double rate)
{
	struct yse_render *h = g->h;
	int fmt = h->format;
	unsigned samples = g->fb / ((fmt == SND_PCM_FORMAT_S16_LE) ? 2 : 4);
	int linear = !h->iec && (fmt == SND_PCM_FORMAT_S16_LE || fmt == SND_PCM_FORMAT_S32_LE || fmt == SND_PCM_FORMAT_FLOAT_LE) &&
		     g->fb <= (int)sizeof(g->hist);
	uint64_t j = 0;
	if (linear) {
		uint64_t len = n + (uint64_t)g->held;
		double x = g->acc;
		rs_consumed(g, n, x, &rs_used[0], &rs_phase[0]);
		while (j < RS_MAX && (j + 1) * (uint64_t)g->fb <= sizeof(rsbuf)) {
			uint64_t c = (uint64_t)floor(x);
			double ph = x - (double)c;
			/* the frame after it is read too, unless it reads on the frame */
			if (c >= len || (ph > 0.0 && c + 1 >= len))
				break;
			const uint8_t *a = rs_frame(g, src, c), *b = ph > 0.0 ? rs_frame(g, src, c + 1) : a;
			for (unsigned s = 0; s < samples; s++) {
				double va = rs_get(a, fmt, s);
				rs_put(rsbuf + j * g->fb, fmt, s, va + (rs_get(b, fmt, s) - va) * ph);
			}
			j++;
			/* this output frame stood for 1 + rate content frames */
			x += 1.0 + rate;
			rs_consumed(g, n, x, &rs_used[j], &rs_phase[j]);
		}
		return j;
	}
	uint64_t c = 0;
	double ph = g->acc;
	rs_used[0] = 0;
	rs_phase[0] = ph;
	while (j < RS_MAX && (j + 1) * (uint64_t)g->fb <= sizeof(rsbuf)) {
		if (c >= n)
			break;
		memcpy(rsbuf + j * g->fb, src + c * g->fb, g->fb);
		j++;
		ph += rate;
		uint64_t step = 1;
		if (ph >= 1.0) {
			ph -= 1.0;
			step = 2;
		} else if (ph <= -1.0) {
			ph += 1.0;
			step = 0;
		}
		if (c + step > n && step == 2) {
			/* the frame to leave out is not read yet: left out next time */
			ph += 1.0;
			step = 1;
		}
		c += step;
		rs_used[j] = (uint32_t)c;
		rs_phase[j] = ph;
	}
	return j;
}

/* the resampler took in u frames at src and reads next at `phase` (`rs_consumed`) */
static void rs_take(struct ring *g, const uint8_t *src, uint32_t u, double phase)
{
	g->r += u;
	g->acc = phase;
	if (g->h->iec)
		return;
	if (u > 0) {
		memcpy(g->hist, src + (uint64_t)(u - 1) * g->fb, g->fb);
		g->held = 1;
	}
	if (g->held && g->acc >= 1.0) {
		/* it reads on from r: the held frame no longer needed */
		g->held = 0;
		g->acc -= 1.0;
	}
}

static int open_out(struct ring *g)
{
	struct yse_render *h = g->h;
	if (keep_out && shared_out) {
		g->out = shared_out;
		return 0;
	}
	if (snd_pcm_open(&g->out, out_name, SND_PCM_STREAM_PLAYBACK, 0) < 0)
		return -1;
	LOG("output %s: %s", out_name, out_engine ? "the engine's own device" : "a card");
	snd_pcm_hw_params_t *hw;
	snd_pcm_hw_params_alloca(&hw);
	snd_pcm_hw_params_any(g->out, hw);
	snd_pcm_hw_params_set_access(g->out, hw, SND_PCM_ACCESS_RW_INTERLEAVED);
	snd_pcm_hw_params_set_format(g->out, hw, out_float ? SND_PCM_FORMAT_FLOAT_LE : out_s32 ? SND_PCM_FORMAT_S32_LE : h->format);
	snd_pcm_hw_params_set_channels(g->out, hw, out_channels && out_channels < h->channels ? out_channels : h->channels);
	snd_pcm_hw_params_set_rate(g->out, hw, h->rate, 0);
	snd_pcm_uframes_t period = h->rate / 250, buffer = out_buffer > 0 ? (snd_pcm_uframes_t)out_buffer : period * 10;
	/* --capture: the renderer's output (256 x 32) */
	if (cap_b > 0)
		period = 256, buffer = 8192;
	snd_pcm_hw_params_set_period_size_near(g->out, hw, &period, NULL);
	snd_pcm_hw_params_set_buffer_size_near(g->out, hw, &buffer);
	int err = snd_pcm_hw_params(g->out, hw);
	if (err < 0) {
		LOG("out hw_params: %s", snd_strerror(err));
		snd_pcm_close(g->out);
		g->out = NULL;
		return -1;
	}
	snd_pcm_sw_params_t *sw;
	snd_pcm_sw_params_alloca(&sw);
	snd_pcm_sw_params_current(g->out, sw);
	/* --capture: started at its set point, as the renderer's */
	snd_pcm_sw_params_set_start_threshold(g->out, sw, cap_b > 0 ? (snd_pcm_uframes_t)cap_set : 1);
	snd_pcm_sw_params(g->out, sw);
	snd_pcm_prepare(g->out);
	if (keep_out)
		shared_out = g->out;
	return 0;
}

/* --tail: the continuation taken back, as the renderer's */
static void take_tail(struct ring *g)
{
	if (!tail_in || !g->out)
		return;
	snd_pcm_sframes_t d = 0;
	if (snd_pcm_delay(g->out, &d) == 0 && d >= tail_in + 64) {
		if (tail_fresh)
			snd_pcm_avail(g->out);
		snd_pcm_sframes_t can = snd_pcm_rewindable(g->out);
		tail_asks++;
		if (can >= tail_in)
			tail_whole++;
		if (tail_can_low < 0 || can < tail_can_low)
			tail_can_low = can;
		long n = can < tail_in ? (long)can : tail_in;
		snd_pcm_sframes_t r = n > 0 ? snd_pcm_rewind(g->out, n) : 0;
		if (r != tail_in) {
			tail_kept++;
			LOG("tail taken back short: %ld of %ld (rewindable %ld, held %ld)", (long)r, tail_in, (long)can, (long)d);
		}
	} else {
		tail_kept++;
		LOG("tail kept: held %ld, under it and the guard", (long)d);
	}
	tail_in = 0;
}

static void publish(struct ring *g, int valid, int running, int64_t k, uint64_t t_k)
{
	struct yse_render *h = g->h;
	if (map_after_ms > 0 && now_raw() - g->t_came < (uint64_t)map_after_ms * 1000000ull)
		return;
	if (stale_after_ms > 0 && valid && running && first_ring_at && now_raw() - first_ring_at >= (uint64_t)stale_after_ms * 1000000ull) {
		if (!stale_on) {
			stale_on = 1;
			stale_at = now_raw();
			LOG("stale mapping from %llu: frame %lld at %llu", (unsigned long long)stale_at, (long long)stale_k, (unsigned long long)stale_t);
		}
		k = stale_k;
		t_k = stale_t + (now_raw() - stale_at);
	} else if (valid && running) {
		stale_k = k;
		stale_t = t_k;
	}
	if (remap_on) {
		/* two mappings, as on the box: the core takes the first after the cut as the cut's
		 * (its fit kept), the second is the new latency */
		if (remap_sent >= 2 || !(valid && running))
			return;
		t_k += (uint64_t)remap_ms * 1000000ull;
		remap_sent++;
		LOG("remapped %ld ms later at %llu: frame %lld at %llu%s", remap_ms, (unsigned long long)now_raw(), (long long)k,
		    (unsigned long long)t_k, remap_sent == 2 ? ", then no mapping" : "");
	}
	if (maps_most > 0) {
		if (maps_n >= maps_most)
			return;
		if (valid && running && t_k != maps_last_t) {
			maps_last_t = t_k;
			maps_n++;
		}
	}
	if (map_after_ms > 0 && valid && !g->mapped) {
		g->mapped = 1;
		LOG("first mapping at %llu", (unsigned long long)now_raw());
	}
	uint32_t q = atomic_load_explicit(&h->mseq, memory_order_relaxed);
	atomic_store_explicit(&h->mseq, q + 1, memory_order_relaxed);
	atomic_thread_fence(memory_order_release);
	h->valid = valid;
	h->running = running;
	h->k = k;
	h->t_k = t_k;
	atomic_store_explicit(&h->mseq, q + 2, memory_order_release);
}

static void take(int sock)
{
	struct yse_rmsg m;
	char cbuf[CMSG_SPACE(sizeof(int))];
	struct iovec iov = { &m, sizeof(m) };
	struct msghdr mh = { .msg_iov = &iov, .msg_iovlen = 1, .msg_control = cbuf, .msg_controllen = sizeof(cbuf) };
	ssize_t n = recvmsg(sock, &mh, MSG_DONTWAIT | MSG_CMSG_CLOEXEC);
	if (n == 0) {
		LOG("core closed");
		exit(0);
	}
	if (n != sizeof(m))
		return;
	if (m.type == YSE_RMSG_STREAM && m.slot < YSE_MAX_STREAMS) {
		struct cmsghdr *c = CMSG_FIRSTHDR(&mh);
		if (!c || c->cmsg_type != SCM_RIGHTS)
			return;
		int fd;
		memcpy(&fd, CMSG_DATA(c), sizeof(fd));
		struct stat stt;
		fstat(fd, &stt);
		void *p = mmap(NULL, stt.st_size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
		close(fd);
		if (p == MAP_FAILED)
			return;
		struct ring *g = &rings[m.slot];
		if (g->h) {
			if (g->out && !keep_out)
				snd_pcm_close(g->out);
			munmap(g->h, g->len);
		}
		free(g->q);
		free(g->cin);
		free(g->cout);
		memset(g, 0, sizeof(*g));
		g->h = p;
		g->len = stt.st_size;
		g->data = (uint8_t *)p + g->h->ring_off;
		g->slot = m.slot;
		g->id = m.id;
		g->fb = g->h->frame_bytes;
		g->t_came = now_raw();
		g->stood = -1;
		g->session = -1;
		if (!first_ring_at)
			first_ring_at = g->t_came;
		/* where the ring is read up to (a renderer taking a stream over reads
		 * on from there, as the renderer does) */
		g->r = atomic_load_explicit(&g->h->r, memory_order_acquire);
		g->acc = 0.0; /* the resampler starts over with the content */
		g->held = 0;
		g->cut_ack = atomic_load_explicit(&g->h->cut_ack, memory_order_acquire);
		LOG("stream %u: %u Hz x %u format %d, read from %llu", m.slot, g->h->rate, g->h->channels, g->h->format,
		    (unsigned long long)g->r);
		open_out(g);
	} else if ((m.type == YSE_RMSG_PAUSE || m.type == YSE_RMSG_RESUME) && m.slot < YSE_MAX_STREAMS) {
		struct ring *g = &rings[m.slot];
		if (!g->h || g->id != m.id)
			return;
		int on = m.type == YSE_RMSG_PAUSE;
		int err = 0;
		if (on)
			take_tail(g);
		if (g->out && on && pointer_at_pause && !g->paused) {
			snd_pcm_sframes_t a = snd_pcm_avail(g->out);
			LOG("pointer at pause: avail %ld (%s)", (long)a, a < 0 ? snd_strerror((int)a) : "ok");
		}
		/* its output on its own device (not the engine's), as binaurald's: it goes on at the
		 * RESUME's instant, as long after it as it paused after the clock's stop (what it
		 * played past the stop), where its held output plays again; the engine holds nothing */
		if (!on && g->out && g->paused && !out_engine && m.t_ns > 0) {
			uint64_t now = now_raw(), at = (uint64_t)m.t_ns;
			if (g->paused_at > g->stop_ns)
				at += g->paused_at - g->stop_ns;
			at = (uint64_t)((int64_t)at + (int64_t)(resume_late_ms * 1e6));
			if (at > now) {
				struct timespec ts = { (time_t)((at - now) / 1000000000ull), (long)((at - now) % 1000000000ull) };
				nanosleep(&ts, NULL);
			}
			/* proto 6: where it goes on, from the instant asked, said before it does
			 * (yse_render.resumed_ns); a cut's resume plays nothing held */
			if (g->h->proto >= 6 && !(m.flags & YSE_RFLAG_CUT)) {
				uint64_t due = (uint64_t)m.t_ns + (g->paused_at > g->stop_ns ? g->paused_at - g->stop_ns : 0);
				int64_t d = (int64_t)(now_raw() - due);
				/* a seqlock, tagged with the RESUME's instant */
				uint32_t q = atomic_load_explicit(&g->h->resumed_seq, memory_order_relaxed) | 1;
				atomic_store_explicit(&g->h->resumed_seq, q, memory_order_relaxed);
				atomic_thread_fence(memory_order_release);
				*(volatile int64_t *)&g->h->resumed_t_ns = m.t_ns;
				*(volatile int64_t *)&g->h->resumed_ns = d;
				atomic_store_explicit(&g->h->resumed_seq, q + 1, memory_order_release);
				LOG("resume said %+.3f ms from the instant asked", d / 1e6);
			}
		}
		/* (its pause instant read before the call: read after it, a call preempted for 6.3 ms
		 * on a loaded rig said its output stopped that much later than it did, and the resume
		 * went on that much late) */
		if (on) {
			g->paused_at = now_raw();
			g->stop_ns = (uint64_t)m.t_ns;
		}
		if (g->out && on != g->paused)
			err = snd_pcm_pause(g->out, on);
		g->paused = on;
		LOG("%s at %llu (t %lld, shift %lld, flags %u): pause %d", on ? "paused" : "resumed", (unsigned long long)now_raw(),
		    (long long)m.t_ns, (long long)m.shift_ns, m.flags, err);
		if (!on && g->out && pointer_at_pause) {
			snd_pcm_sframes_t a = snd_pcm_avail(g->out);
			LOG("pointer at resume: avail %ld (%s)", (long)a, a < 0 ? snd_strerror((int)a) : "ok");
		}
		if (!on && g->out && restart_at_resume) {
			int d = snd_pcm_drop(g->out), p = snd_pcm_prepare(g->out);
			LOG("output started over at resume at %llu: drop %d prepare %d", (unsigned long long)now_raw(), d, p);
		}
		if (on && deepen_frames > 0 && !g->deepen_asked) {
			if (deepen_after_ms > 0)
				g->deepen_at = now_raw() + (uint64_t)deepen_after_ms * 1000000;
			else
				ask_deepen(sock, g);
		}
	} else if (m.type == YSE_RMSG_DEEPEN && m.slot < YSE_MAX_STREAMS) {
		struct ring *g = &rings[m.slot];
		if (!g->h || g->id != m.id)
			return;
		g->deepened += (uint64_t)m.frames;
		if (m.frames > 0 && !g->q) {
			g->q_cap = (uint64_t)g->h->rate * 2;
			g->q = malloc(g->q_cap * g->fb);
		}
		LOG("deepen granted %lld at %llu r %llu rel %llu", (long long)m.frames, (unsigned long long)now_raw(),
		    (unsigned long long)g->r, (unsigned long long)atomic_load_explicit(&g->h->rel, memory_order_acquire));
	} else if (m.type == YSE_RMSG_GONE && m.slot < YSE_MAX_STREAMS) {
		struct ring *g = &rings[m.slot];
		if (g->h && g->id == m.id) {
			if (g->out && !keep_out)
				snd_pcm_close(g->out);
			munmap(g->h, g->len);
			free(g->q);
			free(g->cin);
			free(g->cout);
			memset(g, 0, sizeof(*g));
			LOG("stream %u gone", m.slot);
		}
	}
}

/* the released frames read into the queue, as far as it holds */
static void q_read(struct ring *g, uint64_t rel)
{
	struct yse_render *h = g->h;
	while (g->r < rel && g->q_n < g->q_cap) {
		uint64_t pos = g->r % h->ring_frames, n = rel - g->r;
		if (n > h->ring_frames - pos)
			n = h->ring_frames - pos;
		if (n > g->q_cap - g->q_n)
			n = g->q_cap - g->q_n;
		memcpy(g->q + g->q_n * g->fb, g->data + pos * g->fb, n * g->fb);
		g->q_n += n;
		g->r += n;
	}
	atomic_store_explicit(&h->r, g->r, memory_order_release);
}

/* --deepen: the queue played after what the output holds, as it has room;
 * the frames released since read on into it; the mapping counts it */
static void q_pass(struct ring *g)
{
	struct yse_render *h = g->h;
	uint64_t rel = atomic_load_explicit(&h->rel, memory_order_acquire);
	/* an output run dry with nothing to play (the stream's end: what the
	 * unpaced path never says) is not this renderer's underrun; one with
	 * frames in its queue or released is */
	int dry = !g->q_n && g->r >= rel;
	q_read(g, rel);
	snd_pcm_sframes_t room = snd_pcm_avail_update(g->out);
	if (room == -EPIPE) {
		LOG("output %s at %llu", dry ? "ran out of input" : "underrun", (unsigned long long)g->r);
		snd_pcm_prepare(g->out);
		room = snd_pcm_avail_update(g->out);
	}
	if (room > 0 && g->q_n) {
		uint64_t n = (uint64_t)room < g->q_n ? (uint64_t)room : g->q_n;
		snd_pcm_sframes_t k = snd_pcm_writei(g->out, g->q, n);
		if (k == -EPIPE) {
			LOG("output underrun at %llu", (unsigned long long)g->r);
			snd_pcm_prepare(g->out);
		} else if (k > 0) {
			memmove(g->q, g->q + k * g->fb, (g->q_n - k) * g->fb);
			g->q_n -= k;
		}
	}
	snd_pcm_sframes_t d;
	uint64_t t1 = now_raw();
	int err = snd_pcm_delay(g->out, &d);
	uint64_t t2 = now_raw();
	if (err == 0 && d >= 0 && (unbracketed || (t2 - t1) * h->rate <= 1000000000ull)) {
		snd_pcm_state_t s = snd_pcm_state(g->out);
		uint64_t t = (t1 + t2) / 2 + (uint64_t)((double)(d + g->q_n) * 1e9 / h->rate);
		publish(g, 1, s == SND_PCM_STATE_RUNNING, (int64_t)g->r, t);
	}
}

/* --capture: n frames played by the engine into cout (blocks computed as it
 * needs them, its input short padded with silence: a starve) */
static void cap_pace(struct ring *g, uint64_t n)
{
	while (g->cout_n < n) {
		uint64_t have = g->cin_n < (uint64_t)cap_b ? g->cin_n : (uint64_t)cap_b;
		if (g->cout_n + cap_b > CAP_IN)
			break;
		memcpy(g->cout + g->cout_n * g->fb, g->cin, have * g->fb);
		memset(g->cout + (g->cout_n + have) * g->fb, 0, (cap_b - have) * g->fb);
		memmove(g->cin, g->cin + have * g->fb, (g->cin_n - have) * g->fb);
		g->cin_n -= have;
		g->cout_n += cap_b;
		if (have < (uint64_t)cap_b) {
			g->s_starve++;
			g->t_starve++;
			uint64_t w = atomic_load_explicit(&g->h->w, memory_order_acquire);
			if (g->r >= w && g->end_w != w) {
				/* all that was written read: the player late, or its stream's end (nothing
				 * written after it: the capture seconds' w says which) */
				g->end_w = w;
				LOG("capture: all written read at %llu: w %llu", (unsigned long long)now_raw(), (unsigned long long)w);
			}
			/* routed, the block's input is the player's: silence padded into it is a gap
			 * (before, an idle top-up's blocks are all silence) */
			if (g->routed)
				LOG("capture: starved at %llu: %llu of %ld frames", (unsigned long long)now_raw(), (unsigned long long)have, cap_b);
		}
	}
}

/* --capture: the engine's n frames written, counted as the renderer counts them */
static void cap_write(struct ring *g, uint64_t n)
{
	if (n > g->cout_n)
		n = g->cout_n;
	snd_pcm_sframes_t q = 0;
	/* --tail: the programme this write comes at, how far the output reads ahead, the
	 * continuation taken back */
	long found = 0;
	if (tail_n > 0) {
		snd_pcm_sframes_t held = 0;
		if (snd_pcm_delay(g->out, &held) == 0)
			found = held - tail_in > 0 ? (long)(held - tail_in) : 0;
		tail_exact = 0;
		if (snd_pcm_state(g->out) == SND_PCM_STATE_RUNNING && held > 0) {
			snd_pcm_avail(g->out);
			snd_pcm_sframes_t can = snd_pcm_rewindable(g->out);
			if (can >= 0) {
				tail_exact = can >= CAP_GUARD;
				long past = tail_exact ? (long)held - (long)can : (long)held + 1;
				if (past > tail_reach)
					tail_reach = past;
			}
		}
		take_tail(g);
	}
	int dry = snd_pcm_delay(g->out, &q) == -EPIPE || snd_pcm_state(g->out) == SND_PCM_STATE_XRUN;
	int running = snd_pcm_state(g->out) == SND_PCM_STATE_RUNNING;
	if (dry) {
		/* run dry: padded back to the set point, the write after it */
		g->s_under++;
		g->t_under++;
		LOG("output underrun at %llu", (unsigned long long)g->r);
		snd_pcm_prepare(g->out);
		static uint8_t zeros[8192 * 64];
		uint64_t z = (uint64_t)cap_set > n ? cap_set - n : 0;
		if (z * g->fb > sizeof(zeros))
			z = sizeof(zeros) / g->fb;
		if (z)
			snd_pcm_writei(g->out, zeros, z);
		q = 0;
	} else if (running && q < CAP_GUARD) {
		g->s_conc++;
		g->t_conc++;
	}
	if (running || dry) {
		g->s_writes++;
		g->s_qsum += q;
		if (q < g->s_qlow)
			g->s_qlow = q;
		if (q > g->s_qtop)
			g->s_qtop = q;
	}
	uint64_t w = 0;
	while (w < n) {
		snd_pcm_sframes_t k = snd_pcm_writei(g->out, g->cout + w * g->fb, n - w);
		if (k == -EPIPE) {
			snd_pcm_prepare(g->out);
			continue;
		}
		if (k <= 0)
			break;
		w += k;
	}
	if (dry || (getenv("YSE_CAP_KICK") && snd_pcm_state(g->out) == SND_PCM_STATE_PREPARED && snd_pcm_delay(g->out, &q) == 0 && q >= cap_set))
		snd_pcm_start(g->out);
	memmove(g->cout, g->cout + w * g->fb, (g->cout_n - w) * g->fb);
	g->cout_n -= w;
	/* --tail: put where the next write, due at --tail-capture-due (else where this one came),
	 * finds it and the guard unread past all the output reads ahead */
	long next = tail_cap_due >= 0 ? tail_cap_due : found;
	if (tail_n > 0 && w > 0 && tail_exact && tail_reach >= 0 && next >= tail_reach + CAP_GUARD) {
		static uint8_t tz[1 << 16];
		long z = tail_n * g->fb > (long)sizeof(tz) ? (long)sizeof(tz) / g->fb : tail_n;
		snd_pcm_sframes_t k = snd_pcm_writei(g->out, tz, z);
		if (k > 0) {
			tail_in = k;
			if (++tail_puts <= 3)
				LOG("tail: put after a write at %ld, the read ahead %ld", found, tail_reach);
		}
	}
	if (tail_n > 0 && g->t_writes++ % 200 == 199)
		LOG("tail: %llu writes, %lu continuations put, %lu kept, the read ahead %ld", (unsigned long long)g->t_writes, tail_puts, tail_kept, tail_reach);
	if (trace_writes)
		LOG("wrote %llu at %llu q %ld r %llu", (unsigned long long)w, (unsigned long long)now_raw(), (long)q, (unsigned long long)g->r);
}

/* --capture: one pass of the renderer's capture-paced loop */
static void cap_pass(struct ring *g)
{
	struct yse_render *h = g->h;
	uint64_t now = now_raw();
	if (!g->cin) {
		g->cin = malloc(CAP_IN * g->fb);
		g->cout = malloc(CAP_IN * g->fb);
		g->sec_at = now;
		g->s_qlow = INT64_MAX;
		g->s_qtop = INT64_MIN;
		g->told = cap_declared_ms * 1e6;
	}
	if (now >= g->sec_at + 1000000000ull) {
		if (g->s_writes)
			LOG("capture second: writes %llu q mean %lld low %lld top %lld concealed %llu underruns %llu starves %llu topups %llu reads %llu told %.3f ms w %llu at %llu",
			    (unsigned long long)g->s_writes, (long long)(g->s_qsum / (int64_t)g->s_writes), (long long)g->s_qlow, (long long)g->s_qtop,
			    (unsigned long long)g->s_conc, (unsigned long long)g->s_under, (unsigned long long)g->s_starve, (unsigned long long)g->s_topup,
			    (unsigned long long)g->s_reads, g->told / 1e6, (unsigned long long)atomic_load_explicit(&h->w, memory_order_acquire), (unsigned long long)now);
		/* the latency told: the mean of the last ten seconds' (as the renderer's) */
		if (g->lat_n) {
			g->lat_means[g->lat_k % 10] = g->lat_sum / g->lat_n;
			g->lat_k++;
			uint64_t m = g->lat_k < 10 ? g->lat_k : 10;
			double sum = 0;
			for (uint64_t j = 0; j < m; j++)
				sum += g->lat_means[j];
			g->told = sum / m * 1e9 / h->rate;
		}
		g->lat_sum = 0;
		g->lat_n = 0;
		g->sec_at += 1000000000ull;
		g->s_writes = g->s_conc = g->s_under = g->s_starve = g->s_topup = g->s_reads = 0;
		g->s_qsum = 0;
		g->s_qlow = INT64_MAX;
		g->s_qtop = INT64_MIN;
	}
	if (now < g->next_read)
		return;
	uint64_t rel = atomic_load_explicit(&h->rel, memory_order_acquire);
	uint64_t n = rel > g->r ? rel - g->r : 0;
	/* a read of 80 ms at most (the renderer's eight capture periods) */
	if (n > (uint64_t)h->rate * 80 / 1000)
		n = (uint64_t)h->rate * 80 / 1000;
	if (g->cin_n + n + CAP_LOOK_BEHIND > CAP_IN)
		n = CAP_IN - g->cin_n - CAP_LOOK_BEHIND;
	snd_pcm_sframes_t q = 0;
	uint64_t t_q = now_raw();
	if (snd_pcm_delay(g->out, &q) < 0)
		q = 0;
	if (n > 0) {
		if (!g->routed && cap_skip) {
			/* the renderer's ring opened: what was released more than its lead ago is read
			 * from its lead behind the release */
			uint64_t lead = (uint64_t)(cap_lead_ms * h->rate / 1000.0);
			if (rel > g->r + lead) {
				LOG("capture: skipped %llu frames of backlog", (unsigned long long)(rel - lead - g->r));
				g->r = rel - lead;
				g->acc = 0.0; /* the resampler starts over with the content */
				g->held = 0;
				n = rel - g->r;
				if (n > (uint64_t)h->rate * 80 / 1000)
					n = (uint64_t)h->rate * 80 / 1000;
			}
		}
		if (!g->routed) {
			/* the route's look-behind, of silence; with what is pending and computed and not
			 * written, at least a block. A read of n writes n and computes blocks only for what
			 * it writes, so what is pending and computed (S) stays as it was routed, a pad adding
			 * to it: under a block, an on-time read whose input pending was under (block - n)
			 * found less than a block, and silence went into the programme (routed on the
			 * look-behind alone, 480: a read of 480 at every 16th). The renderer computes a block
			 * only from a block and its look-behind, a route's start padded to
			 * what its reads are owed. Routed after an idle top-up, the
			 * block it computed past what it wrote (32 to 511 frames) made S a block or more;
			 * a cut between the two (a start's prepare and first write a core tick apart)
			 * dropped it. */
			uint64_t lb = CAP_LOOK_BEHIND, s = g->cin_n + g->cout_n;
			if (s + lb < (uint64_t)cap_b)
				lb = (uint64_t)cap_b - s;
			memset(g->cin + g->cin_n * g->fb, 0, lb * g->fb);
			g->cin_n += lb;
			g->routed = 1;
		}
		uint64_t ahead = (uint64_t)(q > 0 ? q : 0) + g->cin_n + g->cout_n;
		uint64_t r0 = g->r, done = 0;
		while (done < n) {
			uint64_t pos = (g->r + done) % h->ring_frames, k = n - done;
			if (k > h->ring_frames - pos)
				k = h->ring_frames - pos;
			memcpy(g->cin + (g->cin_n + done) * g->fb, g->data + pos * g->fb, k * g->fb);
			done += k;
		}
		g->cin_n += n;
		g->r += n;
		atomic_store_explicit(&h->r, g->r, memory_order_release);
		g->s_reads++;
		if (getenv("YSE_CAP_DEBUG") && g->t_reads++ < 60)
			LOG("cap read %llu at %llu q %ld cin %llu cout %llu rel %llu told %.1f", (unsigned long long)n, (unsigned long long)now, (long)q,
			    (unsigned long long)g->cin_n - n, (unsigned long long)g->cout_n, (unsigned long long)rel, g->told / 1e6);
		/* the read's mean frame plays after what is ahead of it */
		double lat = (double)ahead + n / 2.0;
		g->lat_sum += lat;
		g->lat_n++;
		uint64_t t = now_raw();
		uint64_t at = cap_exact ? t + (uint64_t)(lat * 1e9 / h->rate) : t + (uint64_t)g->told;
		publish(g, 1, 1, (int64_t)(r0 + n / 2), at);
		if (log_maps)
			LOG("map %u from its output's delay read at %llu", atomic_load_explicit(&h->mseq, memory_order_relaxed),
			    (unsigned long long)t_q);
		cap_pace(g, n);
		cap_write(g, n);
	} else if (q < cap_low / 2) {
		/* nothing read, the output low: topped up to its set point from the engine */
		uint64_t want = (uint64_t)(cap_set - q);
		cap_pace(g, want);
		cap_write(g, want);
		g->s_topup++;
		g->t_topup++;
	}
	if (snd_pcm_delay(g->out, &q) < 0)
		q = 0;
	/* --capture-poll ring: the drain's, a capture period at most (the renderer on the ring) */
	long ms = cap_poll >= 0 ? cap_poll : (q - cap_low / 2) / 48;
	if (cap_poll == -2 && ms > 10)
		ms = 10;
	if (ms < 1)
		ms = 1;
	if (ms > 50)
		ms = 50;
	g->next_read = now_raw() + (uint64_t)ms * 1000000ull;
	if (cap_late_pm > 0) {
		cap_rng ^= cap_rng << 13;
		cap_rng ^= cap_rng >> 7;
		cap_rng ^= cap_rng << 17;
		if ((long)(cap_rng % 1000) < cap_late_pm)
			g->next_read += (uint64_t)(cap_late_ms * 1e6);
	}
}

/* the content tag (the first u32) of ring frame k */
static uint32_t tag_at(struct ring *g, uint64_t k)
{
	uint32_t v;
	memcpy(&v, g->data + (k % g->h->ring_frames) * (uint64_t)g->fb, 4);
	return v;
}

/* proto 5: the re-land records, oldest first, before the frames past their marks are read */
static void relands(struct ring *g)
{
	struct yse_render *h = g->h;
	if (h->proto < 5)
		return;
	uint32_t q = atomic_load_explicit(&h->reland_seq, memory_order_acquire);
	while (g->rl_seen != q) {
		uint32_t s = g->rl_seen + 1;
		struct yse_reland r;
		memcpy(&r, (const void *)&h->reland[s % YSE_RELANDS], sizeof(r));
		/* (README.md, "The live re-land": record s's only while reland_seq, read again after
		 * it, is under s + YSE_RELANDS - 1; else the core wrote the slot under the read) */
		atomic_thread_fence(memory_order_acquire);
		uint32_t n = atomic_load_explicit(&h->reland_seq, memory_order_relaxed);
		if (n - s >= YSE_RELANDS - 1) {
			LOG("DEFECT reland %u overwritten under the read (reland_seq %u): the newest taken", s, n);
			g->rl_seen = n - 1;
			q = n;
			continue;
		}
		LOG("reland %u kind %u mark %llu count %lld vs %lld at %llu", s, r.kind, (unsigned long long)r.mark, (long long)r.count,
		    (long long)r.vs_offset_ns, (unsigned long long)now_raw());
		if (r.kind == YSE_RELAND_LIVE && !g->rl_pend) {
			g->rl_pend = 1;
			g->rl_pseq = s;
			g->rl_pmark = r.mark;
			g->rl_pcount = r.count;
		}
		g->rl_seen = s;
	}
	if (g->rl_pend) {
		uint64_t after = g->rl_pmark + (g->rl_pcount > 0 ? (uint64_t)g->rl_pcount : 0);
		uint64_t fade = ((uint64_t)h->rate + 99) / 100;
		if (atomic_load_explicit(&h->rel, memory_order_acquire) > after && g->rl_pmark > fade) {
			LOG("reland tags %u before %08x after %08x at %llu", g->rl_pseq, tag_at(g, g->rl_pmark - fade - 1), tag_at(g, after),
			    (unsigned long long)now_raw());
			g->rl_pend = 0;
		}
	}
}

/* proto 6: cut q's record (yse_render.cut), read whole; -1: not cut q's (overwritten, or
 * being written) */
static int cut_rec(struct yse_render *h, uint32_t q, uint64_t *to, uint32_t *skip)
{
	struct yse_cut *c = &h->cut[q % YSE_CUTS];
	if (atomic_load_explicit(&c->seq, memory_order_acquire) != q)
		return -1;
	*skip = *(volatile uint32_t *)&c->skip;
	*to = *(volatile uint64_t *)&c->to;
	atomic_thread_fence(memory_order_acquire);
	return atomic_load_explicit(&c->seq, memory_order_relaxed) == q ? 0 : -1;
}

/* The next cut to take after the last acknowledged: its seq, `to` and skip. Proto 6: each cut
 * by its own record, oldest first; one no longer there: the newest, not kept (cut_seq read
 * again: the newest may have moved since `cs` was read, and an older one's record may be
 * gone too). Before: the one record, the newest. -1: the newest record is being written
 * (taken at the next pass) */
static int cut_next(struct ring *g, uint32_t cs, uint32_t *q, uint64_t *to, uint32_t *skip)
{
	struct yse_render *h = g->h;
	if (h->proto < 6) {
		*q = cs;
		*to = atomic_load_explicit(&h->cut_to, memory_order_relaxed);
		*skip = atomic_load_explicit(&h->cut_skip, memory_order_relaxed);
		return 0;
	}
	*q = g->cut_ack + 1;
	if (cut_rec(h, *q, to, skip) == 0)
		return 0;
	*q = atomic_load_explicit(&h->cut_seq, memory_order_acquire);
	*skip = 0;
	uint32_t ignored;
	return cut_rec(h, *q, to, &ignored);
}

static void pass(struct ring *g)
{
	struct yse_render *h = g->h;
	/* the player's clock standing with its session open, as the engine says it: each change */
	int stood = (int)atomic_load_explicit(&h->stood, memory_order_acquire);
	if (stood != g->stood) {
		g->stood = stood;
		LOG("ring %u: stood %d at %llu w %llu", g->id, stood, (unsigned long long)now_raw(),
		    (unsigned long long)atomic_load_explicit(&h->w, memory_order_acquire));
	}
	/* the player's session as the engine says it (0: not said): each change */
	long long session = (long long)atomic_load_explicit(&h->session, memory_order_acquire);
	if (session != g->session) {
		g->session = session;
		LOG("ring %u: session %s%s at %llu w %llu", g->id, session & YSE_SESSION_SAID ? "said " : "unsaid ",
		    session & YSE_SESSION_OPEN ? "open" : "none", (unsigned long long)now_raw(),
		    (unsigned long long)atomic_load_explicit(&h->w, memory_order_acquire));
	}
	relands(g);
	/* frozen: nothing written, no mapping (its output is paused); a
	 * deepening's frames read into its queue */
	if (g->paused) {
		if (g->deepened && g->q)
			q_read(g, atomic_load_explicit(&h->rel, memory_order_acquire));
		return;
	}
	uint32_t cs = atomic_load_explicit(&h->cut_seq, memory_order_acquire);
	if (cut_late_ms > 0 && cs != g->cut_ack && first_ring_at && (cut_seen_at || now_raw() - first_ring_at >= (uint64_t)cut_late_after * 1000000ull)) {
		if (!cut_seen_at)
			cut_seen_at = now_raw();
		if (now_raw() - cut_seen_at < (uint64_t)cut_late_ms * 1000000ull)
			return;
		cut_late_ms = 0;
	}
	uint32_t cq = cs;
	uint64_t cto = 0;
	uint32_t cskip = 0;
	while (cs != g->cut_ack) {
		/* everything before the cut's `to` goes, what the output holds too */
		if (cut_next(g, cs, &cq, &cto, &cskip) < 0)
			return;
		uint64_t to = cto;
		uint32_t skip = cskip;
		if (keeps && (skip & YSE_CUT_SKIP_SAID) && g->out && cap_b == 0 && !(paced_t > 0 && paced_b > 0)) {
			/* its latency kept: what the core had released and it had not read is played
			 * as silence, then what follows the cut; its output plays on */
			uint64_t before = to - (skip & ~YSE_CUT_SKIP_SAID);
			uint64_t u = before > g->r ? before - g->r : 0;
			static uint8_t zs[1 << 16];
			while (u > 0) {
				uint64_t n = u * g->fb > sizeof(zs) ? sizeof(zs) / g->fb : u;
				snd_pcm_sframes_t k = snd_pcm_writei(g->out, zs, n);
				if (k <= 0)
					break;
				u -= k;
			}
			LOG("cut to %llu kept at %llu rel %llu: %llu frames unread as silence", (unsigned long long)to, (unsigned long long)now_raw(),
			    (unsigned long long)atomic_load_explicit(&h->rel, memory_order_acquire), (unsigned long long)(before > g->r ? before - g->r : 0));
			if (remap_after_ms >= 0 && !remap_on && first_ring_at && now_raw() - first_ring_at >= (uint64_t)remap_after_ms * 1000000ull)
				remap_on = 1;
			if (to > g->r)
				g->r = to;
			g->acc = 0.0; /* the resampler starts over with the content */
			g->held = 0;
			atomic_store_explicit(&h->r, g->r, memory_order_release);
			g->cut_ack = cq;
			atomic_store_explicit(&h->cut_ack, cq, memory_order_release);
			continue;
		}
		/* not kept: the cuts after it are not either (the core keeps none without a
		 * latency measured again); taken at the newest, as it is now */
		if (h->proto >= 6) {
			uint32_t n = atomic_load_explicit(&h->cut_seq, memory_order_acquire), ignored;
			if (cq != n) {
				if (cut_rec(h, n, &cto, &ignored) < 0)
					return;
				cq = n;
			}
		}
		cs = cq;
		break;
	}
	if (cs != g->cut_ack) {
		uint64_t to = cto;
		/* --capture: as the renderer, the output plays on (its capture ends, its player
		 * fades; it idles until the next capture); --keep-out: kept as it is */
		if (g->out && !keep_out && (cap_b == 0 || cap_drop)) {
			snd_pcm_drop(g->out);
			snd_pcm_prepare(g->out);
		}
		if (to > g->r)
			g->r = to;
		g->acc = 0.0; /* the resampler starts over with the content */
		g->held = 0;
		g->q_n = 0;
		/* --capture: the capture ends at a cut, the next one routes again */
		g->cin_n = g->cout_n = 0;
		g->routed = 0;
		if (cap_late_cut_ms > 0)
			g->next_read = now_raw() + (uint64_t)(cap_late_cut_ms * 1e6);
		g->t_reads = 0;
		atomic_store_explicit(&h->r, g->r, memory_order_release);
		publish(g, 0, 0, g->r, 0);
		g->cut_ack = cs;
		atomic_store_explicit(&h->cut_ack, cs, memory_order_release);
		LOG("cut to %llu at %llu rel %llu", (unsigned long long)to, (unsigned long long)now_raw(), (unsigned long long)atomic_load_explicit(&h->rel, memory_order_acquire));
		after_cut = paced_t > 0 && paced_b > 0;
	}
	if (!g->out)
		return;
	if (g->deepened && g->q) {
		q_pass(g);
		return;
	}
	if (cap_b > 0) {
		cap_pass(g);
		return;
	}
	uint64_t rel = atomic_load_explicit(&h->rel, memory_order_acquire);
	if (paced_t > 0 && paced_b > 0) {
		/* a block when the delay is down to T, as many as it takes to be over it */
		for (;;) {
			snd_pcm_sframes_t q;
			if (snd_pcm_delay(g->out, &q) == -EPIPE) {
				LOG("output underrun at %llu", (unsigned long long)g->r);
				snd_pcm_prepare(g->out);
				q = 0;
			}
			/* the first reads after a cut: the told delay, with no frame of
			 * ours left in it (the core dropped them), is the engine's lead
			 * for the next block (its release's pads) */
			if (after_cut)
				LOG("after the cut: told %ld at %llu", (long)(q - tail_in), (unsigned long long)now_raw());
			long t_now = paced_t;
			if (paced_floor) {
				long f = (long)(((uint64_t)atomic_load_explicit(&h->floor_us, memory_order_acquire) * h->rate + 999999) / 1000000);
				if (f > floor_seen) {
					floor_seen = f;
					LOG("floor %ld frames", f);
				}
				if (floor_seen > t_now)
					t_now = floor_seen;
			}
			if (q - tail_in > t_now)
				break;
			tail_exact = 0;
			if (tail_due > 0 && snd_pcm_state(g->out) == SND_PCM_STATE_RUNNING) {
				snd_pcm_avail(g->out);
				snd_pcm_sframes_t can = snd_pcm_rewindable(g->out), held = 0;
				if (can >= 0 && snd_pcm_delay(g->out, &held) == 0 && held > 0) {
					/* all but less than the guard read: it may read further than it holds */
					tail_exact = can >= 64;
					long past = tail_exact ? (long)held - (long)can : (long)held + 1;
					if (past > tail_reach)
						tail_reach = past;
					static int said;
					if (said++ < 6)
						LOG("tail: read ahead at a write's start: held %ld rewindable %ld: %ld", (long)held, (long)can, past);
				}
			}
			take_tail(g);
			/* the input short: what there is, then silence (the renderer's starve
			 * pads its block): the output's pace is never the input's */
			uint64_t have = rel - g->r < (uint64_t)paced_b ? rel - g->r : (uint64_t)paced_b;
			uint64_t left = have, r_at = g->r, t_at = now_raw();
			uint64_t rel_at = trace_writes ? atomic_load_explicit(&h->rel, memory_order_acquire) : 0;
			while (left) {
				uint64_t pos = g->r % h->ring_frames, n = left;
				if (n > h->ring_frames - pos)
					n = h->ring_frames - pos;
				snd_pcm_sframes_t k = snd_pcm_writei(g->out, g->data + pos * g->fb, n);
				if (k == -EPIPE) {
					LOG("output underrun at %llu", (unsigned long long)g->r);
					snd_pcm_prepare(g->out);
					continue;
				}
				if (k < 0) {
					LOG("output write: %s", snd_strerror(k));
					return;
				}
				g->r += k;
				left -= k;
			}
			/* the block's rest after what there was (the renderer's engine pads its
			 * block after its input) */
			if (have < (uint64_t)paced_b) {
				static uint8_t zeros[1 << 16];
				uint64_t z = (uint64_t)paced_b - have;
				if (z * g->fb > sizeof(zeros))
					z = sizeof(zeros) / g->fb;
				snd_pcm_sframes_t k = snd_pcm_writei(g->out, zeros, z);
				if (k == -EPIPE) {
					LOG("output underrun at %llu", (unsigned long long)g->r);
					snd_pcm_prepare(g->out);
				}
				g->starves++;
				LOG("starve: %llu of %ld frames at %llu (the stream %s)", (unsigned long long)have, paced_b, (unsigned long long)g->r,
				    atomic_load_explicit(&h->closed, memory_order_acquire) ? "closed" : "open");
			}
			static unsigned long blocks;
			if (tail_n > 0 && ++blocks % 200 == 0)
				LOG("tail: %lu blocks, %lu continuations put, %lu rewinds asked, %lu said whole, the lowest rewindable %ld, the read ahead %ld",
				    blocks, tail_puts, tail_asks, tail_whole, tail_can_low, tail_reach);
			if (tail_n > 0 && (tail_due <= 0 || (tail_exact && tail_reach >= 0 && tail_due >= tail_reach + 64))) {
				static uint8_t tz[1 << 16];
				tail_puts++;
				if (tail_puts <= 3)
					LOG("tail: put at block %lu, the read ahead %ld", blocks, tail_reach);
				long z = tail_n * g->fb > (long)sizeof(tz) ? (long)sizeof(tz) / g->fb : tail_n;
				snd_pcm_sframes_t k = snd_pcm_writei(g->out, tz, z);
				if (k > 0)
					tail_in = k;
			}
			if (after_cut) {
				/* the write found the output running: no xrun, the delay told was the truth */
				LOG("after the cut: the first block written at %llu, the output %s", (unsigned long long)now_raw(),
				    snd_pcm_state(g->out) == SND_PCM_STATE_RUNNING ? "running" : snd_pcm_state_name(snd_pcm_state(g->out)));
				after_cut = 0;
			}
			if (trace_writes)
				LOG("wrote %ld at %llu delay %ld starves %llu r %llu have %llu rel %llu rel_now %llu t_now %ld", paced_b, (unsigned long long)t_at, (long)q,
				    (unsigned long long)g->starves, (unsigned long long)r_at, (unsigned long long)have, (unsigned long long)rel, (unsigned long long)rel_at, t_now);
		}
		rel = g->r;
	}
	while (g->r < rel) {
		uint64_t pos = g->r % h->ring_frames;
		uint64_t n = rel - g->r;
		if (n > h->ring_frames - pos)
			n = h->ring_frames - pos;
		const uint8_t *src = g->data + pos * g->fb;
		/* the rate asked, played through the resampler (`rate_out`: PCM linearly, a
		 * bitstream at order zero) */
		double rate = 0;
		if (follow_rate) {
			int64_t ask = atomic_load_explicit(&h->rate_ask_ppb, memory_order_acquire);
			if (ask != g->applied_ppb) {
				g->applied_ppb = ask;
				if (trace_rate)
					LOG("rate ask %lld at %llu", (long long)ask, (unsigned long long)now_raw());
				atomic_store_explicit(&h->rate_applied_ppb, ask, memory_order_release);
			}
			rate = ask * 1e-9;
		}
		int rated = rate != 0 || g->acc != 0.0 || g->held;
		const uint8_t *in = src;
		if (rated) {
			n = rate_out(g, src, n, rate);
			src = rsbuf;
			if (n == 0) {
				/* nothing to make yet: the frame it reads from taken in to hold */
				if (rs_used[0] == 0)
					break;
				rs_take(g, in, rs_used[0], rs_phase[0]);
				continue;
			}
		}
		if (out_channels && out_channels < h->channels) {
			/* the first channels of each frame (the content tag is in the first two) */
			unsigned ofb = g->fb / h->channels * out_channels;
			if (n > sizeof(outbuf) / ofb)
				n = sizeof(outbuf) / ofb;
			for (uint64_t f = 0; f < n; f++)
				memcpy(outbuf + f * ofb, src + f * g->fb, ofb);
			src = outbuf;
		}
		if ((out_s32 || out_float) && h->format == SND_PCM_FORMAT_S16_LE) {
			/* each 16-bit sample as the top of a 32-bit one, or as a float */
			unsigned samples = g->fb / 2;
			if (n > sizeof(outbuf) / (samples * 4))
				n = sizeof(outbuf) / (samples * 4);
			for (uint64_t s = 0; s < n * samples; s++) {
				int16_t x = ((const int16_t *)src)[s];
				if (out_float) {
					float f = x / 32768.0f;
					memcpy(outbuf + s * 4, &f, 4);
				} else {
					int32_t v = (int32_t)x * 65536;
					memcpy(outbuf + s * 4, &v, 4);
				}
			}
			src = outbuf;
		}
		snd_pcm_sframes_t k = snd_pcm_writei(g->out, src, n);
		if (k == -EPIPE) {
			LOG("output underrun at %llu", (unsigned long long)g->r);
			snd_pcm_prepare(g->out);
			continue;
		}
		if (k < 0) {
			LOG("output write: %s", snd_strerror(k));
			break;
		}
		if (rated)
			rs_take(g, in, rs_used[k], rs_phase[k]);
		else
			g->r += (uint64_t)k;
		if (trace_writes)
			LOG("wrote %ld at %llu r %llu rel %llu", (long)k, (unsigned long long)now_raw(), (unsigned long long)g->r, (unsigned long long)rel);
	}
	atomic_store_explicit(&h->r, g->r, memory_order_release);
	/* the next content frame leaves after what the output holds */
	snd_pcm_sframes_t d;
	uint64_t t1 = now_raw();
	int err = snd_pcm_delay(g->out, &d);
	uint64_t t2 = now_raw();
	/* a delay call preempted midway (longer than a frame) places its delay at
	 * an instant it cannot name: no mapping from it, as the renderer's own */
	if (err == 0 && d >= 0 && (unbracketed || (t2 - t1) * h->rate <= 1000000000ull)) {
		snd_pcm_state_t s = snd_pcm_state(g->out);
		/* the continuation after the last write is taken back before the next: not ahead of it.
		 * A fake card's pointer is the whole frames it consumed (floored): its delay is half a
		 * frame long on average, its next frame due that much sooner. The engine's own device
		 * (yse) says its delay rounded: none to take off (taken off there, the told position at
		 * an Off's takeover sat half a frame off the grid and its rounding lost or doubled a
		 * frame, 5 runs in 6) */
		double half = out_engine ? 0.0 : 0.5;
		/* (the next output frame reads `acc` past content frame r, or past the frame held
		 * before it, a frame earlier: frame r heard that far at the output's rate after it) */
		double rs = follow_rate ? (double)g->applied_ppb * 1e-9 : 0.0;
		double reads = g->held ? g->acc - 1.0 : g->acc;
		int64_t ahead = (int64_t)(((double)(d - tail_in) - half - reads / (1.0 + rs)) * 1e9 / h->rate);
		uint64_t t = (uint64_t)((int64_t)((t1 + t2) / 2) + ahead);
		publish(g, 1, s == SND_PCM_STATE_RUNNING, (int64_t)g->r, t);
	}
}

/* the rig makes this process real-time once it is spawned (rtkit, from
 * outside) and says so with a file (YSE_RIG_GO): nothing is opened before,
 * at normal priority, where a loaded machine starves it */
static void rig_go(void)
{
	const char *g = getenv("YSE_RIG_GO");
	if (!g || !*g)
		return;
	for (int i = 0; i < 3000 && access(g, F_OK) != 0; i++)
		usleep(10000);
}

int main(int argc, char **argv)
{
	rig_go();
	unbracketed = getenv("YSE_STUB_UNBRACKETED") != NULL;
	trace_writes = getenv("YSE_STUB_TRACE") != NULL;
	const char *sock_path = NULL, *log_path = NULL;
	double lead_ms = 10, declared_ms = 20, offset_ms = 0;
	long linger_ms = 0, quit_after = -1, close_before_bye = -1;
	int beside = 0, beside_n = 0, beside_k = 0;
	long beside_at[8];
	const char *bye_file = NULL;
	long bye_after = -1, die_after = -1, freeze_after = -1, declare_after = -1, gap_at = -1, gap_ms = 0, offset_after = -1;
	double declare_ms = 0, offset_to_ms = 0;
	unsigned codecs = 0;
	int bye_only = 0, no_pause = 0, from_ring = 0;
	for (int i = 1; i < argc; i++) {
		const char *a = argv[i], *v = i + 1 < argc ? argv[i + 1] : NULL;
		/* --bye-only: connect, say BYE and go, as the add-on does for a
		 * renderer that cannot say it (Virtual Sound turned off) */
		if (!strcmp(a, "--bye-only")) {
			bye_only = 1;
			continue;
		}
		if (!strcmp(a, "--log-maps")) {
			log_maps = 1;
			continue;
		}
		if (!strcmp(a, "--from-ring")) {
			from_ring = 1;
			continue;
		}
		if (!strcmp(a, "--no-pause")) {
			no_pause = 1;
			continue;
		}
		if (!strcmp(a, "--beside")) {
			beside = 1;
			continue;
		}
		if (!strcmp(a, "--no-follow-rate")) {
			follow_rate = 0;
			continue;
		}
		if (!strcmp(a, "--trace-rate")) {
			trace_rate = 1;
			continue;
		}
		if (!strcmp(a, "--restart-at-resume")) {
			restart_at_resume = 1;
			continue;
		}
		if (!strcmp(a, "--pointer-at-pause")) {
			pointer_at_pause = 1;
			continue;
		}
		if (!strcmp(a, "--out-engine")) {
			out_engine = 1;
			continue;
		}
		if (!v)
			break;
		if (!strcmp(a, "--sock")) sock_path = v;
		else if (!strcmp(a, "--out")) out_name = v;
		else if (!strcmp(a, "--out-channels")) out_channels = atoi(v);
		else if (!strcmp(a, "--out-format")) {
			out_s32 = !strcmp(v, "s32");
			out_float = !strcmp(v, "float");
		}
		else if (!strcmp(a, "--lead-ms")) lead_ms = atof(v);
		else if (!strcmp(a, "--resume-late-ms")) resume_late_ms = atof(v);
		else if (!strcmp(a, "--declared-ms")) declared_ms = atof(v);
		else if (!strcmp(a, "--offset-ms")) offset_ms = atof(v);
		else if (!strcmp(a, "--codecs")) codecs = strtoul(v, NULL, 0);
		else if (!strcmp(a, "--bye-after-ms")) bye_after = atol(v);
		else if (!strcmp(a, "--bye-file")) bye_file = v;
		else if (!strcmp(a, "--linger-ms")) linger_ms = atol(v);
		else if (!strcmp(a, "--close-before-bye-ms")) close_before_bye = atol(v);
		else if (!strcmp(a, "--quit-after-ms")) quit_after = atol(v);
		else if (!strcmp(a, "--die-after-ms")) die_after = atol(v);
		else if (!strcmp(a, "--freeze-after-ms")) freeze_after = atol(v);
		else if (!strcmp(a, "--gap-at-ms")) gap_at = atol(v);
		else if (!strcmp(a, "--gap-ms")) gap_ms = atol(v);
		else if (!strcmp(a, "--log")) log_path = v;
		else if (!strcmp(a, "--paced")) paced_t = atol(v);
		else if (!strcmp(a, "--paced-floor")) paced_floor = atoi(v);
		else if (!strcmp(a, "--block")) paced_b = atol(v);
		else if (!strcmp(a, "--deepen")) deepen_frames = atol(v);
		else if (!strcmp(a, "--keep-out")) keep_out = atoi(v);
		else if (!strcmp(a, "--keeps")) keeps = atoi(v);
		else if (!strcmp(a, "--tail")) tail_n = atol(v);
		else if (!strcmp(a, "--tail-fresh")) tail_fresh = atoi(v);
		else if (!strcmp(a, "--tail-due")) tail_due = atol(v);
		else if (!strcmp(a, "--tail-capture-due")) tail_cap_due = atol(v);
		else if (!strcmp(a, "--buffer")) out_buffer = atol(v);
		else if (!strcmp(a, "--map-after-ms")) map_after_ms = atol(v);
		else if (!strcmp(a, "--maps")) maps_most = atol(v);
		else if (!strcmp(a, "--stale-map-ms")) stale_after_ms = atol(v);
		else if (!strcmp(a, "--cut-late-ms")) sscanf(v, "%ld:%ld", &cut_late_after, &cut_late_ms);
		else if (!strcmp(a, "--kept-cut-remap")) sscanf(v, "%ld:%ld", &remap_after_ms, &remap_ms);
		else if (!strcmp(a, "--declare-after-ms")) {
			declare_after = atol(v);
			const char *c = strchr(v, ':');
			declare_ms = c ? atof(c + 1) : 0;
		}
		else if (!strcmp(a, "--deepen-after-ms")) deepen_after_ms = atol(v);
		else if (!strcmp(a, "--offset-after-ms")) {
			offset_after = atol(v);
			const char *c = strchr(v, ':');
			offset_to_ms = c ? atof(c + 1) : 0;
		}
		else if (!strcmp(a, "--proto")) proto = (uint32_t)atoi(v);
		else if (!strcmp(a, "--beside-at-ms")) {
			for (const char *c = v; c && *c && beside_n < 8; c = strchr(c, ',') ? strchr(c, ',') + 1 : NULL)
				beside_at[beside_n++] = atol(c);
		}
		else if (!strcmp(a, "--capture")) cap_b = atol(v);
		else if (!strcmp(a, "--capture-low")) cap_low = atol(v);
		else if (!strcmp(a, "--capture-set")) cap_set = atol(v);
		else if (!strcmp(a, "--capture-poll")) cap_poll = !strcmp(v, "drain") ? -1 : !strcmp(v, "ring") ? -2 : atol(v);
		else if (!strcmp(a, "--capture-skip")) cap_skip = atol(v);
		else if (!strcmp(a, "--capture-drop")) cap_drop = atol(v);
		else if (!strcmp(a, "--capture-late-cut")) cap_late_cut_ms = atof(v);
		else if (!strcmp(a, "--capture-exact")) cap_exact = atol(v);
		else if (!strcmp(a, "--capture-late")) {
			cap_late_ms = atof(v);
			const char *c = strchr(v, ':');
			cap_late_pm = c ? atol(c + 1) : 0;
		}
		else
			continue;
		i++;
	}
	if (!sock_path || (!out_name && !bye_only)) {
		fprintf(stderr, "usage: yse-render-stub --sock @S --out PCM [...]\n");
		return 2;
	}
	if (log_path)
		lg = fopen(log_path, "a");
	cap_declared_ms = declared_ms;
	cap_lead_ms = lead_ms;
	int sock = socket(AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC, 0);
	struct sockaddr_un sa = { .sun_family = AF_UNIX };
	size_t n = strlen(sock_path);
	memcpy(sa.sun_path, sock_path, n);
	socklen_t len = sizeof(sa);
	if (sock_path[0] == '@') {
		sa.sun_path[0] = 0;
		len = offsetof(struct sockaddr_un, sun_path) + n;
	}
	for (int t = 0; connect(sock, (struct sockaddr *)&sa, len) < 0; t++) {
		if (t > 200) {
			perror("connect");
			return 1;
		}
		usleep(10000);
	}
	if (bye_only) {
		struct yse_rmsg b = { .type = YSE_RMSG_BYE, .proto = proto };
		send(sock, &b, sizeof(b), MSG_NOSIGNAL);
		close(sock);
		return 0;
	}
	struct yse_rmsg h = { .type = YSE_RMSG_HELLO, .proto = proto, .codecs = codecs, .flags = (no_pause ? 0 : YSE_RFLAG_PAUSES) | (keeps ? YSE_RFLAG_KEEPS : 0) | (beside ? YSE_RFLAG_BESIDE : 0),
			      .vs_offset_ns = (int64_t)(offset_ms * 1e6), .lead_ns = (int64_t)(lead_ms * 1e6),
			      .declared_ns = (int64_t)(declared_ms * 1e6) };
	send(sock, &h, sizeof(h), MSG_NOSIGNAL);
	uint64_t t0 = now_raw();
	LOG("attached at %llu", (unsigned long long)t0);
	for (;;) {
		struct pollfd p = { sock, POLLIN, 0 };
		poll(&p, 1, 1);
		if (p.revents & (POLLIN | POLLHUP))
			take(sock);
		/* --from-ring: nothing timed before the first ring came */
		long ms = from_ring && !first_ring_at ? -1 : (long)((now_raw() - (from_ring ? first_ring_at : t0)) / 1000000);
		/* frozen: connected, but it reads and acknowledges nothing (a
		 * renderer hung, or busy, while a cut waits for it) */
		int frozen = freeze_after >= 0 && (long)ms >= freeze_after;
		/* --gap-at-ms T --gap-ms D: from T for D ms it reads and writes nothing, then goes on
		 * where it was (the renderer's set rebuild mid-film: its output written nothing that long) */
		int in_gap = gap_at >= 0 && (long)ms >= gap_at && (long)ms < gap_at + gap_ms;
		static int gap_said;
		if (in_gap && !gap_said) {
			gap_said = 1;
			LOG("gap of %ld ms at %llu", gap_ms, (unsigned long long)now_raw());
		}
		frozen |= in_gap;
		for (int s = 0; s < YSE_MAX_STREAMS && !frozen; s++)
			if (rings[s].h)
				pass(&rings[s]);
		for (int s = 0; s < YSE_MAX_STREAMS; s++)
			if (rings[s].h && rings[s].paused && rings[s].deepen_at && now_raw() >= rings[s].deepen_at)
				ask_deepen(sock, &rings[s]);
		if (declare_after >= 0 && first_ring_at && now_raw() - first_ring_at >= (uint64_t)declare_after * 1000000ull) {
			h.type = YSE_RMSG_SET;
			h.declared_ns = (int64_t)(declare_ms * 1e6);
			send(sock, &h, sizeof(h), MSG_NOSIGNAL);
			LOG("declared %.1f ms at %llu", declare_ms, (unsigned long long)now_raw());
			declare_after = -1;
		}
		if (beside_k < beside_n && first_ring_at && now_raw() - first_ring_at >= (uint64_t)beside_at[beside_k] * 1000000ull) {
			h.type = YSE_RMSG_SET;
			h.flags ^= YSE_RFLAG_BESIDE;
			send(sock, &h, sizeof(h), MSG_NOSIGNAL);
			LOG("beside %d at %llu", (h.flags & YSE_RFLAG_BESIDE) ? 1 : 0, (unsigned long long)now_raw());
			beside_k++;
		}
		if (offset_after >= 0 && first_ring_at && now_raw() - first_ring_at >= (uint64_t)offset_after * 1000000ull) {
			h.type = YSE_RMSG_SET;
			h.vs_offset_ns = (int64_t)(offset_to_ms * 1e6);
			send(sock, &h, sizeof(h), MSG_NOSIGNAL);
			LOG("offset %.1f ms at %llu", offset_to_ms, (unsigned long long)now_raw());
			offset_after = -1;
		}
		if (die_after >= 0 && (long)ms >= die_after) {
			LOG("dies at %llu", (unsigned long long)now_raw());
			_exit(3);
		}
		/* --quit-after-ms T: as a renderer stopping before its BYE was sent first (SIGTERM):
		 * it stops writing, its output left open and running --linger-ms (its player torn
		 * down before its PCM closes), then closes it and exits with no BYE (the socket goes) */
		if (quit_after >= 0 && (long)ms >= quit_after) {
			LOG("quits at %llu", (unsigned long long)now_raw());
			if (linger_ms > 0)
				usleep((useconds_t)linger_ms * 1000);
			for (int s = 0; s < YSE_MAX_STREAMS; s++)
				if (rings[s].out)
					snd_pcm_close(rings[s].out);
			LOG("closed at %llu", (unsigned long long)now_raw());
			_exit(0);
		}
		if ((bye_after >= 0 && (long)ms >= bye_after) || (bye_file && access(bye_file, F_OK) == 0)) {
			/* --close-before-bye-ms N: its output closed first and its BYE N ms after (a
			 * renderer whose player is torn down before it says goodbye, or one preempted
			 * between the two): the output's stream goes before the renderer does */
			if (close_before_bye >= 0) {
				for (int s = 0; s < YSE_MAX_STREAMS; s++)
					if (rings[s].out) {
						snd_pcm_close(rings[s].out);
						rings[s].out = NULL;
					}
				LOG("output closed at %llu", (unsigned long long)now_raw());
				usleep((useconds_t)close_before_bye * 1000);
			}
			struct yse_rmsg b = { .type = YSE_RMSG_BYE, .proto = proto };
			send(sock, &b, sizeof(b), MSG_NOSIGNAL);
			LOG("bye at %llu", (unsigned long long)now_raw());
			/* --linger-ms N: as a renderer after its BYE: it writes nothing more and its output
			 * stays open and running N ms (its fade heard, its player torn down before its PCM
			 * closes) */
			if (linger_ms > 0)
				usleep((useconds_t)linger_ms * 1000);
			for (int s = 0; s < YSE_MAX_STREAMS; s++)
				if (rings[s].out)
					snd_pcm_close(rings[s].out);
			return 0;
		}
	}
}
