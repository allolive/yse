// SPDX-License-Identifier: GPL-2.0-or-later
/* pcm_yse: the yacer sync engine's ALSA ioplug PCM (it runs inside the player).
 *
 *   pcm.x { type yse  holder "@yse-holder"  ctl "hw:CARD=YSE"  codec_control "Audio Codec"
 *           page "/run/yse/page"  AES0 .. AES3 }
 *
 * The player's frames go into a ring this plugin owns (memfd); the holder (and
 * the core behind it) take them at the output clock. snd_pcm_delay() is
 * answered from the holder's timeline at the driver point (yse_shm.h):
 *   told = max(e - X(now), 0) + (wpos - c_e) - hide + pending,
 * never below one period + 2 ms; past the client's underrun (its last frame
 * heard, its stop threshold reached) -EPIPE, as a hardware PCM in XRUN.
 */
/* the stall bound: no read from a running stream with frames waiting, the
 * core saying it waits on nothing (yse_stream.core_waits), for longer than
 * the core bounds its own waits that are not on purpose: a landing waits for
 * its cut at most CORE_CUT_NET_NS (core/src/engine.rs FILL_WAIT_DEFECT_NS:
 * said as a DEFECT, finished on the floor, the stream read at the core's next
 * tick), and a core that misses its beat for longer than the holder's hang
 * bound (half the stream's ring less a period: holder hang_ns, the least over
 * its streams, so at most this stream's) is killed and the holder takes the
 * stream. The bound is the two (stall_ns); the timer wakes a waiting poll */
#define CORE_CUT_NET_NS 2000000000ull
#define STALL_WAKE_NS 250000000L
#define _GNU_SOURCE
#include <alsa/asoundlib.h>
#include <alsa/pcm_external.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/eventfd.h>
#include <sys/timerfd.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <syslog.h>
#include <time.h>
#include <unistd.h>

#include "yse_shm.h"
#include "yse_route.h"
#include "yse_card.h"

/* the told delay's floor: one period plus this margin; the
 * engine holds the real fill there, the plugin reports exact values */
#define CLAMP_MARGIN_NS 2000000ull
/* retries of the player page's seqlock (Kodi's marks: a failed read is
 * taken at the next write) */
#define TL_RETRIES 64
/* a timeline read waits out the holder's write (tl_read): it spins this
 * long, then sleeps TL_NAP_NS at a time, and leaves the last good sample
 * only to a holder gone or stopped inside its write for TL_WAIT_NS (the
 * bound of the plugin's other waits on the holder) */
#define TL_SPIN_NS 20000ull
#define TL_NAP_NS 20000l
#define TL_WAIT_NS 5000000000ull

struct yse {
	snd_pcm_ioplug_t io;
	char holder_path[108];
	char ctl_name[64];
	char codec_ctl[44];
	/* the direct fallback (no holder): the PCMs it opens, "" = the AML card's
	 * own hdmi / surround71 through its alsa configuration; the SoC family,
	 * 0 = /proc/cpuinfo */
	char direct_hdmi[YSE_PCM_NAME], direct_s71[YSE_PCM_NAME];
	long direct_family;
	char page_path[256];
	uint32_t role; /* enum yse_stream_role: "role render" in the config is the renderer's own output */
	uint8_t aes[4];
	int have_aes;

	int sock;
	struct yse_caps caps;

	int memfd, evfd;
	/* the stall bound: a timer wakes the player's poll even when the engine
	 * signals nothing, and the read position's last move is watched */
	int tfd;
	uint64_t r_seen, r_seen_ns;
	/* since when the core has said it waits on purpose, the read position unmoved (0: not) */
	uint64_t waits_ns;
	struct yse_stream *st;
	size_t map_len;
	uint8_t *ring;

	struct yse_kpage *kp;
	size_t kp_len;
	uint32_t kp_flush, kp_gen; /* last seen */
	uint32_t kp_mode;          /* the display mode last seen */
	uint32_t hide_mode;        /* the display mode hide_cur was taken for */
	int hide_mode_ok;          /* hide_cur was taken with a page (its mode known) */

	snd_pcm_uframes_t boundary;
	uint64_t w64, appl_last; /* unwrapped appl_ptr */
	uint32_t gen;
	int64_t hide_cur;

	/* the last good timeline sample, for the extrapolation */
	int tl_ok;
	struct yse_timeline tl_last;
	/* the promise in force (mirrors the stream's pr_ fields) */
	int pr_valid;
	uint32_t pr_gen, pr_latch;
	uint64_t pr_wpos;
	int64_t pr_e;
	int64_t pr_shift; /* the timeline's hide_shift the promise was made with */
	/* the timed start (yse_stream spot_*): the last request taken, and when the
	 * stream's content last started (a generation's first write, or the first
	 * after the page's flush mark): a request before it is not for the next */
	uint32_t spot_done;
	uint64_t content_ns;

	uint64_t clamp_frames;
	snd_pcm_uframes_t stop_threshold; /* the client's, read at prepare */
	int xrun;
	/* tl_fallbacks: delays told from the last good sample (no consistent
	 * timeline: the holder gone or stopped); tl_waits: naps a read took
	 * waiting out a write */
	unsigned long clamp_hits, tl_fallbacks, tl_waits;
	/* frames a rewind asked back that the consumer had read: what was written for them dropped */
	unsigned long long rewound_read;
	/* snd_pcm_pause(1): the delay as at the pause, while held */
	int paused;
	snd_pcm_sframes_t paused_delay;
	int holder_lost;
	int verbose;
	int stall_bound; /* the config's stall_bound: on unless "stall_bound false" (see engine_stalled) */
	FILE *trace; /* YSE_PLUGIN_TRACE: every poll_revents (tests) */
	int slot;    /* the holder's slot for this stream (the trace's, the core's trace's s) */
};

static uint64_t now_raw_ns(void)
{
	struct timespec ts;
	clock_gettime(CLOCK_MONOTONIC_RAW, &ts);
	return (uint64_t)ts.tv_sec * 1000000000ull + ts.tv_nsec;
}

/* A step of the device's open or close said when it took this long (on the
 * box every step takes a few ms; a film start once waited 1.13 s between
 * Kodi's sink init and its device open): to syslog, Kodi's own log not
 * taking ALSA's lines unless its audio component is logged. Never on the
 * write path */
#define SLOW_STEP_NS 10000000ull

static void step_said(const char *what, uint64_t t0, const char *more)
{
	uint64_t took = now_raw_ns() - t0;
	if (took >= SLOW_STEP_NS)
		syslog(LOG_USER | LOG_INFO, "yse plugin: %s took %.1f ms%s%s", what, took / 1e6, more && *more ? ": " : "", more ? more : "");
}

static void sleep_ns(long ns)
{
	struct timespec ts = { ns / 1000000000l, ns % 1000000000l };
	while (nanosleep(&ts, &ts) < 0 && errno == EINTR)
		;
}

/* ---- the holder link ------------------------------------------------- */

static int sock_connect(const char *path)
{
	struct sockaddr_un sa = { .sun_family = AF_UNIX };
	int s = socket(AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC, 0);
	if (s < 0)
		return -errno;
	snprintf(sa.sun_path, sizeof(sa.sun_path), "%s", path);
	socklen_t len = sizeof(sa);
	if (sa.sun_path[0] == '@') {
		sa.sun_path[0] = 0;
		len = offsetof(struct sockaddr_un, sun_path) + strlen(path);
	}
	if (connect(s, (struct sockaddr *)&sa, len) < 0) {
		int e = -errno;
		close(s);
		return e;
	}
	return s;
}

static int msg_send(int s, const struct yse_msg *m, const int *fds, int nfds)
{
	struct iovec iov = { (void *)m, sizeof(*m) };
	char cbuf[CMSG_SPACE(sizeof(int) * 2)];
	struct msghdr h = { .msg_iov = &iov, .msg_iovlen = 1 };
	if (nfds) {
		memset(cbuf, 0, sizeof(cbuf));
		h.msg_control = cbuf;
		h.msg_controllen = CMSG_SPACE(sizeof(int) * nfds);
		struct cmsghdr *c = CMSG_FIRSTHDR(&h);
		c->cmsg_level = SOL_SOCKET;
		c->cmsg_type = SCM_RIGHTS;
		c->cmsg_len = CMSG_LEN(sizeof(int) * nfds);
		memcpy(CMSG_DATA(c), fds, sizeof(int) * nfds);
	}
	return sendmsg(s, &h, MSG_NOSIGNAL) == (ssize_t)sizeof(*m) ? 0 : -errno;
}

/* a reply within timeout_ms, or -ETIMEDOUT */
static int msg_recv(int s, struct yse_msg *m, int timeout_ms)
{
	struct pollfd p = { s, POLLIN, 0 };
	int r = poll(&p, 1, timeout_ms);
	if (r <= 0)
		return r == 0 ? -ETIMEDOUT : -errno;
	ssize_t n = recv(s, m, sizeof(*m), 0);
	if (n == 0)
		return -EPIPE;
	if (n != (ssize_t)sizeof(*m))
		return n < 0 ? -errno : -EPROTO;
	return 0;
}

static int holder_alive(struct yse *y)
{
	struct pollfd p = { y->sock, 0, 0 };
	if (y->sock < 0)
		return 0;
	if (poll(&p, 1, 0) < 0)
		return 0;
	return !(p.revents & (POLLHUP | POLLERR | POLLNVAL));
}

/* ---- the player page -------------------------------------------------- */

static void page_map(struct yse *y)
{
	/* the renderer's own output is no player stream: Kodi's flushes are not its own */
	if (y->kp || !y->page_path[0] || y->role == YSE_ROLE_RENDER)
		return;
	int fd = open(y->page_path, O_RDONLY | O_CLOEXEC);
	if (fd < 0)
		return;
	struct stat sb;
	/* the proto-1 part: the marks it reads (a proto-2 page adds the timed
	 * start's fields, the core's) */
	if (fstat(fd, &sb) == 0 && (size_t)sb.st_size >= offsetof(struct yse_kpage, start_seq)) {
		void *p = mmap(NULL, offsetof(struct yse_kpage, start_seq), PROT_READ, MAP_SHARED, fd, 0);
		if (p != MAP_FAILED) {
			y->kp = p;
			y->kp_len = offsetof(struct yse_kpage, start_seq);
		}
	}
	close(fd);
	if (y->kp && y->kp->magic != YSE_KPAGE_MAGIC) {
		munmap(y->kp, y->kp_len);
		y->kp = NULL;
	}
}

/* flush_gen, gen and the display mode, consistent (mode may be NULL); 0 if no page */
static int page_marks_mode(struct yse *y, uint32_t *flush, uint32_t *gen, uint32_t *mode)
{
	if (!y->kp)
		return 0;
	for (int i = 0; i < TL_RETRIES; i++) {
		uint32_t s1 = atomic_load_explicit(&y->kp->seq, memory_order_acquire);
		if (s1 & 1)
			continue;
		uint32_t f = y->kp->flush_gen, g = y->kp->gen, m = y->kp->display_mode;
		atomic_thread_fence(memory_order_acquire);
		if (atomic_load_explicit(&y->kp->seq, memory_order_relaxed) == s1) {
			*flush = f;
			*gen = g;
			if (mode)
				*mode = m;
			return 1;
		}
	}
	return 0;
}

static int page_marks(struct yse *y, uint32_t *flush, uint32_t *gen)
{
	return page_marks_mode(y, flush, gen, NULL);
}

/* ---- latches ---------------------------------------------------------- */

/* `spot`: a SPOT latch's insertion (frames of the carrier ahead of the first frame) */
static void latch_push_spot(struct yse *y, uint32_t kind, uint64_t wpos, int64_t spot)
{
	struct yse_stream *st = y->st;
	uint32_t seq = atomic_load_explicit(&st->latch_seq, memory_order_relaxed) + 1;
	struct yse_latch *l = &st->latch[seq % YSE_LATCHES];
	/* A LAND in the display mode H was taken for (a pause, a resume, trick play) keeps H: it
	 * cuts nothing, so a change of H would go in as silence inside the programme (the rig:
	 * a delta learned while the stream played, 1036 frames inserted at a pause's restart).
	 * H changes at a cut (GEN, FLUSH), or at a LAND into another display mode */
	int keep = kind == YSE_LATCH_DROP || kind == YSE_LATCH_SPOT ||
		   (kind == YSE_LATCH_LAND && y->hide_mode_ok && y->kp_mode == y->hide_mode);
	int64_t hide = keep ? y->hide_cur : atomic_load(&st->hide_next);
	if (!keep) {
		y->hide_mode = y->kp_mode;
		y->hide_mode_ok = y->kp != NULL;
	}
	l->kind = kind;
	l->gen = y->gen;
	l->wpos = wpos;
	l->hide = hide;
	l->keep = keep; /* proto 5: the live re-lands' shift stays across it */
	/* GEN and FLUSH: the cut rebuilds the pipeline from the driver point, the
	 * H inserted before goes with it, so the whole H goes in again; LAND
	 * cuts nothing and moves by the difference; DROP keeps nothing to move */
	l->insert = kind == YSE_LATCH_GEN || kind == YSE_LATCH_FLUSH ? hide
		    : kind == YSE_LATCH_DROP ? 0
		    : kind == YSE_LATCH_SPOT ? spot
		    : hide - y->hide_cur;
	y->hide_cur = hide;
	/* a latch moves where the next frame goes: a new promise follows. Not a
	 * SPOT: its insertion is counted from the promise in force (pending until
	 * applied), which stands */
	if (kind != YSE_LATCH_SPOT)
		y->pr_valid = 0;
	atomic_store_explicit(&st->latch_seq, seq, memory_order_release);
	if (y->verbose)
		fprintf(stderr, "yse: latch %u kind %u gen %u wpos %llu hide %lld insert %lld\n", seq, kind, y->gen,
			(unsigned long long)wpos, (long long)l->hide, (long long)l->insert);
}

static void latch_push(struct yse *y, uint32_t kind, uint64_t wpos)
{
	latch_push_spot(y, kind, wpos, 0);
}

/* ---- the told delay --------------------------------------------------- */

/* A consistent copy of the timeline. The holder publishes it every tick
 * under its seqlock, a handful of stores and a clock read (in the rig 37 ns
 * on average, up to 0.8 us); a read that starts inside finds the sequence
 * odd until the write ends. A count of retries is no bound on that: 64 of
 * them took 20 ns to 2.5 us, so a write that outlasted them (one
 * interrupted or preempted inside) left the read with no copy, and the
 * delay was told from the sample before, a period old, whose driver point
 * stops at that sample's x_end: the frames played since were told again.
 * So the read waits the write out, which ends within the holder's tick
 * unless the holder is gone or stopped: spinning a moment, then sleeping
 * (the player can be real-time on the holder's core, where a spin would
 * keep the write from ending). -EAGAIN only then; the caller keeps its last
 * good sample */
static int tl_read(struct yse *y, struct yse_timeline *out)
{
	struct yse_timeline *t = &y->st->tl;
	uint64_t t0 = 0;
	for (;;) {
		uint32_t s1 = atomic_load_explicit(&t->seq, memory_order_acquire);
		if (s1 & 1) {
			uint64_t now = now_raw_ns();
			if (!t0)
				t0 = now;
			else if (now - t0 >= TL_SPIN_NS) {
				if (now - t0 >= TL_WAIT_NS || !holder_alive(y))
					return -EAGAIN;
				y->tl_waits++;
				sleep_ns(TL_NAP_NS);
			}
			continue;
		}
		out->running = t->running;
		out->gen = t->gen;
		out->latch_applied = t->latch_applied;
		out->x0 = t->x0;
		out->t0_ns = t->t0_ns;
		out->ns_per_frame_q32 = t->ns_per_frame_q32;
		out->e = t->e;
		out->c_e = t->c_e;
		out->e_client = t->e_client;
		out->pub_ns = t->pub_ns;
		out->x_end = t->x_end;
		out->hide_shift = t->hide_shift;
		out->repay_from = t->repay_from;
		out->repay_ppb = t->repay_ppb;
		out->repay_left_q32 = t->repay_left_q32;
		atomic_thread_fence(memory_order_acquire);
		if (atomic_load_explicit(&t->seq, memory_order_relaxed) == s1)
			return 0;
	}
}

/* the stream frame at the driver point at now: the published line, run on
 * while running, never past x_end (past the last frame written to the
 * backend playing, only its silence fill plays) */
static double tl_x(const struct yse_timeline *tl, uint64_t now)
{
	double x = (double)tl->x0;
	if (tl->running == 1 && now > tl->t0_ns && tl->ns_per_frame_q32) {
		x += (double)(now - tl->t0_ns) * 4294967296.0 / (double)tl->ns_per_frame_q32;
		double end = (double)tl->x_end;
		if (end < (double)tl->x0)
			end = (double)tl->x0;
		if (x > end)
			x = end;
	}
	return x;
}

/* The timed start in force (yse_stream spot_*): the engine answered the
 * player's start with the instant the stream's next content start plays, as
 * told; asked after the last content start, not taken yet. 1 and the
 * instant, else 0 */
static int64_t rnd(double v)
{
	return (int64_t)(v >= 0 ? v + 0.5 : v - 0.5);
}

static int spot_armed(struct yse *y, uint64_t *at, uint32_t *seq)
{
	struct yse_stream *st = y->st;
	/* a seqlock (yse_shm.h): seq, the fields, seq again; 0 while the core writes them (as
	 * read before its answer). Read plainly after the seq alone, an answer written over an
	 * earlier one mixed the two: the new seq with the old instant, or the reverse. A seq that
	 * moved between the reads is read again: the core wrote a whole answer meanwhile */
	for (int tries = 0; tries < 4; tries++) {
		uint32_t q = atomic_load_explicit(&st->spot_seq, memory_order_acquire);
		if (!q)
			return 0;
		uint64_t pub = *(volatile uint64_t *)&st->spot_pub_ns;
		int64_t a = *(volatile int64_t *)&st->spot_at_ns;
		atomic_thread_fence(memory_order_acquire);
		if (atomic_load_explicit(&st->spot_seq, memory_order_relaxed) != q)
			continue;
		if (q == y->spot_done || pub <= y->content_ns || a <= 0)
			return 0;
		*at = (uint64_t)a;
		*seq = q;
		return 1;
	}
	return 0;
}

static int64_t told_frames_now(struct yse *y);
static double told_exact(struct yse *y, uint64_t *at);

/* frames, exact (before the clamp), at the instant after the timeline copy.
 * A timed start armed (spot_armed): the first frame is told the instant the
 * engine answered, where it is placed (yse_transfer), as long as that lies
 * past where it would go */
static int64_t told_frames(struct yse *y)
{
	int64_t d = told_frames_now(y);
	uint64_t at;
	uint32_t q;
	if (spot_armed(y, &at, &q)) {
		uint64_t now = now_raw_ns();
		int64_t spot = at > now ? rnd((double)(at - now) * (double)y->st->rate / 1e9) : 0;
		if (spot > d)
			d = spot;
	}
	return d;
}

/* frames, exact (before the clamp), at the instant after the timeline
 * copy (a read that waited out the holder's write tells the frames as at
 * its end, not at its start) */
static int64_t told_frames_now(struct yse *y)
{
	uint64_t at;
	double told = told_exact(y, &at);
	return (int64_t)(told >= 0 ? told + 0.5 : told - 0.5);
}

/* the told delay unrounded, and in *at the instant it is told for */
static double told_exact(struct yse *y, uint64_t *at)
{
	struct yse_timeline tl;
	int ok = tl_read(y, &tl) == 0;
	uint64_t now = now_raw_ns();
	*at = now;
	if (ok) {
		y->tl_last = tl;
		y->tl_ok = 1;
	} else {
		y->tl_fallbacks++; /* extrapolate from the last good sample: same formula, later now */
		if (!y->tl_ok)
			return (double)atomic_load(&y->st->wpos) - (double)y->hide_cur;
		tl = y->tl_last;
	}
	struct yse_stream *st = y->st;
	double x = tl_x(&tl, now);
	uint64_t wpos = atomic_load_explicit(&st->wpos, memory_order_relaxed);
	uint64_t c_e = tl.gen == y->gen ? tl.c_e : 0;
	/* latches the consumer has not applied yet: their insertion is not in e */
	int64_t pending = 0;
	uint32_t ls = atomic_load_explicit(&st->latch_seq, memory_order_acquire);
	for (uint32_t s = tl.latch_applied + 1; (int32_t)(ls - s) >= 0 && ls - s < YSE_LATCHES; s++)
		pending += st->latch[s % YSE_LATCHES].insert;
	/* The promise: the end of the timeline this delay counts (e, after the
	 * client frame c_e). Pads the holder adds past it before the core's next
	 * frames go in are cut then, so every pad is told or cut. While nothing
	 * new is committed (c_e the same: a carrier between a prepare and the
	 * first write, a pause) the promise stands, so every delay tells the
	 * same place, as long as it lies far enough ahead of the driver point
	 * for the cut (promise_keep); past that a new one is made from this
	 * timeline, which counts the pads so far. */
	/* soft-held (running 2): the driver point and the told delay stand,
	 * counted from the driver point with no pad in them; no promise is kept
	 * across it (the release places the held frames, the next timeline is
	 * the promise's) */
	if (tl.running == 2)
		y->pr_valid = 0;
	else if (tl.gen == y->gen) {
		double keep = (double)st->promise_keep;
		/* renewed when the consumer applied a latch: its insertion is in e
		 * from then on and no longer pending, though c_e may not move */
		/* and when a live re-land moved the end with the shift (silence inserted: e moved,
		 * c_e did not): the promise's e is the timeline's from then on */
		if (!y->pr_valid || y->pr_gen != y->gen || y->pr_wpos != tl.c_e || y->pr_latch != tl.latch_applied ||
		    y->pr_shift != tl.hide_shift || (double)y->pr_e - x < keep) {
			y->pr_valid = 1;
			y->pr_gen = y->gen;
			y->pr_wpos = tl.c_e;
			y->pr_latch = tl.latch_applied;
			y->pr_shift = tl.hide_shift;
			y->pr_e = tl.e;
			uint32_t q = atomic_load_explicit(&st->pr_seq, memory_order_relaxed);
			atomic_store_explicit(&st->pr_seq, q + 1, memory_order_relaxed);
			atomic_thread_fence(memory_order_release);
			st->pr_gen = y->gen;
			st->pr_wpos = tl.c_e;
			st->pr_e = tl.e;
			atomic_store_explicit(&st->pr_seq, q + 2, memory_order_release);
		}
		tl.e = y->pr_e;
	}
	double ahead = (double)tl.e - x;
	if (ahead < 0)
		ahead = 0;
	/* a repay under way (proto 7): the frames written since the timeline counted it are heard
	 * that much sooner (x0 counts it for those written before) */
	double sooner = 0;
	if (tl.repay_ppb > 0 && tl.gen == y->gen && wpos > tl.repay_from) {
		double r = (double)tl.repay_ppb * 1e-9;
		double left = (double)tl.repay_left_q32 / 4294967296.0;
		sooner = (double)(wpos - tl.repay_from) * r / (1.0 + r);
		if (sooner > left)
			sooner = left;
	}
	/* the live re-lands' shift (proto 5): what they moved the content by, hidden as H is, so
	 * the told delay never moves at one; published with the end it moved */
	return ahead + ((double)wpos - (double)c_e) - (double)y->hide_cur - (double)tl.hide_shift + (double)pending - sooner;
}

static int client_xrun(struct yse *y, snd_pcm_ioplug_t *io);

static int yse_delay(snd_pcm_ioplug_t *io, snd_pcm_sframes_t *delayp)
{
	struct yse *y = io->private_data;
	if (!y->st) {
		*delayp = 0;
		return 0;
	}
	/* exact: the engine holds the real fill at one period +
	 * 2 ms after the first period of a generation, so nothing is raised here;
	 * under the floor is only counted */
	if (y->paused) {
		/* held: nothing plays that the player wrote, so the delay stands
		 * where the pause left it, as a hardware PCM's does */
		*delayp = y->paused_delay;
		return 0;
	}
	/* The client's underrun (client_xrun: its last frame heard, its stop
	 * threshold within the buffer): a hardware PCM is in XRUN there and its
	 * delay call returns -EPIPE (the kernel's snd_pcm_delay: do_pcm_hwsync),
	 * the state moved by the call that found it. alsa-lib's ioplug hands
	 * snd_pcm_delay straight to this callback, with no state check of its
	 * own, so it is said here. The timeline would tell the card's silence
	 * fill past the last frame (e - X: 24 to 26 frames on the rig, moving
	 * with the fill), never 0, and a client polling the delay for its end
	 * never saw it. Kodi's sink ignores the return (its delay stays 0) and
	 * recovers at its next write, as from the pointer's -EPIPE */
	if (client_xrun(y, io)) {
		snd_pcm_ioplug_set_state(io, SND_PCM_STATE_XRUN);
		return -EPIPE;
	}
	int64_t d = told_frames(y);
	if (d < (int64_t)y->clamp_frames)
		y->clamp_hits++;
	if (d < 0)
		d = 0;
	*delayp = d;
	return 0;
}

/* ---- callbacks -------------------------------------------------------- */

/* snd_pcm_pause (ioplug reports SND_PCM_INFO_PAUSE because this exists).
 * enable: the core takes nothing more of the ring; what the player wrote is
 * held for the resume and nothing of it is cut; the output goes on under the
 * carrier (pause bursts for a bitstream, silence for PCM); what the engine's
 * pipeline already held (its target, a core and a holder tick and their
 * lateness) plays out. disable: the core takes the ring on from where it
 * stopped; the delay is told from the timeline again. A drop while paused
 * cuts what is held (yse_stop); a close is a drop. */
static int yse_pause(snd_pcm_ioplug_t *io, int enable)
{
	struct yse *y = io->private_data;
	if (!y->st)
		return -EBADFD;
	if (enable) {
		snd_pcm_sframes_t d = 0;
		yse_delay(io, &d);
		y->paused_delay = d;
		y->paused = 1;
		atomic_store(&y->st->state, YSE_ST_PAUSED);
	} else {
		y->paused = 0;
		y->pr_valid = 0; /* the carrier ran on: a new promise from the timeline */
		/* the stall bound counts from the resume (engine_stalled): the time paused is no
		 * stall. Its count stood at the last pointer read before the pause, and nothing
		 * reads the pointer while paused; a read right after the resume, the engine not
		 * yet taking the stream again (the core's hold on the renderer route released a
		 * holder tick later), counted the whole pause: the renderer's output, paused 4.0 s
		 * in a long hold on the rig, was put in XRUN at its resume and what it held cut.
		 * The core's wait on purpose counts from the resume as well (waits_ns): a pause
		 * longer than YSE_CORE_WAIT_MOST_NS counted into it bounded the wait at once */
		y->r_seen_ns = 0;
		y->waits_ns = 0;
		atomic_store(&y->st->state, YSE_ST_RUNNING);
	}
	if (y->verbose)
		fprintf(stderr, "yse: %s (delay %ld)\n", enable ? "paused" : "resumed", (long)y->paused_delay);
	return 0;
}

static int yse_start(snd_pcm_ioplug_t *io)
{
	struct yse *y = io->private_data;
	snd_pcm_sw_params_t *sw;
	snd_pcm_sw_params_alloca(&sw);
	if (snd_pcm_sw_params_current(io->pcm, sw) == 0)
		snd_pcm_sw_params_get_stop_threshold(sw, &y->stop_threshold);
	atomic_store(&y->st->state, YSE_ST_RUNNING);
	return 0;
}

/* snd_pcm_drop (and the drop that follows a drain): what is not yet past the
 * driver point is cut, the carrier stays (spec v1 §2.6.5, kept) */
static int yse_stop(snd_pcm_ioplug_t *io)
{
	struct yse *y = io->private_data;
	y->paused = 0;
	if (!y->st)
		return 0;
	uint64_t w = atomic_load(&y->st->wpos);
	if (atomic_load(&y->st->state) != YSE_ST_SETUP)
		latch_push(y, YSE_LATCH_DROP, w);
	atomic_store(&y->st->state, YSE_ST_SETUP);
	return 0;
}

/* frames written and not yet past the driver point (the frames a hardware
 * PCM's hw_ptr has not reached), for the xrun rule */
static int64_t unplayed(struct yse *y)
{
	struct yse_timeline tl;
	int ok = tl_read(y, &tl) == 0;
	uint64_t now = now_raw_ns();
	if (!ok) {
		if (!y->tl_ok)
			return 1;
		tl = y->tl_last;
	}
	uint64_t wpos = atomic_load(&y->st->wpos);
	uint64_t c_e = tl.gen == y->gen ? tl.c_e : 0;
	double x = tl_x(&tl, now);
	double ahead = (double)tl.e_client - x;
	if (ahead < 0)
		ahead = 0;
	/* c_e past wpos: a drop runs (a landing's, or a live re-land's larger than the player
	 * had written) and takes the player's frames as it writes them, none of them played.
	 * What it owes the drop is no frame of its own unplayed, nor one played: what plays
	 * meanwhile is what the engine has ahead, and the player's underrun is that running out */
	int64_t written = (int64_t)wpos - (int64_t)c_e;
	if (written < 0)
		written = 0;
	return written + (int64_t)ahead;
}

/* the stall bound for this stream (see CORE_CUT_NET_NS) */
static uint64_t stall_ns(const struct yse_stream *st)
{
	uint64_t hang = st->ring_frames > st->period_frames && st->rate
		? (uint64_t)(st->ring_frames - st->period_frames) * 1000000000ull / st->rate / 2 : 0;
	return CORE_CUT_NET_NS + hang;
}

/* The engine took nothing from a running stream with frames waiting for
 * longer than any route takes (a defect: on the box a stream left on the
 * renderer route with no renderer was never read, and Kodi's sink waited in
 * poll for ever, its flushes and inits timing out). Reported as an xrun, so
 * the player recovers (it prepares again), and said as the defect it is.
 * Counted only while the core that owns the stream says it waits on nothing
 * (yse_stream.core_waits): a wait the core makes on purpose is no stall
 * (build 30d on the box, the bound with no such word: a DEFECT 2.1 to 2.2 s
 * into every film start and seek, an xrun, the sound 2 s late). On unless the
 * config says "stall_bound false". */
static int engine_stalled(struct yse *y, uint64_t now)
{
	if (!y->stall_bound)
		return 0;
	if (atomic_load(&y->st->state) != YSE_ST_RUNNING) {
		y->r_seen_ns = 0;
		y->waits_ns = 0;
		return 0;
	}
	uint64_t w = atomic_load(&y->st->wpos), r = atomic_load(&y->st->rpos);
	/* a core gone leaves its word behind: the holder takes the stream (owner) */
	uint32_t waits = atomic_load(&y->st->owner) == YSE_OWNER_CORE ? atomic_load(&y->st->core_waits) : 0;
	/* the engine still playing what it took of this stream (its timeline
	 * running in this generation, past it frames it took and has not played)
	 * is not stalled: a full ring then is the player waiting for room, as a
	 * hardware PCM's would (a soft hold's release plays what it held first:
	 * 3.2 s in the rig, the ring left unread meanwhile) */
	struct yse_timeline tl;
	int playing = 0;
	if (tl_read(y, &tl) == 0 && tl.gen == y->gen && tl.running == 1 && tl.ns_per_frame_q32) {
		double x = (double)tl.x0;
		if (now > tl.t0_ns)
			x += (double)(now - tl.t0_ns) * 4294967296.0 / (double)tl.ns_per_frame_q32;
		playing = (double)tl.e_client > x;
	}
	/* (a wait on purpose restarts the count: the bound counts from its end, or from the longest
	 * the core waits on purpose, YSE_CORE_WAIT_MOST_NS: a word it never takes back, its read
	 * position unmoved, held Kodi's write 22 to 113 s on the box, 12-09. Past it the timeline
	 * the wait tells, running on past what the player wrote, is no playing either: a
	 * renderer-latency hold tells the player's frames played from its start on, unread) */
	if (!waits || w == r || r != y->r_seen)
		y->waits_ns = 0;
	else if (!y->waits_ns)
		y->waits_ns = now;
	int waits_bounded = waits && y->waits_ns && now - y->waits_ns > YSE_CORE_WAIT_MOST_NS;
	if (w == r || ((playing || waits) && !waits_bounded) || !y->r_seen_ns || r != y->r_seen) {
		y->r_seen = r;
		y->r_seen_ns = now;
		return 0;
	}
	if (now - y->r_seen_ns < stall_ns(y->st))
		return 0;
	if (!y->xrun)
		SNDERR("yse: DEFECT: the engine took nothing from this stream for %.1f s (%llu frames waiting%s): an xrun, so the player recovers",
		       (now - (waits_bounded ? y->waits_ns : y->r_seen_ns)) / 1e9, (unsigned long long)(w - r),
		       waits_bounded ? ", the core saying it waits past the longest it waits" : "");
	return 1;
}

/* an underrun is the client's, reported as hardware reports it: with
 * avail at the stop threshold (Kodi: the buffer, so when the last written
 * frame has played) the PCM goes to XRUN and writes return -EPIPE */
static int client_xrun(struct yse *y, snd_pcm_ioplug_t *io)
{
	if (atomic_load(&y->st->state) == YSE_ST_RUNNING && y->stop_threshold <= io->buffer_size) {
		int64_t u = unplayed(y);
		if (y->xrun || u <= (int64_t)(io->buffer_size - y->stop_threshold)) {
			if (!y->xrun && y->verbose)
				fprintf(stderr, "yse: xrun (%lld frames unplayed)\n", (long long)u);
			y->xrun = 1;
			return 1;
		}
	}
	return 0;
}

static snd_pcm_sframes_t yse_pointer(snd_pcm_ioplug_t *io)
{
	struct yse *y = io->private_data;
	if (y->st && engine_stalled(y, now_raw_ns())) {
		y->xrun = 1;
		return -EPIPE;
	}
	if (client_xrun(y, io))
		return -EPIPE;
	/* the holder is gone: nothing takes the ring any more. An error moves
	 * the PCM to XRUN (a drain to its drop), so a write or a wait returns
	 * instead of waiting for a pointer that never moves; the player's
	 * recovery reopens the device */
	if (!holder_alive(y)) {
		if (!y->holder_lost && y->verbose)
			fprintf(stderr, "yse: the holder is gone\n");
		y->holder_lost = 1;
		return -ENODEV;
	}
	uint64_t r = atomic_load_explicit(&y->st->rpos, memory_order_acquire);
	/* unwrapped up to the boundary (BOUNDARY_WA): a pointer taken modulo the
	 * buffer is ambiguous when the consumer moved a whole buffer between two
	 * calls; never an error (no error while the holder lives) */
	return (snd_pcm_sframes_t)(y->boundary ? r % y->boundary : r % io->buffer_size);
}

static uint64_t appl_unwrapped(struct yse *y)
{
	snd_pcm_uframes_t a = y->io.appl_ptr;
	if (a >= y->appl_last)
		y->w64 += a - y->appl_last;
	else if (y->boundary && y->appl_last - a > y->boundary / 2)
		y->w64 += y->boundary - y->appl_last + a; /* wrapped at the boundary */
	else
		y->w64 -= y->appl_last - a; /* a rewind */
	y->appl_last = a;
	return y->w64;
}

static void ring_put(struct yse *y, uint64_t at, const uint8_t *src, uint64_t n)
{
	struct yse_stream *st = y->st;
	uint32_t fb = st->frame_bytes;
	uint64_t done = 0;
	while (done < n) {
		uint64_t pos = (at + done) % st->ring_frames;
		uint64_t k = n - done;
		if (k > st->ring_frames - pos)
			k = st->ring_frames - pos;
		if (src)
			memcpy(y->ring + pos * fb, src + done * fb, k * fb);
		else
			memset(y->ring + pos * fb, 0, k * fb);
		done += k;
	}
}

/* after a flush latch: until the consumer took it and the holder published a
 * timeline after the cut, a delay would still count the tail being cut. The
 * first write after a seek waits for it (a core and a holder tick). Bounded,
 * like the generation acknowledgement. */
static void wait_cut(struct yse *y, uint32_t seq)
{
	uint64_t t0 = now_raw_ns(), seen = 0;
	for (;;) {
		uint64_t now = now_raw_ns();
		if (!seen && (int32_t)(atomic_load(&y->st->latch_done) - seq) >= 0)
			seen = now;
		if (seen) {
			struct yse_timeline tl;
			if (tl_read(y, &tl) == 0 && tl.pub_ns > seen)
				return;
		}
		if (now - t0 > 5000000000ull || !holder_alive(y))
			return;
		sleep_ns(100000);
	}
}

/* 1: the player's flush mark (a FLUSH latch at w: new content from it) */
static int check_page(struct yse *y, uint64_t w)
{
	uint32_t f, g, m;
	if (!page_marks_mode(y, &f, &g, &m))
		return 0;
	y->kp_mode = m;
	if (f != y->kp_flush) {
		y->kp_flush = f;
		y->kp_gen = g;
		latch_push(y, YSE_LATCH_FLUSH, w);
		wait_cut(y, atomic_load(&y->st->latch_seq));
		return 1;
	}
	if (g != y->kp_gen)
		latch_push(y, YSE_LATCH_LAND, w);
	y->kp_gen = g;
	return 0;
}

static snd_pcm_sframes_t yse_transfer(snd_pcm_ioplug_t *io, const snd_pcm_channel_area_t *areas,
				      snd_pcm_uframes_t offset, snd_pcm_uframes_t size)
{
	struct yse *y = io->private_data;
	struct yse_stream *st = y->st;
	uint64_t published = atomic_load_explicit(&st->wpos, memory_order_relaxed);
	uint64_t w = appl_unwrapped(y);
	snd_pcm_uframes_t skip = 0;
	if (w > published) /* snd_pcm_forward skipped frames: they hold silence, not stale bytes */
		ring_put(y, published, NULL, w - published);
	else if (w < published) {
		uint64_t r = atomic_load(&st->rpos);
		if (w < r) {
			/* a rewind into frames the consumer has read: alsa-lib's ioplug takes any
			 * rewind, and a client's rewindable is answered from the pointer as its
			 * last write left it. Those frames play; what is written for them is
			 * dropped, so the client's count stays the stream's and what follows goes
			 * where its delay was told. (Placed after them, the next transfer's w,
			 * the client's count, lay that much under the stream's end: wpos moved
			 * back under what the consumer had read, and the frames landed over the
			 * ones written since.) */
			skip = r - w < size ? (snd_pcm_uframes_t)(r - w) : size;
			if (!y->rewound_read)
				SNDERR("yse: a rewind went %llu frames into what the engine had read: what was written for them is dropped",
				       (unsigned long long)(r - w));
			y->rewound_read += skip;
			w += skip;
			if (w < r) {
				/* none of this transfer is past what was read: nothing unread is left */
				atomic_store_explicit(&st->wpos, r, memory_order_release);
				return size;
			}
		}
	}
	/* wpos is w before a latch can be put at w: a consumer waits for
	 * wpos >= the latch's wpos, and a flush latch is waited for here */
	if (w != published)
		atomic_store_explicit(&st->wpos, w, memory_order_release);
	/* the first transfer after the player's flush or generation mark is the
	 * boundary: its first frame is the first one after it */
	int flushed = check_page(y, w);
	/* a content start (a generation's first write, or the first after the
	 * flush mark), the timed start's first frame if the engine answered one
	 * since the last: carrier ahead of it up to the instant answered (a SPOT
	 * latch, after any cut the page's marks made above), so it plays there,
	 * as the delay told it */
	uint64_t spot_at;
	uint32_t spot_q;
	int content_start = w == 0 || flushed;
	int spot = content_start && spot_armed(y, &spot_at, &spot_q);
	if (content_start)
		y->content_ns = now_raw_ns();
	if (spot) {
		y->spot_done = spot_q;
		/* the instant answered against where a frame written now plays, both at the one
		 * instant the told delay is for and unrounded: read a little later, or each rounded,
		 * a first frame on the instant to a fraction of a frame was said 1 frame late
		 * (0.02 ms; the rig under a full suite's load, the frame measured on time) */
		uint64_t now;
		double told = told_exact(y, &now);
		double want = ((double)spot_at - (double)now) * (double)st->rate / 1e9;
		int64_t n = rnd(want - told);
		/* at the content start it is for (w: 0 after a prepare, the flush mark's
		 * position after a flush), a position latch as a LAND is: the core applies
		 * it there and never stops a bitstream unit short for it */
		if (n > 0)
			latch_push_spot(y, YSE_LATCH_SPOT, w, n);
		/* (a timed start placed as answered is the normal case: said when verbose; one
		 * that came too late is the defect, said always) */
		if (n >= 0) {
			if (y->verbose)
				fprintf(stderr, "yse: timed start %u: the first frame %.2f ms after where it would go, at the instant answered (%.2f ms from now)\n",
					spot_q, (double)n * 1e3 / st->rate, want * 1e3 / st->rate);
		} else
			SNDERR("yse: DEFECT: timed start %u: the first frame came %.2f ms too late for the instant answered: it plays that much after it",
			       spot_q, (double)-n * 1e3 / st->rate);
	}
	const uint8_t *src = (const uint8_t *)areas[0].addr + (areas[0].first + areas[0].step * (offset + skip)) / 8;
	ring_put(y, w, src, size - skip);
	atomic_store_explicit(&st->wpos, w + size - skip, memory_order_release);
	return size;
}

static int read_codec(struct yse *y, uint32_t *codec)
{
	snd_ctl_t *ctl;
	*codec = YSE_CODEC_UNKNOWN;
	if (!y->ctl_name[0] || snd_ctl_open(&ctl, y->ctl_name, 0) < 0)
		return -ENODEV;
	snd_ctl_elem_value_t *v;
	snd_ctl_elem_value_alloca(&v);
	snd_ctl_elem_value_set_interface(v, SND_CTL_ELEM_IFACE_MIXER);
	snd_ctl_elem_value_set_name(v, y->codec_ctl);
	int err = snd_ctl_elem_read(ctl, v);
	if (err == 0)
		*codec = snd_ctl_elem_value_get_enumerated(v, 0);
	snd_ctl_close(ctl);
	return err;
}

static void unmap_stream(struct yse *y)
{
	if (y->st) {
		atomic_store(&y->st->state, YSE_ST_CLOSED);
		munmap(y->st, y->map_len);
		y->st = NULL;
	}
	if (y->memfd >= 0)
		close(y->memfd);
	if (y->evfd >= 0)
		close(y->evfd);
	if (y->tfd >= 0)
		close(y->tfd);
	y->memfd = y->evfd = y->tfd = -1;
}

static int yse_hw_params_do(snd_pcm_ioplug_t *io, snd_pcm_hw_params_t *params)
{
	struct yse *y = io->private_data;
	(void)params;
	unmap_stream(y);
	uint32_t fb = snd_pcm_format_physical_width(io->format) / 8 * io->channels;
	if (!fb)
		return -EINVAL;
	uint64_t ring_off = (sizeof(struct yse_stream) + 4095) & ~4095ull;
	y->map_len = ring_off + (uint64_t)io->buffer_size * fb;
	y->memfd = memfd_create("yse-stream", MFD_CLOEXEC);
	y->evfd = eventfd(0, EFD_NONBLOCK | EFD_CLOEXEC);
	y->tfd = timerfd_create(CLOCK_MONOTONIC, TFD_NONBLOCK | TFD_CLOEXEC);
	if (y->tfd >= 0) {
		struct itimerspec it = { { 0, STALL_WAKE_NS }, { 0, STALL_WAKE_NS } };
		timerfd_settime(y->tfd, 0, &it, NULL);
	}
	if (y->memfd < 0 || y->evfd < 0 || ftruncate(y->memfd, y->map_len) < 0) {
		unmap_stream(y);
		return -ENOMEM;
	}
	void *p = mmap(NULL, y->map_len, PROT_READ | PROT_WRITE, MAP_SHARED, y->memfd, 0);
	if (p == MAP_FAILED) {
		unmap_stream(y);
		return -ENOMEM;
	}
	y->st = p;
	y->ring = (uint8_t *)p + ring_off;
	struct yse_stream *st = y->st;
	st->proto = YSE_PROTO;
	st->rate = io->rate;
	st->channels = io->channels;
	st->format = io->format;
	st->frame_bytes = fb;
	st->ring_frames = io->buffer_size;
	st->period_frames = io->period_size;
	memcpy(st->aes, y->aes, 4);
	st->iec = y->have_aes && (y->aes[0] & IEC958_AES0_NONAUDIO);
	/* the codec Kodi set before the open, in its pre-open AML step */
	uint32_t codec = YSE_CODEC_UNKNOWN;
	/* the renderer's own output is PCM it made: the player's codec control and
	 * its page (flushes, landings) are the player stream's, never this one's */
	if (y->role != YSE_ROLE_RENDER)
		read_codec(y, &codec);
	if (codec == YSE_CODEC_UNKNOWN && !st->iec)
		codec = io->channels > 2 ? YSE_CODEC_MULTI_CHANNEL_LPCM : YSE_CODEC_STEREO_PCM;
	st->codec = codec;
	st->ring_off = ring_off;
	st->map_len = y->map_len;
	st->client_pid = getpid();
	st->role = y->role;
	st->tl.ns_per_frame_q32 = (uint64_t)((1e9 / io->rate) * 4294967296.0);
	st->magic = YSE_STREAM_MAGIC;
	y->clamp_frames = io->period_size + (CLAMP_MARGIN_NS * io->rate + 999999999ull) / 1000000000ull;
	y->gen = 0;
	y->hide_cur = 0;
	y->tl_ok = 0;
	page_map(y);

	struct yse_msg m = { .type = YSE_MSG_ATTACH, .proto = YSE_PROTO };
	int fds[2] = { y->memfd, y->evfd };
	int err = msg_send(y->sock, &m, fds, 2);
	if (err == 0)
		err = msg_recv(y->sock, &m, 2000);
	if (err == 0 && m.type != YSE_MSG_ATTACHED)
		err = m.type == YSE_MSG_ERROR ? (int)m.a : -EPROTO;
	if (err < 0) {
		SNDERR("yse: attach to the holder failed: %s", snd_strerror(err));
		unmap_stream(y);
		return err;
	}
	y->slot = (int)m.a;
	return 0;
}

static int yse_hw_free(snd_pcm_ioplug_t *io)
{
	struct yse *y = io->private_data;
	unmap_stream(y);
	return 0;
}

/* the consumer acknowledges a generation: the core, or the holder within its
 * hang detection while the core is dead. Bounded; an error only
 * when the holder is gone. */
/* the core acknowledges in the tick that made up the floor; the holder
 * publishes that fill at its next tick (a millisecond at most), and only a
 * timeline with the generation's latches applied tells it, so the wait ends
 * there: the first delay counts the floor */
static int wait_ack(struct yse *y, uint32_t gen)
{
	uint64_t t0 = now_raw_ns();
	uint32_t seq = atomic_load(&y->st->latch_seq);
	for (;;) {
		struct yse_timeline tl;
		if (atomic_load(&y->st->ack_gen) == gen && tl_read(y, &tl) == 0 && tl.gen == gen &&
		    (int32_t)(tl.latch_applied - seq) >= 0)
			return 0;
		uint64_t waited = now_raw_ns() - t0;
		if (!holder_alive(y))
			return -EIO;
		if (waited > 5000000000ull) {
			SNDERR("yse: no acknowledgement of generation %u within 5 s", gen);
			return -EIO;
		}
		sleep_ns(100000);
	}
}

static int yse_prepare_do(snd_pcm_ioplug_t *io)
{
	struct yse *y = io->private_data;
	struct yse_stream *st = y->st;
	if (!st)
		return -EBADFD;
	snd_pcm_sw_params_t *sw;
	snd_pcm_sw_params_alloca(&sw);
	if (snd_pcm_sw_params_current(io->pcm, sw) == 0) {
		snd_pcm_sw_params_get_boundary(sw, &y->boundary);
		snd_pcm_sw_params_get_stop_threshold(sw, &y->stop_threshold);
	}
	y->xrun = 0;
	y->r_seen_ns = 0;
	y->waits_ns = 0;
	page_map(y);
	/* Order: state, wpos, the GEN latch and generation, the consumer's
	 * acknowledgement. wpos goes to 0 first (B16 had it last): a consumer
	 * still in the old generation then sees nothing past its read position,
	 * and one in the new generation never sees the old wpos, so it may take
	 * the frames written before snd_pcm_start (a backend already playing a
	 * carrier) without replaying old ones. */
	atomic_store(&st->state, YSE_ST_PREPARED);
	y->w64 = 0;
	y->appl_last = io->appl_ptr; /* ioplug reset it before calling us */
	atomic_store(&st->wpos, 0);
	y->gen++;
	{
		/* the display mode the GEN's H is taken for */
		uint32_t f, g, m;
		y->hide_mode_ok = 0;
		if (page_marks_mode(y, &f, &g, &m))
			y->kp_mode = m;
	}
	latch_push(y, YSE_LATCH_GEN, 0);
	atomic_store(&st->gen, y->gen);
	int err = wait_ack(y, y->gen);
	if (err < 0)
		return err;
	uint32_t f, g;
	if (page_marks(y, &f, &g)) { /* marks before the first frame belong to this generation */
		y->kp_flush = f;
		y->kp_gen = g;
	}
	return 0;
}

/* the last frame is past the driver point: ALSA's drain contract, bounded by
 * the delay it had (the output never stops while the holder lives).
 * Nothing written since the prepare: no frame to play out, drained at once,
 * as a hardware PCM's drain of an empty buffer is. The timeline cannot say
 * it on the renderer route: with no mapping (none comes for a stream nothing
 * was read from) its driver point is the renderer's declared latency behind
 * what it read, standing (render.rs publish_timeline: the promise the told
 * delay is made of), and never reaches the end it waits for */
static int drained(struct yse *y, uint64_t now)
{
	uint64_t wpos = atomic_load(&y->st->wpos);
	if (!wpos)
		return 1;
	struct yse_timeline tl;
	if (tl_read(y, &tl) < 0)
		return 0;
	if (tl.gen != y->gen || tl.c_e < wpos)
		return 0;
	double x = tl_x(&tl, now);
	return x >= (double)tl.e_client;
}

static int yse_drain_do(snd_pcm_ioplug_t *io)
{
	struct yse *y = io->private_data;
	struct yse_stream *st = y->st;
	if (atomic_load(&st->state) == YSE_ST_PREPARED && atomic_load(&st->wpos))
		atomic_store(&st->state, YSE_ST_RUNNING);
	atomic_store(&st->state, YSE_ST_DRAINING);
	uint64_t t0 = now_raw_ns();
	int64_t d0 = told_frames(y) + y->hide_cur;
	uint64_t limit = (uint64_t)(d0 > 0 ? d0 : 0) * 1000000000ull / io->rate + 1000000000ull;
	for (;;) {
		uint64_t now = now_raw_ns();
		if (drained(y, now))
			break;
		if (!holder_alive(y)) {
			if (y->verbose)
				fprintf(stderr, "yse: drain: the holder is gone\n");
			return -ENODEV;
		}
		if (now - t0 > limit) {
			if (y->verbose)
				fprintf(stderr, "yse: drain stopped waiting after %.1f ms\n", (now - t0) / 1e6);
			break;
		}
		sleep_ns(500000);
	}
	return 0;
}

/* the eventfd the consumer signals, and the holder's socket: its hang-up
 * wakes a writer waiting for room the dead holder would never make */
static int yse_poll_count(snd_pcm_ioplug_t *io)
{
	struct yse *y = io->private_data;
	return y->tfd >= 0 ? 3 : 2;
}

static int yse_poll_desc(snd_pcm_ioplug_t *io, struct pollfd *pfd, unsigned int space)
{
	struct yse *y = io->private_data;
	if (space < 2)
		return -EINVAL;
	pfd[0] = (struct pollfd){ y->evfd, POLLIN, 0 };
	pfd[1] = (struct pollfd){ y->sock, 0, 0 }; /* POLLHUP and POLLERR are always reported */
	if (y->tfd >= 0 && space >= 3) {
		pfd[2] = (struct pollfd){ y->tfd, POLLIN, 0 }; /* the stall bound's wake */
		return 3;
	}
	return 2;
}

static int yse_poll_revents(snd_pcm_ioplug_t *io, struct pollfd *pfd, unsigned int nfds, unsigned short *revents)
{
	struct yse *y = io->private_data;
	uint64_t v;
	if (nfds >= 2 && (pfd[1].revents & (POLLHUP | POLLERR | POLLNVAL))) {
		/* the holder is gone: woken so the pointer reports it */
		*revents = POLLOUT | POLLERR;
		return 0;
	}
	int drained = 0;
	if (pfd[0].revents & POLLIN)
		while (read(y->evfd, &v, sizeof(v)) == sizeof(v))
			drained++;
	if (nfds >= 3 && (pfd[2].revents & POLLIN))
		while (read(y->tfd, &v, sizeof(v)) == sizeof(v))
			;
	if (engine_stalled(y, now_raw_ns())) {
		/* XRUN first: alsa-lib's wait reads the PCM's state on POLLERR and
		 * returns -EPIPE only for XRUN; still RUNNING, it returned -EIO,
		 * which snd_pcm_recover does not take for an xrun */
		y->xrun = 1;
		snd_pcm_ioplug_set_state(io, SND_PCM_STATE_XRUN);
		*revents = POLLOUT | POLLERR;
		return 0;
	}
	/* the client's underrun, as the pointer says it, said to a writer waiting
	 * here too: alsa-lib reads the pointer only once the device says POLLOUT,
	 * and the ring may be full with every frame in it told played (a switch
	 * to the renderer holds the ring until the renderer's latency is
	 * measured, the told timeline running on meanwhile). On the box (batch 2)
	 * that took 3.5 s at a Virtual Sound On, its timeline run out after
	 * 0.2 s, and Kodi's write waited in poll the whole time: its audio player
	 * timed out and resynchronised by -2268 ms. Woken by the core once the
	 * timeline has run out, or by the timer */
	if (io->state == SND_PCM_STATE_RUNNING && client_xrun(y, io)) {
		snd_pcm_ioplug_set_state(io, SND_PCM_STATE_XRUN);
		*revents = POLLOUT | POLLERR;
		return 0;
	}
	uint64_t w = atomic_load(&y->st->wpos), r = atomic_load(&y->st->rpos);
	uint64_t avail = io->buffer_size - (w - r);
	snd_pcm_sw_params_t *sw;
	snd_pcm_uframes_t amin = io->period_size;
	snd_pcm_sw_params_alloca(&sw);
	if (snd_pcm_sw_params_current(io->pcm, sw) == 0)
		snd_pcm_sw_params_get_avail_min(sw, &amin);
	*revents = (avail >= amin || io->state != SND_PCM_STATE_RUNNING) ? POLLOUT : 0;
	if (y->trace)
		fprintf(y->trace, "p %llu w %llu r %llu avail %llu amin %lu in %d drained %d out %d pcm %p slot %d\n",
			(unsigned long long)now_raw_ns(), (unsigned long long)w, (unsigned long long)r, (unsigned long long)avail,
			(unsigned long)amin, !!(pfd[0].revents & POLLIN), drained, !!(*revents & POLLOUT), (void *)y, y->slot),
			fflush(y->trace);
	return 0;
}

static snd_pcm_chmap_query_t **yse_query_chmaps(snd_pcm_ioplug_t *io)
{
	struct yse *y = io->private_data;
	(void)io;
	if (!y->caps.chmaps_n)
		return NULL;
	snd_pcm_chmap_query_t **q = calloc(y->caps.chmaps_n + 1, sizeof(*q));
	if (!q)
		return NULL;
	for (uint32_t i = 0; i < y->caps.chmaps_n; i++) {
		uint32_t n = y->caps.chmaps[i].n;
		q[i] = malloc(sizeof(snd_pcm_chmap_query_t) + n * sizeof(unsigned int));
		if (!q[i]) {
			snd_pcm_free_chmaps(q);
			return NULL;
		}
		q[i]->type = SND_CHMAP_TYPE_FIXED;
		q[i]->map.channels = n;
		for (uint32_t c = 0; c < n; c++)
			q[i]->map.pos[c] = y->caps.chmaps[i].pos[c];
	}
	return q;
}

static snd_pcm_chmap_t *yse_get_chmap(snd_pcm_ioplug_t *io)
{
	struct yse *y = io->private_data;
	uint32_t n = 0;
	const uint32_t *pos = NULL;
	if (y->st && y->st->chmap_n) {
		n = y->st->chmap_n;
		pos = y->st->chmap;
	} else {
		for (uint32_t i = 0; i < y->caps.chmaps_n; i++)
			if (y->caps.chmaps[i].n == io->channels) {
				n = io->channels;
				pos = y->caps.chmaps[i].pos;
				break;
			}
	}
	if (!pos)
		return NULL;
	snd_pcm_chmap_t *m = malloc(sizeof(*m) + n * sizeof(unsigned int));
	if (!m)
		return NULL;
	m->channels = n;
	for (uint32_t c = 0; c < n; c++)
		m->pos[c] = pos[c];
	return m;
}

/* the player's choice goes to the core, which sets it on the backend; a
 * bitstream is never remapped */
static int yse_set_chmap(snd_pcm_ioplug_t *io, const snd_pcm_chmap_t *map)
{
	struct yse *y = io->private_data;
	if (!y->st || map->channels != io->channels || map->channels > YSE_MAX_CH)
		return -EINVAL;
	for (uint32_t i = 0; i < y->caps.chmaps_n; i++) {
		if (y->caps.chmaps[i].n != map->channels)
			continue;
		if (memcmp(y->caps.chmaps[i].pos, map->pos, map->channels * sizeof(unsigned int)) == 0) {
			memcpy(y->st->chmap, map->pos, map->channels * sizeof(unsigned int));
			y->st->chmap_n = map->channels;
			return 0;
		}
	}
	return -EINVAL;
}

static int yse_close_do(snd_pcm_ioplug_t *io)
{
	struct yse *y = io->private_data;
	if (y->verbose)
		fprintf(stderr, "yse: close: delays under the floor %lu, timeline fallbacks %lu, timeline naps %lu, frames rewound into what was read %llu\n", y->clamp_hits, y->tl_fallbacks, y->tl_waits, y->rewound_read);
	/* closed while paused: a drop, what was held goes */
	if (y->st && y->paused)
		yse_stop(io);
	unmap_stream(y);
	if (y->kp)
		munmap(y->kp, y->kp_len);
	if (y->sock >= 0)
		close(y->sock);
	free(y);
	return 0;
}

static int yse_hw_params(snd_pcm_ioplug_t *io, snd_pcm_hw_params_t *params)
{
	uint64_t t0 = now_raw_ns();
	int err = yse_hw_params_do(io, params);
	step_said("hw_params (the stream made with the holder)", t0, NULL);
	return err;
}

static int yse_prepare(snd_pcm_ioplug_t *io)
{
	uint64_t t0 = now_raw_ns();
	int err = yse_prepare_do(io);
	step_said("the prepare", t0, NULL);
	return err;
}

static int yse_drain(snd_pcm_ioplug_t *io)
{
	uint64_t t0 = now_raw_ns();
	int err = yse_drain_do(io);
	step_said("the drain", t0, NULL);
	return err;
}

static int yse_close(snd_pcm_ioplug_t *io)
{
	uint64_t t0 = now_raw_ns();
	int err = yse_close_do(io);
	step_said("the close", t0, NULL);
	return err;
}

static const snd_pcm_ioplug_callback_t yse_cb = {
	.start = yse_start,
	.stop = yse_stop,
	.pause = yse_pause,
	.pointer = yse_pointer,
	.transfer = yse_transfer,
	.close = yse_close,
	.hw_params = yse_hw_params,
	.hw_free = yse_hw_free,
	.prepare = yse_prepare,
	.drain = yse_drain,
	.poll_descriptors_count = yse_poll_count,
	.poll_descriptors = yse_poll_desc,
	.poll_revents = yse_poll_revents,
	.delay = yse_delay,
	.query_chmaps = yse_query_chmaps,
	.get_chmap = yse_get_chmap,
	.set_chmap = yse_set_chmap,
};

static int cfg_string(snd_config_t *n, char *dst, size_t len)
{
	const char *s;
	if (snd_config_get_string(n, &s) < 0)
		return -EINVAL;
	snprintf(dst, len, "%s", s);
	return 0;
}

/* No holder, or one with nothing to offer: the player gets the AML card's
 * own PCM, as it did before the engine. Which of the card's PCMs, and the
 * HDMI TX source and codec controls, by Kodi's own rule (yse_route.h) from
 * the codec the player set before the open; the channel status goes in as
 * the card's hdmi device takes it (its AES arguments). It stays the AML PCM
 * until the player closes it. */
static int open_direct(struct yse *y, snd_pcm_t **pcmp, snd_pcm_stream_t stream, int mode)
{
	uint32_t codec;
	read_codec(y, &codec);
	int iec = y->have_aes && (y->aes[0] & IEC958_AES0_NONAUDIO);
	unsigned channels = codec == YSE_CODEC_MULTI_CHANNEL_LPCM ? 8 : 2;
	uint32_t family = y->direct_family > 0 ? (uint32_t)y->direct_family : yse_soc_family();
	struct yse_route r;
	if (yse_route_of(family, iec, codec, channels, &r) < 0) {
		/* a bitstream whose codec nobody set: Kodi's own default for its AML step */
		r.role = YSE_ROLE_HDMI;
		r.source = YSE_SRC_SPDIF_B;
		r.codec = YSE_CODEC_STEREO_PCM;
	}
	char card[64] = "", name[YSE_PCM_NAME];
	const char *given = r.role == YSE_ROLE_SURROUND71 ? y->direct_s71 : y->direct_hdmi;
	if (given[0]) {
		snprintf(name, sizeof(name), "%s", given);
	} else {
		if (yse_aml_card_id(card, sizeof(card)) < 0) {
			SNDERR("yse: no holder and no AML card to fall back to");
			return -ENODEV;
		}
		if (r.role == YSE_ROLE_SURROUND71)
			snprintf(name, sizeof(name), "surround71:CARD=%s,DEV=0", card);
		else if (y->have_aes)
			snprintf(name, sizeof(name), "hdmi:CARD=%s,DEV=0,AES0=0x%02x,AES1=0x%02x,AES2=0x%02x,AES3=0x%02x", card,
				 y->aes[0], y->aes[1], y->aes[2], y->aes[3]);
		else
			snprintf(name, sizeof(name), "hdmi:CARD=%s,DEV=0", card);
		/* the card's controls before the open, as Kodi's pre-open step sets them */
		char hwn[80];
		snprintf(hwn, sizeof(hwn), "hw:CARD=%s", card);
		snd_ctl_t *ctl;
		if (snd_ctl_open(&ctl, hwn, 0) == 0) {
			for (int k = 0; k < YSE_ROUTE_CONTROLS; k++) {
				int e = yse_set_enum(ctl, yse_route_control[k], yse_route_control_value(&r, k));
				if (e < 0)
					SNDERR("yse: direct: \"%s\": %s", yse_route_control[k], snd_strerror(e));
			}
			snd_ctl_close(ctl);
		}
	}
	int err = snd_pcm_open(pcmp, name, stream, mode);
	if (err < 0)
		SNDERR("yse: no holder; the direct %s did not open: %s", name, snd_strerror(err));
	else if (y->verbose)
		fprintf(stderr, "yse: no holder: direct to %s (codec %u)\n", name, r.codec);
	return err;
}

SND_PCM_PLUGIN_DEFINE_FUNC(yse)
{
	snd_config_iterator_t i, next;
	struct yse *y = calloc(1, sizeof(*y));
	int err;
	(void)root;
	if (!y)
		return -ENOMEM;
	y->sock = y->memfd = y->evfd = y->tfd = -1;
	y->stall_bound = 1;
	snprintf(y->holder_path, sizeof(y->holder_path), "%s", YSE_HOLDER_SOCK_DEFAULT);
	snprintf(y->ctl_name, sizeof(y->ctl_name), "hw:CARD=YSE");
	snprintf(y->codec_ctl, sizeof(y->codec_ctl), "Audio Codec");
	snprintf(y->page_path, sizeof(y->page_path), "/run/yse/page");
	y->verbose = getenv("YSE_PLUGIN_VERBOSE") != NULL;
	if (getenv("YSE_PLUGIN_TRACE"))
		y->trace = fopen(getenv("YSE_PLUGIN_TRACE"), "a");
	snd_config_for_each(i, next, conf) {
		snd_config_t *n = snd_config_iterator_entry(i);
		const char *id;
		long v;
		if (snd_config_get_id(n, &id) < 0)
			continue;
		if (!strcmp(id, "comment") || !strcmp(id, "type") || !strcmp(id, "hint"))
			continue;
		if (!strcmp(id, "stall_bound")) {
			int b = snd_config_get_bool(n);
			if (b >= 0) {
				y->stall_bound = b;
				continue;
			}
		}
		if (!strcmp(id, "holder") && cfg_string(n, y->holder_path, sizeof(y->holder_path)) == 0)
			continue;
		if (!strcmp(id, "ctl") && cfg_string(n, y->ctl_name, sizeof(y->ctl_name)) == 0)
			continue;
		if (!strcmp(id, "codec_control") && cfg_string(n, y->codec_ctl, sizeof(y->codec_ctl)) == 0)
			continue;
		if (!strcmp(id, "page") && cfg_string(n, y->page_path, sizeof(y->page_path)) == 0)
			continue;
		if (!strcmp(id, "direct_hdmi") && cfg_string(n, y->direct_hdmi, sizeof(y->direct_hdmi)) == 0)
			continue;
		if (!strcmp(id, "direct_surround71") && cfg_string(n, y->direct_s71, sizeof(y->direct_s71)) == 0)
			continue;
		if (!strcmp(id, "direct_family") && snd_config_get_integer(n, &y->direct_family) == 0)
			continue;
		if (!strcmp(id, "role")) {
			char r[16];
			if (cfg_string(n, r, sizeof(r)) == 0 && (!strcmp(r, "player") || !strcmp(r, "render"))) {
				y->role = !strcmp(r, "render") ? YSE_ROLE_RENDER : YSE_ROLE_PLAYER;
				continue;
			}
		}
		if (!strncmp(id, "AES", 3) && id[3] >= '0' && id[3] <= '3' && !id[4]) {
			if (snd_config_get_integer(n, &v) == 0) {
				y->aes[id[3] - '0'] = v;
				y->have_aes = 1;
			}
			continue;
		}
		SNDERR("yse: unknown field %s", id);
		free(y);
		return -EINVAL;
	}
	if (stream != SND_PCM_STREAM_PLAYBACK) {
		free(y);
		return -EINVAL;
	}
	/* what the backends offer, as the core advertises it through the holder */
	uint64_t t_open = now_raw_ns();
	y->sock = sock_connect(y->holder_path);
	uint64_t t_connected = now_raw_ns();
	if (y->sock < 0) {
		err = open_direct(y, pcmp, stream, mode);
		free(y);
		return err;
	}
	struct yse_msg m = { .type = YSE_MSG_HELLO, .proto = YSE_PROTO };
	for (int tries = 0;; tries++) {
		m.type = YSE_MSG_HELLO;
		if ((err = msg_send(y->sock, &m, NULL, 0)) < 0 || (err = msg_recv(y->sock, &m, 2000)) < 0)
			break;
		if (m.type == YSE_MSG_CAPS && m.caps.valid)
			break;
		if (tries >= 20) { /* 2 s for a core to advertise */
			err = -EAGAIN;
			break;
		}
		sleep_ns(100000000);
	}
	if (err < 0 || m.type != YSE_MSG_CAPS) {
		SNDERR("yse: the holder has no capabilities: %s; direct to the card", snd_strerror(err < 0 ? err : -EAGAIN));
		close(y->sock);
		y->sock = -1;
		err = open_direct(y, pcmp, stream, mode);
		free(y);
		return err;
	}
	y->caps = m.caps;

	y->io.version = SND_PCM_IOPLUG_VERSION;
	y->io.name = "yacer sync engine";
	y->io.callback = &yse_cb;
	y->io.private_data = y;
	y->io.mmap_rw = 0;
	y->io.flags = SND_PCM_IOPLUG_FLAG_MONOTONIC | SND_PCM_IOPLUG_FLAG_BOUNDARY_WA;
	if ((err = snd_pcm_ioplug_create(&y->io, name, stream, mode)) < 0) {
		close(y->sock);
		free(y);
		return err;
	}
	static const unsigned int acc[] = { SND_PCM_ACCESS_RW_INTERLEAVED };
	unsigned int fmts[16], rates[16];
	for (uint32_t k = 0; k < y->caps.formats_n && k < 16; k++)
		fmts[k] = y->caps.formats[k];
	for (uint32_t k = 0; k < y->caps.rates_n && k < 16; k++)
		rates[k] = y->caps.rates[k];
	if ((err = snd_pcm_ioplug_set_param_list(&y->io, SND_PCM_IOPLUG_HW_ACCESS, 1, acc)) < 0 ||
	    (err = snd_pcm_ioplug_set_param_list(&y->io, SND_PCM_IOPLUG_HW_FORMAT, y->caps.formats_n, fmts)) < 0 ||
	    (err = snd_pcm_ioplug_set_param_minmax(&y->io, SND_PCM_IOPLUG_HW_CHANNELS, y->caps.ch_min, y->caps.ch_max)) < 0 ||
	    (err = snd_pcm_ioplug_set_param_list(&y->io, SND_PCM_IOPLUG_HW_RATE, y->caps.rates_n, rates)) < 0 ||
	    (err = snd_pcm_ioplug_set_param_minmax(&y->io, SND_PCM_IOPLUG_HW_PERIOD_BYTES, 64, 1024 * 1024)) < 0 ||
	    (err = snd_pcm_ioplug_set_param_minmax(&y->io, SND_PCM_IOPLUG_HW_PERIODS, 2, 64)) < 0 ||
	    (err = snd_pcm_ioplug_set_param_minmax(&y->io, SND_PCM_IOPLUG_HW_BUFFER_BYTES, 4096, 8 * 1024 * 1024)) < 0) {
		snd_pcm_ioplug_delete(&y->io);
		return err;
	}
	*pcmp = y->io.pcm;
	{
		char more[96];
		snprintf(more, sizeof(more), "the holder's socket %.1f ms, its capabilities %.1f ms", (t_connected - t_open) / 1e6,
			 (now_raw_ns() - t_connected) / 1e6);
		step_said("the open", t_open, more);
	}
	return 0;
}

SND_PCM_PLUGIN_SYMBOL(yse);
