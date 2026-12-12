// SPDX-License-Identifier: GPL-2.0-or-later
/* yse-holder: owns the backend PCMs of the yacer sync engine.
 *
 * It opens each backend with alsa-lib's hw path, writes it by mmap, reads
 * snd_pcm_status (hw_ptr and a CLOCK_MONOTONIC_RAW stamp) and publishes the
 * driver-point timeline each plugin stream answers snd_pcm_delay() from.
 * The core fills one shm ring per backend; the holder copies it into the DMA
 * buffer. When the core ring is empty it pads with what the core left as the
 * session's pad pattern: whole IEC pause bursts on the burst grid for a
 * bitstream, zeros for PCM. When the core dies or hangs, the holder kills it
 * and owns the plugin streams until a new core attaches: it keeps consuming
 * the player's ring at the output clock, so the player never blocks and
 * never sees an error, and the output never stops.
 *
 *   yse-holder [--sock @name] [--tick-us N] [--rt-cpu N] [--verbose]
 *
 * No allocation and no DSP in the loop; one thread.
 */
#define _GNU_SOURCE
#include <alsa/asoundlib.h>
#include <errno.h>
#include <limits.h>
#include <math.h>
#include <fcntl.h>
#include <glob.h>
#include <poll.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdarg.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <semaphore.h>
#include <string.h>
#include <sys/file.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/timerfd.h>
#include <sys/resource.h>
#include <sys/un.h>
#include <linux/netlink.h>
#include <time.h>
#include <unistd.h>

#include "yse_shm.h"
#include "yse_card.h"

#define MAX_CONN 16
#define HW_UB 1024
#define FIT_N 200 /* 200 status samples, one a tick: 200 ms at the 1 ms tick (the core reads its line over as many ticks: vshold.rs HOLDER_FIT_TICKS) */

static int verbose;
static uint64_t late_max_ns, late_n, late_over_1ms; /* the tick's lateness against its armed instant */
static uint64_t gap_max_ns, run_max_ns, last_wake_ns; /* between two ticks' starts; one tick's run */
static uint64_t rt_since, gap_max_at; /* the first tick that ran real-time (0: none yet); when the longest gap ended */
static FILE *trace; /* YSE_HOLDER_TRACE=file: every published timeline */
static int trace_fit; /* the driver line's outcome, for the trace: 0 stamp, 1 mean phase, 2 fit */
/* A published timeline's trace line, its values: taken as data while a backend starts and
 * written after its snd_pcm_start (`trace_tl`), so no trace work lies between the start's
 * stamp and the DMA's start. The timeline published there says running from the stamp, and
 * anything run between moves the DMA's start later than it says: a line written there (an
 * fprintf into a page of the buffer not touched yet faulted it in, 5 to 166 us) ran the line
 * ahead of the DMA by that much (switching.rs: the told delay up to 15 frames short in a route
 * change's gap). The buffer's pages are touched at its open now; a line still costs its
 * formatting, 0.27 us mean and up to 20 us measured off the box with the thread preempted,
 * which the window has no use for. Only that window's lines wait, nothing else */
struct tl_line {
	int s, running, fit, d;
	uint32_t gen, be, fit_n;
	int64_t x0, e, base, x_end;
	uint64_t t0, c_e, appl, hw, pub;
};
static struct tl_line tl_held[YSE_MAX_STREAMS];
static int tl_held_n, tl_holding;
static long tick_us = 1000;
static _Atomic int fifo_quit;

static uint64_t now_raw(void)
{
	struct timespec ts;
	clock_gettime(CLOCK_MONOTONIC_RAW, &ts);
	return (uint64_t)ts.tv_sec * 1000000000ull + ts.tv_nsec;
}

/* one tick's lateness (or run) into its histogram in the session, by its only writer */
static void lat_add(struct yse_lat *l, uint64_t ns)
{
	uint64_t us = ns / 1000;
	int k = 0;
	while (k < YSE_LAT_BINS - 1 && us > yse_lat_edge_us[k])
		k++;
	atomic_fetch_add_explicit(&l->bin[k], 1, memory_order_relaxed);
	if (ns > atomic_load_explicit(&l->max_ns, memory_order_relaxed))
		atomic_store_explicit(&l->max_ns, ns, memory_order_relaxed);
	atomic_fetch_add_explicit(&l->n, 1, memory_order_release);
}

/* The log never blocks the thread that writes it: a line goes into a queue
 * that a thread at normal priority writes out. stderr is the journal on the
 * box (a socket that fills when journald is slow) and a file off it (page
 * cache writeback): a write there can take tens of ms, and the tick (or the
 * core's pump) blocked that long lets the output reach the carrier pads it
 * can no longer cut. A line that finds the queue full is counted, and the
 * count said with the next line written. */
#define LOGQ 256
#define LOGL 512
static char logq[LOGQ][LOGL];
static unsigned logq_w, logq_r;
static unsigned long long log_dropped, log_dropped_told;
static int log_running, log_quit;
static pthread_mutex_t log_mu;
static pthread_cond_t log_cv = PTHREAD_COND_INITIALIZER;

static void hlog(const char *fmt, ...) __attribute__((format(printf, 1, 2)));
static void hlog(const char *fmt, ...)
{
	char b[LOGL];
	int n = snprintf(b, sizeof(b), "holder: ");
	va_list ap;
	va_start(ap, fmt);
	vsnprintf(b + n, sizeof(b) - n, fmt, ap);
	va_end(ap);
	if (!__atomic_load_n(&log_running, __ATOMIC_ACQUIRE)) {
		fprintf(stderr, "%s\n", b); /* before the writer runs, or after it stopped */
		return;
	}
	pthread_mutex_lock(&log_mu);
	if (logq_w - logq_r < LOGQ) {
		memcpy(logq[logq_w % LOGQ], b, sizeof(b));
		logq_w++;
		pthread_cond_signal(&log_cv);
	} else {
		log_dropped++;
	}
	pthread_mutex_unlock(&log_mu);
}

/* --log-file: each line also to the engine's own log file, time-stamped, as the core does
 * (core/src/logfile.rs: the same file, O_APPEND, rotated to <path>.1 at log_max bytes under an
 * flock on <path>.lock, only by the writer whose file is still the one at the path). Written by
 * the log's thread only */
static const char *log_path;
static unsigned long long log_max = 20ull * 1024 * 1024;
static int log_fd = -1, log_failed;

static int logfile_open(void)
{
	log_fd = open(log_path, O_WRONLY | O_APPEND | O_CREAT | O_CLOEXEC, 0644);
	return log_fd < 0 ? -errno : 0;
}

static int logfile_rotate(void)
{
	char lk[PATH_MAX], old[PATH_MAX];
	snprintf(lk, sizeof(lk), "%s.lock", log_path);
	snprintf(old, sizeof(old), "%s.1", log_path);
	int l = open(lk, O_WRONLY | O_APPEND | O_CREAT | O_CLOEXEC, 0644);
	if (l < 0)
		return -errno;
	int err = 0;
	if (flock(l, LOCK_EX) == 0) {
		struct stat a, b;
		if (fstat(log_fd, &a) == 0 && stat(log_path, &b) == 0 && a.st_ino == b.st_ino && (unsigned long long)b.st_size >= log_max &&
		    rename(log_path, old) < 0)
			err = -errno;
		flock(l, LOCK_UN);
	} else {
		err = -errno;
	}
	close(l);
	close(log_fd);
	log_fd = -1;
	return err;
}

static void logfile_write(const char *line)
{
	if (!log_path)
		return;
	struct stat a, b;
	/* renamed by the other daemon, or removed: the file at the path again */
	if (log_fd >= 0 && (stat(log_path, &b) < 0 || fstat(log_fd, &a) < 0 || a.st_ino != b.st_ino)) {
		close(log_fd);
		log_fd = -1;
	}
	int err = log_fd < 0 ? logfile_open() : 0;
	if (!err) {
		struct timespec ts;
		struct tm tm;
		char t[40], out[LOGL + 64];
		clock_gettime(CLOCK_REALTIME, &ts);
		localtime_r(&ts.tv_sec, &tm);
		strftime(t, sizeof(t), "%b %d %H:%M:%S", &tm);
		int n = snprintf(out, sizeof(out), "%s.%06ld %s\n", t, ts.tv_nsec / 1000, line);
		if (n > (int)sizeof(out) - 1)
			n = sizeof(out) - 1;
		if (write(log_fd, out, (size_t)n) != n)
			err = -errno;
		else if (fstat(log_fd, &a) == 0 && (unsigned long long)a.st_size >= log_max)
			err = logfile_rotate();
	}
	if (err && !log_failed)
		fprintf(stderr, "holder: log file %s: %s: lines go to stderr only until it can be written\n", log_path, strerror(-err));
	log_failed = err != 0;
	if (err && log_fd >= 0) {
		close(log_fd);
		log_fd = -1;
	}
}

static void *log_writer(void *arg)
{
	(void)arg;
	char b[LOGL];
	pthread_mutex_lock(&log_mu);
	for (;;) {
		while (logq_r == logq_w && !log_quit)
			pthread_cond_wait(&log_cv, &log_mu);
		if (logq_r == logq_w)
			break;
		memcpy(b, logq[logq_r % LOGQ], sizeof(b));
		logq_r++;
		unsigned long long d = log_dropped - log_dropped_told;
		log_dropped_told = log_dropped;
		pthread_mutex_unlock(&log_mu);
		if (d) {
			char dl[96];
			snprintf(dl, sizeof(dl), "holder: %llu log lines dropped (the log could not keep up)", d);
			fprintf(stderr, "%s\n", dl);
			logfile_write(dl);
		}
		fprintf(stderr, "%s\n", b);
		logfile_write(b);
		pthread_mutex_lock(&log_mu);
	}
	pthread_mutex_unlock(&log_mu);
	return NULL;
}

static pthread_t log_thr;

static void log_start(void)
{
	pthread_mutexattr_t ma;
	pthread_mutexattr_init(&ma);
	pthread_mutexattr_setprotocol(&ma, PTHREAD_PRIO_INHERIT); /* the writer holds it only to copy a line */
	pthread_mutex_init(&log_mu, &ma);
	pthread_mutexattr_destroy(&ma);
	if (pthread_create(&log_thr, NULL, log_writer, NULL) == 0)
		__atomic_store_n(&log_running, 1, __ATOMIC_RELEASE);
}

/* everything queued written, then the writer stops (lines after go direct) */
static void log_stop(void)
{
	if (!__atomic_load_n(&log_running, __ATOMIC_ACQUIRE))
		return;
	pthread_mutex_lock(&log_mu);
	log_quit = 1;
	pthread_cond_signal(&log_cv);
	pthread_mutex_unlock(&log_mu);
	pthread_join(log_thr, NULL);
	__atomic_store_n(&log_running, 0, __ATOMIC_RELEASE);
	if (log_dropped != log_dropped_told)
		fprintf(stderr, "holder: %llu log lines dropped (the log could not keep up)\n", log_dropped - log_dropped_told);
}

#define LOG(...) hlog(__VA_ARGS__)
#define DBG(...) do { if (verbose) LOG(__VA_ARGS__); } while (0)

/* ---- state ------------------------------------------------------------ */

struct conn {
	int fd;
	int is_core;
	int slot; /* plugin: its stream slot, or -1 */
	uint32_t gen; /* bumped at each accept: a mapping made for a connection gone is not its next one's */
};

struct hstream {
	struct yse_stream *st;
	size_t len;
	uint8_t *ring;
	int evfd;
	int conn;
	/* while the holder owns the stream */
	uint64_t c_e;
	uint32_t c_gen;
	uint32_t latch_applied;
	int64_t hide_shift; /* proto 5: the live re-lands' shift, as the core last committed it */
	/* no backend: a virtual output clock */
	uint64_t virt_t0, virt_r0;
	int virt_running;
	/* the last timeline published was a backend's (publish) */
	int tl_backend;
};

struct hbe {
	double hold_pad; /* frames past hold_lead told while stopped: the latest a release can place (hold_tell) */
	int player_dry; /* a run of the player's own underrun said; its frames since (said at its end) */
	int render_end_said; /* the renderer's output run dry at the programme's end said (render_input_ended) */
	/* a run dry said as a DEFECT (its forward) and not yet in a published timeline: when it was
	 * counted (0: none). The first publish after it is said (raw ns): until then no delay told
	 * can hold the run dry */
	uint64_t dry_pub_from;
	uint64_t player_dry_frames;
	int covering_said; /* a run of carrying for a gone core said in the log */
	snd_pcm_t *pcm;
	uint32_t req_seen;
	uint32_t cut_seen;
	snd_pcm_uframes_t boundary;
	uint64_t hw_total, appl;
	uint64_t appl_core_end; /* appl just after the last core frame copied */
	uint64_t c_e_end;       /* the client frame after it, when everything committed was copied */
	uint32_t gen_end;       /* and its generation (~0: none) */
	uint64_t t_stamp;     /* tstamp of the last status (RAW) */
	int started;
	uint64_t drain_t;     /* when the pointer reached appl after write_closed */
	/* ASSIGN answered, the stream's slot not yet pointing here (the core
	 * moves it a tick later): it carries that stream already */
	int assigned;
	int64_t base;         /* stream frame of this backend's hw frame 0 */
	int base_fixed;
	/* the end of the silence fill a forward skipped with no core stream
	 * playing on the backend (between two streams: a kept carrier that had
	 * played out). No frame plays there, so the driver point holds at its
	 * end until the pointer gets there (publish) */
	uint64_t sil_to;
	uint64_t ub_r;        /* next core unit boundary to translate */
	uint64_t hw_ub[HW_UB];
	uint64_t hw_ub_phase[HW_UB]; /* the pad pattern's phase at each boundary */
	uint32_t hw_ub_n;     /* boundaries in the DMA window, increasing */
	uint8_t *ring, *pad;
	uint32_t fb;
	uint32_t slot, rep, padlen; /* the pad pattern in force (OPEN, SETPAD) */
	int tail_open;          /* the DMA ends inside a core unit (a burst copied in part) */
	int cut_pending;        /* a cut waits for that unit to be completed */
	uint64_t cut_from;
	uint32_t place_seen;    /* the core's last placement taken (place_seq) */
	uint64_t pad_phase;   /* IEC: frames into the current pad slot */
	/* the core frames of the DMA since the last pad or cut, contiguous: the
	 * appl and core positions where they start and where the next follows */
	int seg_ok;
	uint64_t seg_appl0, seg_core0, seg_next_appl, seg_next_core;
	/* the soft hold (yse_shm.h) */
	uint32_t hold_seen;
	int hold_active;
	int hold_placed;      /* released (or the core's placement taken): the first frames are placed, no promise cut before them */
	/* the core's placement applied: PLACE_FIRST, none of its frames in the DMA yet (its first
	 * frame goes at place_wait_at, no carrier pad before it); PLACE_FILLING, its frames coming
	 * in, the core not ahead of the DMA yet (a carrier pad only where the DMA would run out
	 * before the next wake). place_apply, be_service */
	int place_wait;
	uint64_t place_wait_at;
	/* released: the stream goes on (the release is the clock's restart), and
	 * one still paused then is about to: its frames follow the held ones, so
	 * no carrier is padded behind them as for a pause, only as for a late
	 * core (the DMA under two ticks). Until it runs again, or a new hold or a
	 * cut. (The renderer's output is paused until the core's RESUME reaches
	 * it, a fraction of a millisecond after the release: the pause's carrier
	 * went in behind the held frames, 5 to 7 ms of gap in what it plays.) */
	int resuming;
	uint64_t place_to;    /* released: pads go in up to here (as the DMA has room) before the held frames */
	/* released: where the first held frame goes (the release's pads end): the
	 * stream's frames go on from there, so its unplayed count (e_client) runs
	 * to it until a core frame follows (0: none) */
	uint64_t placed_end;
	double hold_lead;     /* frames from the driver point at the stop to the first held frame */
	/* the driver position as a line through the recent (stamp, pointer)
	 * samples: an integer pointer read at a stamp says only that the
	 * position lies in [hw, hw + 1); the fit gives it to a fraction */
	double fit_t[FIT_N], fit_x[FIT_N];
	uint32_t fit_n, fit_w;
	uint64_t fit_t_base;
	/* an OPEN in progress on a worker thread: the tick never waits for
	 * snd_pcm_open and hw_params (milliseconds on a laptop, more on a card) */
	_Atomic int opening;    /* 1 running, 2 done */
	/* a close in progress on the closer thread: the tick never waits for
	 * snd_pcm_drop and close either (a driver's release, or on the rig the
	 * fake's files, took 28 ms of the tick under load: another backend's DMA
	 * ran dry). The slot stays taken until it is done. */
	snd_pcm_t *_Atomic closing; /* the PCM being closed, NULL when none */
	uint32_t close_seq;     /* a CLOSE request waiting for it, answered then */
	int close_ack;
	uint32_t close_state;   /* the hstate the slot takes once closed */
	uint32_t open_seq;
	struct open_job {
		snd_pcm_t *pcm;
		int err, fifo;
		snd_pcm_uframes_t period, buffer, boundary;
		uint64_t ns; /* how long the open took */
	} job;
};

static struct yse_session *S;
static size_t S_len;
static int S_fd = -1;
static struct conn conns[MAX_CONN];
static struct hstream hs[YSE_MAX_STREAMS];
static struct hbe hb[YSE_MAX_BACKENDS];
static int core_conn = -1, core_pidfd = -1;
static uint32_t next_stream_id = 1;

/* ---- sockets ---------------------------------------------------------- */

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
	return sendmsg(s, &h, MSG_NOSIGNAL | MSG_DONTWAIT) == (ssize_t)sizeof(*m) ? 0 : -errno;
}

static ssize_t msg_recv(int s, struct yse_msg *m, int *fds, int *nfds)
{
	struct iovec iov = { m, sizeof(*m) };
	char cbuf[CMSG_SPACE(sizeof(int) * 2)];
	struct msghdr h = { .msg_iov = &iov, .msg_iovlen = 1, .msg_control = cbuf, .msg_controllen = sizeof(cbuf) };
	ssize_t n = recvmsg(s, &h, MSG_DONTWAIT | MSG_CMSG_CLOEXEC);
	*nfds = 0;
	if (n <= 0)
		return n;
	for (struct cmsghdr *c = CMSG_FIRSTHDR(&h); c; c = CMSG_NXTHDR(&h, c))
		if (c->cmsg_level == SOL_SOCKET && c->cmsg_type == SCM_RIGHTS) {
			int k = (c->cmsg_len - CMSG_LEN(0)) / sizeof(int);
			for (int i = 0; i < k && *nfds < 2; i++)
				memcpy(&fds[(*nfds)++], CMSG_DATA(c) + i * sizeof(int), sizeof(int));
		}
	return n;
}

static int listen_on(const char *path)
{
	struct sockaddr_un sa = { .sun_family = AF_UNIX };
	int s = socket(AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
	snprintf(sa.sun_path, sizeof(sa.sun_path), "%s", path);
	socklen_t len = sizeof(sa);
	if (sa.sun_path[0] == '@') {
		sa.sun_path[0] = 0;
		len = offsetof(struct sockaddr_un, sun_path) + strlen(path);
	} else {
		unlink(path);
	}
	if (s < 0 || bind(s, (struct sockaddr *)&sa, len) < 0 || listen(s, 8) < 0) {
		LOG("cannot listen on %s: %s", path, strerror(errno));
		exit(1);
	}
	return s;
}

/* ---- the session ------------------------------------------------------ */

static void session_create(void)
{
	uint64_t ring_bytes = YSE_RING_BYTES;
	uint64_t pad_bytes = 2 * YSE_PAD_HALF;
	uint64_t off = (sizeof(struct yse_session) + 4095) & ~4095ull;
	uint64_t total = off + YSE_MAX_BACKENDS * (ring_bytes + pad_bytes);
	S_fd = memfd_create("yse-session", MFD_CLOEXEC);
	if (S_fd < 0 || ftruncate(S_fd, total) < 0) {
		LOG("session memfd: %s", strerror(errno));
		exit(1);
	}
	S = mmap(NULL, total, PROT_READ | PROT_WRITE, MAP_SHARED, S_fd, 0);
	if (S == MAP_FAILED) {
		LOG("session mmap: %s", strerror(errno));
		exit(1);
	}
	S_len = total;
	memset(S, 0, sizeof(*S));
	S->proto = YSE_PROTO;
	S->map_len = total;
	S->holder_tick_ns = (uint64_t)tick_us * 1000u;
	for (int i = 0; i < YSE_MAX_BACKENDS; i++) {
		S->be[i].ring_off = off + i * (ring_bytes + pad_bytes);
		S->be[i].pad_off = S->be[i].ring_off + ring_bytes;
		S->be[i].prev_backend = ~0u;
		hb[i].ring = (uint8_t *)S + S->be[i].ring_off;
	}
	for (int i = 0; i < YSE_MAX_STREAMS; i++)
		atomic_store(&S->streams[i].backend, ~0u);
	S->magic = YSE_SESSION_MAGIC;
}

/* the backend's core-written state, consistent */
struct cview {
	uint32_t c_gen, latch_applied, cut_seq, write_closed, any_boundary, place_seq;
	uint64_t core_w, c_e, cut_from, place_from, place_at;
	int64_t hide_shift;
};

/* the last consistent view of each backend: a reader never gets a torn one */
static struct cview cview_last[YSE_MAX_BACKENDS];

/* tests: YSE_HOLDER_FAULT=torn-open-view, a backend's first view read after its open found
 * torn (the core inside a commit there, off its CPU for the reader's whole spin): its last
 * consistent view is what the read returns */
/* the tests' hooks (YSE_HOLDER_FAULT, YSE_HOLDER_UEVENT), read once in main before any
 * thread starts: the fault checks run in the tick, where a getenv (a walk of the whole
 * environment) costs on every call; NULL on the box, so each check is a pointer test */
static const char *holder_fault, *holder_uevent;
static int torn_open_view[YSE_MAX_BACKENDS];
static int fault_torn_open_view(void)
{
	static int on = -1;
	if (on < 0) {
		const char *f = holder_fault;
		on = f && !strcmp(f, "torn-open-view");
	}
	return on;
}

static void publish(int s);
struct tl_line;
static void trace_tl(const struct tl_line *l);

/* The core's commit is a few stores, but preempted inside one it holds the
 * sequence odd for as long as it is off the CPU. The holder never waits for
 * the core (a wait there stalled every backend for 10 ms under load): after
 * a short spin the last consistent view is returned with -EAGAIN, never a
 * torn or unset one, and the core counts as late until it commits again. */
static int cview_read(struct yse_backend *b, struct cview *v)
{
	int bi = (int)(b - S->be);
	if (torn_open_view[bi]) {
		torn_open_view[bi] = 0;
		LOG("backend %d: fault: its first view after the open torn (the slot's cut_seq %u; the last consistent view's %u, core_w %llu)", bi,
		    b->cut_seq, cview_last[bi].cut_seq, (unsigned long long)cview_last[bi].core_w);
		*v = cview_last[bi];
		return -EAGAIN;
	}
	for (int i = 0; i < 64; i++) {
		uint32_t s1 = atomic_load_explicit(&b->cseq, memory_order_acquire);
		if (s1 & 1)
			continue;
		struct cview t;
		t.c_gen = b->c_gen;
		t.latch_applied = b->latch_applied;
		t.cut_seq = b->cut_seq;
		t.write_closed = b->write_closed;
		t.any_boundary = b->any_boundary;
		t.core_w = b->core_w;
		t.c_e = b->c_e;
		t.cut_from = b->cut_from;
		t.hide_shift = b->hide_shift;
		t.place_seq = b->place_seq;
		t.place_from = b->place_from;
		t.place_at = b->place_at;
		atomic_thread_fence(memory_order_acquire);
		if (atomic_load_explicit(&b->cseq, memory_order_relaxed) == s1) {
			*v = t;
			cview_last[bi] = t;
			return 0;
		}
	}
	*v = cview_last[bi];
	return -EAGAIN;
}

/* the holder writes the same fields while it owns the stream */
static void cview_write(struct yse_backend *b, uint64_t c_e, uint32_t c_gen, uint32_t latch_applied, int64_t hide_shift)
{
	/* an odd sequence here was left by a writer killed inside its commit
	 * (the holder writes only once that writer is gone): taken as this
	 * write's own opening, so it closes even and readers see it again */
	uint32_t s = atomic_load_explicit(&b->cseq, memory_order_relaxed) | 1u;
	atomic_store_explicit(&b->cseq, s, memory_order_relaxed);
	atomic_thread_fence(memory_order_release);
	b->c_e = c_e;
	b->c_gen = c_gen;
	b->latch_applied = latch_applied;
	b->hide_shift = hide_shift;
	atomic_store_explicit(&b->cseq, s + 1, memory_order_release);
}

/* ---- the cards -------------------------------------------------------- */

/* The hw device behind one of the card's configured PCMs ("hdmi:CARD=..."):
 * opened through the card's own alsa configuration, which resolves it the
 * way the player does, and snd_pcm_info names the hw device under its
 * plugins (hooks, softvol, plug forward the slave's info). 0, -ENOENT when
 * the card has no such PCM, or the open's error (busy: tried again). */
static int resolve_hw(const char *id, const char *kind, char *out, size_t n)
{
	char name[YSE_PCM_NAME];
	snprintf(name, sizeof(name), "%s:CARD=%s,DEV=0", kind, id);
	snd_pcm_t *pcm;
	int err = snd_pcm_open(&pcm, name, SND_PCM_STREAM_PLAYBACK, SND_PCM_NONBLOCK);
	if (err == -ENOENT || err == -EINVAL || err == -ENODEV)
		return -ENOENT;
	if (err < 0)
		return err;
	snd_pcm_info_t *info;
	snd_pcm_info_alloca(&info);
	err = snd_pcm_info(pcm, info);
	if (err == 0 && snd_pcm_info_get_card(info) < 0)
		err = -ENOENT;
	if (err == 0)
		snprintf(out, n, "hw:CARD=%s,DEV=%u", id, snd_pcm_info_get_device(info));
	snd_pcm_close(pcm);
	return err;
}

/* "Audio Codec" on the YSE card: the player sets it before
 * it opens the device, the plugin reads it at hw_params. A user control
 * belongs to the card, so one made by an earlier holder is kept. 0 once it
 * is there; the card may come later (its module loads apart). */
static int codec_control(void)
{
	snd_ctl_t *ctl;
	if (snd_card_get_index("YSE") < 0)
		return -ENODEV; /* not loaded (yet): looked for again, quietly */
	int err = snd_ctl_open(&ctl, "hw:CARD=YSE", 0);
	if (err < 0)
		return err;
	snd_ctl_elem_id_t *id;
	snd_ctl_elem_id_alloca(&id);
	snd_ctl_elem_id_set_interface(id, SND_CTL_ELEM_IFACE_MIXER);
	snd_ctl_elem_id_set_name(id, "Audio Codec");
	snd_ctl_elem_info_t *info;
	snd_ctl_elem_info_alloca(&info);
	snd_ctl_elem_info_set_id(info, id);
	if (snd_ctl_elem_info(ctl, info) == 0) {
		err = 0;
	} else {
		err = snd_ctl_elem_add_enumerated(ctl, id, 1, YSE_CODEC_COUNT, yse_codec_names);
		if (err == -EBUSY)
			err = 0; /* made between the look and the add */
		if (!err)
			LOG("\"Audio Codec\" made on the YSE card");
	}
	snd_ctl_close(ctl);
	return err;
}

/* Until the AML card is resolved and the codec control is there: once at
 * start, then again from the tick's housekeeping every second (a card busy
 * or not loaded yet). Runs before any backend opens, so never on a PCM the
 * holder owns. */
static uint64_t card_tried_ns;
static int aml_card_index = -1;
static int codec_ctl_ok;
static void card_discover(void)
{
	uint64_t now = now_raw();
	if (atomic_load(&S->card_ready) && codec_ctl_ok)
		return;
	if (card_tried_ns && now - card_tried_ns < 1000000000ull)
		return;
	card_tried_ns = now;
	if (!codec_ctl_ok && codec_control() == 0)
		codec_ctl_ok = 1;
	if (atomic_load(&S->card_ready))
		return;
	char id[64];
	if (yse_aml_card_id(id, sizeof(id)) < 0)
		return;
	char hdmi[YSE_PCM_NAME] = "", s71[YSE_PCM_NAME] = "";
	int eh = resolve_hw(id, "hdmi", hdmi, sizeof(hdmi));
	int es = resolve_hw(id, "surround71", s71, sizeof(s71));
	if ((eh && eh != -ENOENT) || (es && es != -ENOENT)) {
		LOG("card %s: hdmi %s, surround71 %s: tried again in a second", id, eh ? snd_strerror(eh) : hdmi,
		    es ? snd_strerror(es) : s71);
		return;
	}
	aml_card_index = snd_card_get_index(id);
	snprintf(S->card_hdmi, sizeof(S->card_hdmi), "%s", hdmi);
	snprintf(S->card_surround71, sizeof(S->card_surround71), "%s", s71);
	S->soc_family = yse_soc_family();
	atomic_store_explicit(&S->card_ready, 1, memory_order_release);
	LOG("card %s: hdmi %s, surround71 %s, SoC family 0x%02x", id, hdmi[0] ? hdmi : "none", s71[0] ? s71 : "none",
	    S->soc_family);
}

/* the card controls of an OPEN, before the prepare (auge takes the codec at
 * prepare: spdif.c), on the card the PCM is on */
static void set_card_controls(snd_pcm_t *pcm, struct yse_backend *b, int i)
{
	if (!b->ctl_n && !b->aes_set)
		return;
	snd_pcm_info_t *info;
	snd_pcm_info_alloca(&info);
	if (snd_pcm_info(pcm, info) < 0 || snd_pcm_info_get_card(info) < 0)
		return;
	char hwn[16];
	snprintf(hwn, sizeof(hwn), "hw:%d", snd_pcm_info_get_card(info));
	snd_ctl_t *ctl;
	if (snd_ctl_open(&ctl, hwn, 0) < 0) {
		LOG("backend %d: card %s: controls not set", i, hwn);
		return;
	}
	snd_ctl_elem_value_t *v;
	snd_ctl_elem_value_alloca(&v);
	for (uint32_t k = 0; k < b->ctl_n && k < YSE_MAX_CTLS; k++) {
		char name[YSE_CTL_NAME + 1];
		memcpy(name, b->ctl[k].name, YSE_CTL_NAME);
		name[YSE_CTL_NAME] = 0;
		snd_ctl_elem_value_clear(v);
		snd_ctl_elem_value_set_interface(v, SND_CTL_ELEM_IFACE_MIXER);
		snd_ctl_elem_value_set_name(v, name);
		snd_ctl_elem_value_set_enumerated(v, 0, b->ctl[k].value);
		int err = snd_ctl_elem_write(ctl, v);
		if (err < 0)
			LOG("backend %d: \"%s\" = %u: %s", i, name, b->ctl[k].value, snd_strerror(err));
		else
			DBG("backend %d: \"%s\" = %u", i, name, b->ctl[k].value);
	}
	if (b->aes_set) {
		snd_aes_iec958_t iec;
		memset(&iec, 0, sizeof(iec));
		memcpy(iec.status, b->aes, 4);
		snd_ctl_elem_value_clear(v);
		snd_ctl_elem_value_set_interface(v, SND_CTL_ELEM_IFACE_MIXER);
		snd_ctl_elem_value_set_name(v, "IEC958 Playback Default");
		snd_ctl_elem_value_set_iec958(v, &iec);
		int err = snd_ctl_elem_write(ctl, v);
		if (err < 0 && err != -ENOENT)
			LOG("backend %d: IEC958 status: %s", i, snd_strerror(err));
	}
	snd_ctl_close(ctl);
}

/* ---- the FIFO behind each backend's DMA ------------------------------- */

/* "FRDDR FIFO Bytes" value 1 is the FIFO's live fill while the stream runs
 * (a common_drivers change adds it). Its read takes the driver's mutex and the stream
 * lock, so it is never done on the tick: a sampler at normal priority reads
 * it every 5 ms and keeps a mean over the last 256 readings, which the tick
 * takes instead of the FIFO's depth. Readings of a backend reopened since
 * are dropped (open_id). */
#define FIFO_N 256
static struct fifo_sampler {
	_Atomic uint32_t open_id;      /* tick: bumped at every open and close */
	_Atomic int card, device;      /* tick: where the PCM is (-1: none) */
	_Atomic uint32_t fb;
	uint32_t seen_id;
	snd_ctl_t *ctl;
	int ctl_card;
	uint32_t vals[FIFO_N], n, w;
	uint64_t sum;
} fs[YSE_MAX_BACKENDS];

/* ---- Kodi's device list ----------------------------------------------

 * Kodi lists the AML card's own devices by opening them; one the holder
 * holds is busy and drops out of the list. Kodi lists again on a sound
 * card's change (udev) and on an ELD change (its control monitor). When one
 * of those comes while the holder holds the card, the list is asked for
 * again once it lets the card go: "change" written to the card's uevent,
 * which udev marks SOUND_INITIALIZED (78-sound-card.rules) and Kodi's ALSA
 * device monitor answers with a new list. Only these events: the holder's
 * own control writes at an open would otherwise ask after every film. */
static int uevent_sock = -1;
static snd_ctl_t *eld_ctl;
static int eld_ctl_card = -1;
static int devchange_owed;
static volatile sig_atomic_t test_devchange; /* SIGUSR2 (tests): such an event */

static void on_usr2(int sig)
{
	(void)sig;
	test_devchange = 1;
}

static int card_held(void)
{
	for (int i = 0; i < YSE_MAX_BACKENDS; i++) {
		uint32_t st = atomic_load(&S->be[i].hstate);
		if (st == YSE_BE_PREPARED || st == YSE_BE_RUNNING || atomic_load(&hb[i].closing))
			return 1;
	}
	return 0;
}

static int devchange_seen(void)
{
	int seen = 0;
	if (test_devchange) {
		test_devchange = 0;
		seen = 1;
	}
	if (uevent_sock < 0) {
		uevent_sock = socket(AF_NETLINK, SOCK_DGRAM | SOCK_NONBLOCK | SOCK_CLOEXEC, NETLINK_KOBJECT_UEVENT);
		struct sockaddr_nl sa = { .nl_family = AF_NETLINK, .nl_groups = 1 };
		if (uevent_sock >= 0 && bind(uevent_sock, (struct sockaddr *)&sa, sizeof(sa)) < 0) {
			close(uevent_sock);
			uevent_sock = -2; /* not to be had: the ELD events still count */
		}
	}
	char buf[4096];
	ssize_t n;
	while (uevent_sock >= 0 && (n = recv(uevent_sock, buf, sizeof(buf) - 1, 0)) > 0) {
		buf[n] = 0;
		int sound = 0, act = 0;
		for (char *p = buf; p < buf + n; p += strlen(p) + 1) {
			if (!strcmp(p, "SUBSYSTEM=sound"))
				sound = 1;
			if (!strcmp(p, "ACTION=add") || !strcmp(p, "ACTION=remove") || !strcmp(p, "ACTION=change"))
				act = 1;
		}
		if (sound && act)
			seen = 1;
	}
	if (aml_card_index >= 0 && eld_ctl_card != aml_card_index) {
		if (eld_ctl)
			snd_ctl_close(eld_ctl);
		eld_ctl = NULL;
		char hwn[16];
		snprintf(hwn, sizeof(hwn), "hw:%d", aml_card_index);
		if (snd_ctl_open(&eld_ctl, hwn, SND_CTL_NONBLOCK) == 0 && snd_ctl_subscribe_events(eld_ctl, 1) == 0)
			eld_ctl_card = aml_card_index;
		else if (eld_ctl) {
			snd_ctl_close(eld_ctl);
			eld_ctl = NULL;
		}
	}
	if (eld_ctl) {
		snd_ctl_event_t *ev;
		snd_ctl_event_alloca(&ev);
		while (snd_ctl_read(eld_ctl, ev) > 0)
			if (snd_ctl_event_get_type(ev) == SND_CTL_EVENT_ELEM && strstr(snd_ctl_event_elem_get_name(ev), "ELD"))
				seen = 1;
	}
	return seen;
}

static void devchange_poll(void)
{
	if (devchange_seen() && card_held() && !devchange_owed) {
		devchange_owed = 1;
		DBG("a device change while the card is held: Kodi's list is asked again once it is let go");
	}
	if (!devchange_owed || card_held())
		return;
	devchange_owed = 0;
	char path[PATH_MAX];
	const char *t = holder_uevent;
	if (t)
		snprintf(path, sizeof(path), "%s", t);
	else if (aml_card_index >= 0)
		snprintf(path, sizeof(path), "/sys/class/sound/card%d/uevent", aml_card_index);
	else
		return;
	int fd = open(path, O_WRONLY | O_CLOEXEC | (t ? O_CREAT | O_APPEND : 0), 0644);
	if (fd < 0 || write(fd, "change\n", 7) != 7)
		LOG("Kodi's device list: %s: %s", path, strerror(errno));
	else
		LOG("Kodi's device list asked again (%s): a device change came while the card was held", path);
	if (fd >= 0)
		close(fd);
}

static void *housekeeper(void *arg)
{
	(void)arg;
	snd_ctl_elem_value_t *v;
	snd_ctl_elem_value_alloca(&v);
	while (!atomic_load(&fifo_quit)) {
		card_discover();
		devchange_poll();
		for (int i = 0; i < YSE_MAX_BACKENDS; i++) {
			struct fifo_sampler *f = &fs[i];
			uint32_t id = atomic_load(&f->open_id);
			int card = atomic_load(&f->card), dev = atomic_load(&f->device);
			uint32_t fb = atomic_load(&f->fb);
			if (id != f->seen_id) {
				f->seen_id = id;
				f->n = f->w = 0;
				f->sum = 0;
				atomic_store(&S->be[i].fifo_live_mframes, 0);
			}
			if (card < 0 || !fb || atomic_load(&S->be[i].hstate) != YSE_BE_RUNNING)
				continue;
			if (f->ctl && f->ctl_card != card) {
				snd_ctl_close(f->ctl);
				f->ctl = NULL;
			}
			if (!f->ctl) {
				char hwn[16];
				snprintf(hwn, sizeof(hwn), "hw:%d", card);
				if (snd_ctl_open(&f->ctl, hwn, 0) < 0) {
					f->ctl = NULL;
					continue;
				}
				f->ctl_card = card;
			}
			snd_ctl_elem_value_clear(v);
			snd_ctl_elem_value_set_interface(v, SND_CTL_ELEM_IFACE_PCM);
			snd_ctl_elem_value_set_device(v, dev);
			snd_ctl_elem_value_set_name(v, "FRDDR FIFO Bytes");
			if (snd_ctl_elem_read(f->ctl, v) < 0)
				continue;
			long fill = snd_ctl_elem_value_get_integer(v, 1);
			/* a reading of an earlier open, or none (not running, no FRDDR) */
			if (fill < 0 || atomic_load(&f->open_id) != id)
				continue;
			uint32_t mf = (uint32_t)((uint64_t)fill * 1000 / fb);
			if (f->n == FIFO_N)
				f->sum -= f->vals[f->w];
			else
				f->n++;
			f->vals[f->w] = mf;
			f->sum += mf;
			f->w = (f->w + 1) % FIFO_N;
			/* a mean over at least 16 readings (80 ms) */
			if (f->n >= 16)
				atomic_store(&S->be[i].fifo_live_mframes, (uint32_t)(f->sum / f->n));
		}
		struct timespec ts = { 0, 5000000 };
		nanosleep(&ts, NULL);
	}
	return NULL;
}

static void fifo_track(int i, snd_pcm_t *pcm, uint32_t fb)
{
	int card = -1, dev = -1;
	if (pcm) {
		snd_pcm_info_t *info;
		snd_pcm_info_alloca(&info);
		if (snd_pcm_info(pcm, info) == 0) {
			card = snd_pcm_info_get_card(info);
			dev = (int)snd_pcm_info_get_device(info);
		}
	}
	atomic_store(&fs[i].card, -1);
	atomic_fetch_add(&fs[i].open_id, 1);
	atomic_store(&fs[i].device, dev);
	atomic_store(&fs[i].fb, fb);
	atomic_store(&fs[i].card, card);
}

/* frames held in backend i's FIFO for the driver point: the live mean, else the depth */
static double fifo_frames_now(int i)
{
	uint32_t m = atomic_load(&S->be[i].fifo_live_mframes);
	return m ? m / 1000.0 : (double)S->be[i].fifo_frames;
}

/* ---- backends --------------------------------------------------------- */

static int fifo_from_card(snd_pcm_t *pcm, uint32_t fb)
{
	snd_pcm_info_t *info;
	snd_pcm_info_alloca(&info);
	if (snd_pcm_info(pcm, info) < 0 || snd_pcm_info_get_card(info) < 0)
		return -1;
	char name[16];
	snprintf(name, sizeof(name), "hw:%d", snd_pcm_info_get_card(info));
	snd_ctl_t *ctl;
	if (snd_ctl_open(&ctl, name, 0) < 0)
		return -1;
	snd_ctl_elem_value_t *v;
	snd_ctl_elem_value_alloca(&v);
	snd_ctl_elem_value_set_interface(v, SND_CTL_ELEM_IFACE_PCM);
	snd_ctl_elem_value_set_device(v, snd_pcm_info_get_device(info));
	snd_ctl_elem_value_set_name(v, "FRDDR FIFO Bytes");
	int r = -1;
	if (snd_ctl_elem_read(ctl, v) == 0)
		r = snd_ctl_elem_value_get_integer(v, 0) / fb;
	snd_ctl_close(ctl);
	return r;
}

static int64_t be_end(int i);

/* YSE_HOLDER_FAULT=slow-close:MS (tests): every driver close takes MS more,
 * as a slow driver release does */
static void fault_slow_close(void)
{
	static long ms = -1;
	if (ms < 0) {
		const char *f = holder_fault;
		ms = f && !strncmp(f, "slow-close:", 11) ? atol(f + 11) : 0;
	}
	if (ms > 0) {
		struct timespec ts = { ms / 1000, (ms % 1000) * 1000000L };
		nanosleep(&ts, NULL);
	}
}

/* tests: YSE_HOLDER_FAULT=open-gate, a backend's open, its PCM opened and prepared on its opener
 * thread, held until the core asks the backend for a cut (cut_seq moves) or 1 s goes by: the
 * order "cut asked, then the open finished" forced, whatever the timing. Said either way */
static void fault_open_gate(int i)
{
	static int on = -1;
	if (on < 0) {
		const char *f = holder_fault;
		on = f && !strcmp(f, "open-gate");
	}
	if (!on)
		return;
	struct yse_backend *b = &S->be[i];
	uint32_t c0 = *(volatile uint32_t *)&b->cut_seq;
	uint64_t t0 = now_raw();
	while (*(volatile uint32_t *)&b->cut_seq == c0 && now_raw() - t0 < 1000000000ull) {
		struct timespec ts = { 0, 200000L };
		nanosleep(&ts, NULL);
	}
	uint32_t c1 = *(volatile uint32_t *)&b->cut_seq;
	LOG("backend %d: open gate: cut_seq %u -> %u (done %u) after %.1f ms of the open held", i, c0, c1, atomic_load(&b->cut_done),
	    (now_raw() - t0) / 1e6);
}

/* tests: YSE_HOLDER_FAULT=close-gate, a backend's CLOSE taken only once the core has asked it
 * a cut this backend has not done (cut_seq past what it saw) or 1 s went by: the order "cut
 * asked, then the close taken in the same tick, before the backend's service" forced. True
 * while it holds the request back (asked again at the next tick) */
static int fault_close_gate(int i)
{
	static int on = -1;
	static uint64_t since[YSE_MAX_BACKENDS];
	if (on < 0) {
		const char *f = holder_fault;
		on = f && !strcmp(f, "close-gate");
	}
	if (!on)
		return 0;
	struct yse_backend *b = &S->be[i];
	uint64_t now = now_raw();
	if (!since[i])
		since[i] = now;
	uint32_t c = *(volatile uint32_t *)&b->cut_seq;
	if (c == hb[i].cut_seen && now - since[i] < 1000000000ull)
		return 1;
	LOG("backend %d: close gate: the close taken with cut_seq %u (seen %u, done %u) after %.1f ms", i, c, hb[i].cut_seen, atomic_load(&b->cut_done),
	    (now - since[i]) / 1e6);
	since[i] = 0;
	return 0;
}

/* tests: YSE_HOLDER_FAULT=drop-cut:N, the Nth cut the holder takes up (counted over all
 * backends from 1) seen and never done, as the box's two left undone (12-05): what the core's
 * "a landing waited ... for its cut" and the holder's "a cut asked and not done" then say */
static int fault_drop_cut(void)
{
	static long n = -1, k;
	if (n < 0) {
		const char *f = holder_fault;
		n = f && !strncmp(f, "drop-cut:", 9) ? atol(f + 9) : 0;
	}
	return n > 0 && ++k == n;
}

/* tests: YSE_HOLDER_FAULT=late-release:US, a pause hold's release acted on no sooner than US
 * after the restart it asks for, as a core that saw the restart on the page at the end of its
 * tick acts (the worst a release can come, made certain: the core's tick is 1 ms); the holder's
 * tick waits for that instant and reads the DMA pointer then (a test's fault, never on the box) */
static uint64_t fault_late_release_ns(void)
{
	static long us = -1;
	if (us < 0) {
		const char *f = holder_fault;
		us = f && !strncmp(f, "late-release:", 13) ? atol(f + 13) : 0;
	}
	return (uint64_t)us * 1000ull;
}

/* tests: YSE_HOLDER_FAULT=slow-playout:MS, a write-closed backend kept open
 * MS longer once played out (the window in which the next stream can find
 * it still running, widened) */
static uint64_t fault_slow_playout_ns(void)
{
	static long ms = -1;
	if (ms < 0) {
		const char *f = holder_fault;
		ms = f && !strncmp(f, "slow-playout:", 13) ? atol(f + 13) : 0;
	}
	return (uint64_t)ms * 1000000ull;
}

/* tests: YSE_HOLDER_FAULT=late-view:US, a backend's service paused US after
 * it read the core's view, as a holder preempted there is (the window in
 * which the core's commit lands between the view and what follows, widened) */
static void fault_late_view(void)
{
	static long us = -1;
	if (us < 0) {
		const char *f = holder_fault;
		us = f && !strncmp(f, "late-view:", 10) ? atol(f + 10) : 0;
	}
	if (us > 0) {
		struct timespec ts = { 0, us * 1000L };
		nanosleep(&ts, NULL);
	}
}

/* tests: YSE_HOLDER_FAULT=slow-publish:US[:EVERY], the holder stopped US
 * inside every EVERY-th timeline write (2 when not given), as one preempted
 * or interrupted there is (the window in which a read finds the seqlock odd,
 * widened). With EVERY 1 the core's tick, which keeps the holder's phase,
 * met every write (before the latch: no acknowledgement, the floor 2 s late) */
static void fault_slow_publish(void)
{
	static long us = -1, every = 2;
	static unsigned long n;
	if (us < 0) {
		const char *f = holder_fault;
		us = f && !strncmp(f, "slow-publish:", 13) ? atol(f + 13) : 0;
		const char *e = us > 0 ? strchr(f + 13, ':') : NULL;
		if (e && atol(e + 1) > 0)
			every = atol(e + 1);
	}
	if (us > 0 && n++ % (unsigned long)every == 0) {
		struct timespec ts = { 0, us * 1000L };
		nanosleep(&ts, NULL);
	}
}

/* core_r and hw_core_end published as one pair under hw_seq (Y3): the core reads where its
 * next frame goes in the DMA from both (off_land). Stored apart (core_r at the copy,
 * hw_core_end at the end of be_service, after the pads), a read between the two took the new
 * core_r with the old end: the replay at VS Off started the frames copied that tick early,
 * repeating them and leaving the A/V offset of them. On the tick only, the one writer */
static void pub_core_pos(struct yse_backend *b, uint64_t core_r, uint64_t end)
{
	atomic_fetch_add(&b->hw_seq, 1);
	atomic_store_explicit(&b->core_r, core_r, memory_order_release);
	atomic_store(&b->hw_core_end, end);
	atomic_fetch_add(&b->hw_seq, 1);
}

/* priority inheritance: the real-time tick takes it (be_close) while the closer, at normal
 * priority, may hold it scanning hb[] (Y7); made so by closer_lock_init before any thread */
static pthread_mutex_t closer_lock;
static pthread_cond_t closer_cond = PTHREAD_COND_INITIALIZER;
static int closer_quit;
static pthread_t closer_thr;

static void closer_lock_init(void)
{
	pthread_mutexattr_t ma;
	pthread_mutexattr_init(&ma);
	pthread_mutexattr_setprotocol(&ma, PTHREAD_PRIO_INHERIT);
	pthread_mutex_init(&closer_lock, &ma);
	pthread_mutexattr_destroy(&ma);
}

/* the closer: drops and closes every PCM handed to it, at normal priority */
static void *closer(void *arg)
{
	(void)arg;
	pthread_mutex_lock(&closer_lock);
	for (;;) {
		int any = 0;
		for (int i = 0; i < YSE_MAX_BACKENDS; i++) {
			snd_pcm_t *p = atomic_load(&hb[i].closing);
			if (!p || p == (snd_pcm_t *)1)
				continue;
			any = 1;
			pthread_mutex_unlock(&closer_lock);
			uint64_t t0 = now_raw();
			fault_slow_close();
			snd_pcm_drop(p);
			snd_pcm_close(p);
			uint64_t ns = now_raw() - t0;
			if (ns > 5000000)
				LOG("backend %d: its close took %.1f ms (off the tick)", i, ns / 1e6);
			pthread_mutex_lock(&closer_lock);
			atomic_store(&hb[i].closing, (snd_pcm_t *)1); /* done: the tick takes it */
		}
		if (closer_quit && !any)
			break;
		if (!any)
			pthread_cond_wait(&closer_cond, &closer_lock);
	}
	pthread_mutex_unlock(&closer_lock);
	return NULL;
}

/* a close the closer finished: the slot is free, a CLOSE is answered */
static void be_close_poll(int i)
{
	if (atomic_load(&hb[i].closing) != (snd_pcm_t *)1)
		return;
	atomic_store(&hb[i].closing, NULL);
	atomic_store(&S->be[i].hstate, hb[i].close_state);
	if (hb[i].close_ack) {
		hb[i].close_ack = 0;
		S->be[i].status = 0;
		atomic_store_explicit(&S->be[i].ack_seq, hb[i].close_seq, memory_order_release);
	}
}

static void be_close(int i)
{
	/* a backend that follows this one keeps the stream position it starts at */
	for (int k = 0; k < YSE_MAX_BACKENDS; k++)
		if (k != i && S->be[k].prev_backend == (uint32_t)i && hb[k].pcm && !hb[k].base_fixed && hb[i].pcm) {
			hb[k].base = be_end(i);
			hb[k].base_fixed = 1;
		}
	if (hb[i].pcm) {
		fifo_track(i, NULL, 0);
		if (atomic_load(&hb[i].closing)) {
			/* (cannot happen: a slot is never reused before its close is done) */
			snd_pcm_drop(hb[i].pcm);
			snd_pcm_close(hb[i].pcm);
		} else {
			pthread_mutex_lock(&closer_lock);
			atomic_store(&hb[i].closing, hb[i].pcm);
			pthread_cond_signal(&closer_cond);
			pthread_mutex_unlock(&closer_lock);
		}
		hb[i].pcm = NULL;
	}
}

/* close now, on this thread (the holder's exit) */
static void be_close_now(int i)
{
	if (hb[i].pcm) {
		fifo_track(i, NULL, 0);
		snd_pcm_drop(hb[i].pcm);
		snd_pcm_close(hb[i].pcm);
		hb[i].pcm = NULL;
	}
}

/* ---- channel maps: what the PCM itself offers ---------------------------
 *
 * The AML card creates a TDM PCM's "Playback Channel Map" control at that
 * DAI's first prepare and keeps it (yacer's common_drivers patch
 * 10-coreelec-hardening/03); its maps are a fixed table (2, 4, 6, 8
 * channels), not the HDMI sink's ELD. Measured on the box (TV on, 11-30):
 * after a boot no control, the probe found 0 maps, the first 5.1 PCM stream
 * played on TDM-B with no map set (the HDMI layout stayed at its default, 2.0), and
 * the maps appeared only after that open. Its SPDIF-B PCM has no such control
 * at all: a 2-channel map asked of it was refused (ENXIO) at every open.
 * So a map is asked of a PCM only when that PCM offers one for its channel
 * count, and a probe that finds none configures the PCM once (hw_params,
 * which prepares it) and asks again. */
static pthread_mutex_t configured_lock = PTHREAD_MUTEX_INITIALIZER;
static char configured[2 * YSE_MAX_BACKENDS][YSE_PCM_NAME];

/* the PCM was configured (hw_params) at least once by this holder */
static int pcm_configured(const char *name)
{
	int found = 0;
	pthread_mutex_lock(&configured_lock);
	for (unsigned k = 0; k < sizeof(configured) / sizeof(configured[0]) && configured[k][0]; k++)
		if (!strncmp(configured[k], name, YSE_PCM_NAME)) {
			found = 1;
			break;
		}
	pthread_mutex_unlock(&configured_lock);
	return found;
}

static void pcm_mark_configured(const char *name)
{
	pthread_mutex_lock(&configured_lock);
	for (unsigned k = 0; k < sizeof(configured) / sizeof(configured[0]); k++) {
		if (!configured[k][0]) {
			snprintf(configured[k], YSE_PCM_NAME, "%s", name);
			break;
		}
		if (!strncmp(configured[k], name, YSE_PCM_NAME))
			break;
	}
	pthread_mutex_unlock(&configured_lock);
}

/* No other playback PCM of the PCM's card is open (its kernel status, now:
 * a substream nobody holds reads "closed"): the holder's own backends, a
 * carrier held after a film, and any other client included. Configuring an
 * AML TDM PCM re-sends the HDMI TX its audio parameters whenever the HDMI
 * source is past SPDIF (common_drivers auge/tdm.c, aml_dai_tdm_prepare:
 * get_hdmitx_audio_src() > HDMITX_SRC_SPDIF, SPDIF-B included), which would
 * cut into a stream playing on SPDIF-B. */
static int card_playback_idle(snd_pcm_t *pcm)
{
	snd_pcm_info_t *info;
	snd_pcm_info_alloca(&info);
	if (snd_pcm_info(pcm, info) < 0)
		return 0;
	if (snd_pcm_info_get_card(info) < 0)
		return 1; /* no kernel card behind it: nothing there to disturb */
	int card = snd_pcm_info_get_card(info), dev = snd_pcm_info_get_device(info), idle = 1;
	char pat[64];
	snprintf(pat, sizeof(pat), "/proc/asound/card%d/pcm*p/sub*/status", card);
	glob_t g;
	if (glob(pat, 0, NULL, &g) != 0)
		return 0;
	for (size_t k = 0; k < g.gl_pathc && idle; k++) {
		int d;
		if (sscanf(g.gl_pathv[k], "/proc/asound/card%*d/pcm%dp", &d) == 1 && d == dev)
			continue; /* the probe's own */
		FILE *f = fopen(g.gl_pathv[k], "r");
		char line[32] = "";
		if (!f || !fgets(line, sizeof(line), f) || strncmp(line, "closed", 6))
			idle = 0;
		if (f)
			fclose(f);
	}
	globfree(&g);
	return idle;
}

/* the PCM offers a map for n channels (its own query, now) */
static int pcm_offers_map(snd_pcm_t *pcm, unsigned n)
{
	snd_pcm_chmap_query_t **q = snd_pcm_query_chmaps(pcm);
	int found = 0;
	for (int k = 0; q && q[k]; k++)
		if (q[k]->map.channels == n)
			found = 1;
	if (q)
		snd_pcm_free_chmaps(q);
	return found;
}

static void probe_chmaps(struct yse_probe *p, snd_pcm_t *pcm)
{
	snd_pcm_chmap_query_t **q = snd_pcm_query_chmaps(pcm);
	if (q) {
		for (int k = 0; q[k] && p->chmaps_n < 8; k++) {
			if (q[k]->map.channels > YSE_MAX_CH)
				continue;
			p->chmaps[p->chmaps_n].n = q[k]->map.channels;
			for (unsigned c = 0; c < q[k]->map.channels; c++)
				p->chmaps[p->chmaps_n].pos[c] = q[k]->map.pos[c];
			p->chmaps_n++;
		}
		snd_pcm_free_chmaps(q);
	}
}

static void probe(struct yse_backend *b)
{
	struct yse_probe *p = &b->probe;
	memset(p, 0, sizeof(*p));
	snd_pcm_t *pcm;
	if (snd_pcm_open(&pcm, b->pcm, SND_PCM_STREAM_PLAYBACK, SND_PCM_NONBLOCK) < 0)
		return;
	snd_pcm_hw_params_t *hw;
	snd_pcm_hw_params_alloca(&hw);
	snd_pcm_hw_params_any(pcm, hw);
	static const snd_pcm_format_t fmts[] = { SND_PCM_FORMAT_S16_LE, SND_PCM_FORMAT_S24_LE, SND_PCM_FORMAT_S32_LE,
						 SND_PCM_FORMAT_FLOAT_LE, SND_PCM_FORMAT_S24_3LE };
	for (unsigned k = 0; k < sizeof(fmts) / sizeof(fmts[0]); k++)
		if (snd_pcm_hw_params_test_format(pcm, hw, fmts[k]) == 0 &&
		    snd_pcm_hw_params_test_access(pcm, hw, SND_PCM_ACCESS_MMAP_INTERLEAVED) == 0)
			p->formats[p->formats_n++] = fmts[k];
	static const unsigned rates[] = { 32000, 44100, 48000, 88200, 96000, 176400, 192000 };
	for (unsigned k = 0; k < sizeof(rates) / sizeof(rates[0]); k++)
		if (snd_pcm_hw_params_test_rate(pcm, hw, rates[k], 0) == 0)
			p->rates[p->rates_n++] = rates[k];
	snd_pcm_hw_params_get_channels_min(hw, &p->ch_min);
	snd_pcm_hw_params_get_channels_max(hw, &p->ch_max);
	if (p->ch_max > YSE_MAX_CH)
		p->ch_max = YSE_MAX_CH;
	probe_chmaps(p, pcm);
	/* none offered by a PCM never configured here: configured once (the
	 * card's own choice of parameters; hw_params prepares it), then asked
	 * again, only while no other playback PCM of the card is open (the core
	 * probes at its start and when it holds no backend; another client could
	 * hold one). Closed below: nothing stays configured or held. */
	if (!p->chmaps_n && !pcm_configured(b->pcm) && card_playback_idle(pcm) &&
	    snd_pcm_hw_params_set_access(pcm, hw, SND_PCM_ACCESS_MMAP_INTERLEAVED) == 0 &&
	    snd_pcm_hw_params(pcm, hw) == 0) {
		pcm_mark_configured(b->pcm);
		probe_chmaps(p, pcm);
		DBG("probe of %s: configured once, %u channel maps offered then", b->pcm, p->chmaps_n);
	} else if (!p->chmaps_n && !pcm_configured(b->pcm)) {
		DBG("probe of %s: no channel maps; not configured to ask again (the card plays, or it refused)", b->pcm);
	}
	p->ok = 1;
	snd_pcm_close(pcm);
}

/* What the holder did with the cuts the core asked of each backend, for when one is left
 * undone: a fixed ring per backend of its last CUTLOG_N cut events (the open, a cut taken up,
 * a cut done, a view read torn), each with the instant, the core's cut_seq as read, what the
 * holder had seen and done, and cut_from. Written where those happen, never formatted on the
 * tick: said once (cut_undone) when a backend's cut_seq stays past its cut_done as long as the
 * core waits before it says "a landing waited ... for its cut" (FILL_WAIT_DEFECT_NS, 2 s), the
 * DEFECT it explains; the core says its own side with it (core/src/cutlog.rs). On the box
 * (12-05) a renderer output's backend twice kept cut_seq N past done N-1 for 2 s */
#define CUTLOG_N 16
#define CUT_UNDONE_NS 2000000000ull
enum { CE_OPEN = 1, CE_TAKEN = 2, CE_DONE = 3, CE_TORN = 4, CE_MOOT = 5 };
struct cutev {
	uint64_t t;
	uint64_t from;
	uint32_t ev, seq, seen, done;
};
static struct cutev cutlog[YSE_MAX_BACKENDS][CUTLOG_N];
static unsigned cutlog_n[YSE_MAX_BACKENDS];
static uint64_t cut_undone_since[YSE_MAX_BACKENDS];
static uint32_t cut_undone_said[YSE_MAX_BACKENDS];

static void cutlog_note(int i, uint32_t ev, uint32_t seq, uint64_t from)
{
	struct cutev *e = &cutlog[i][cutlog_n[i]++ % CUTLOG_N];
	e->t = now_raw();
	e->ev = ev;
	e->seq = seq;
	e->seen = hb[i].cut_seen;
	e->done = atomic_load(&S->be[i].cut_done);
	e->from = from;
}

/* a backend's cut_seq past its cut_done for CUT_UNDONE_NS: said once per cut_seq, with what
 * the holder holds of it and its last cut events */
static void cut_undone(int i)
{
	struct yse_backend *b = &S->be[i];
	struct hbe *h = &hb[i];
	uint32_t seq = *(volatile uint32_t *)&b->cut_seq, done = atomic_load(&b->cut_done);
	uint64_t now = now_raw();
	if (seq == done) {
		cut_undone_since[i] = 0;
		return;
	}
	if (!cut_undone_since[i])
		cut_undone_since[i] = now;
	if (now - cut_undone_since[i] < CUT_UNDONE_NS || cut_undone_said[i] == seq + 1)
		return;
	cut_undone_said[i] = seq + 1;
	/* one record per line: the events joined on one line passed the log's line (LOGL) and
	 * were cut short, the newest (the ones that say why) lost */
	static const char *const name[] = { "?", "open", "taken", "done", "torn", "moot" };
	unsigned n = cutlog_n[i];
	LOG("backend %d: a cut asked and not done for %.0f ms (cut_seq %u, seen %u, done %u, pending %d, tail open %d, opening %d, open %d, state %u); its last %u cut events follow",
	    i, (now - cut_undone_since[i]) / 1e6, seq, h->cut_seen, done, h->cut_pending, h->tail_open, (int)atomic_load(&h->opening), h->pcm != NULL,
	    atomic_load(&b->hstate), n > CUTLOG_N ? CUTLOG_N : n);
	for (unsigned k = n > CUTLOG_N ? n - CUTLOG_N : 0; k < n; k++) {
		struct cutev *e = &cutlog[i][k % CUTLOG_N];
		LOG("backend %d: cut event: %s -%.1f ms seq %u seen %u done %u from %llu", i, name[e->ev < 6 ? e->ev : 0], (now - e->t) / 1e6, e->seq,
		    e->seen, e->done, (unsigned long long)e->from);
	}
}

/* A backend with no PCM has no DMA and no unread core frames of its own: a cut asked of it
 * has nothing left to cut, and is done. Asked as it closed (the core applied a stream's DROP
 * and posted the CLOSE in one tick, the holder took the CLOSE before its service: the rig,
 * 12-06) or after; else its cut_done stayed one behind for good, the next open took the cut
 * as seen, and a landing there waited 2 s for it (the box, 12-05). Not while it opens: its
 * open takes up what was asked until then (be_open_finish) */
static void cuts_moot(int i)
{
	struct yse_backend *b = &S->be[i];
	struct hbe *h = &hb[i];
	if (h->pcm || atomic_load(&h->opening))
		return;
	uint32_t seq = *(volatile uint32_t *)&b->cut_seq;
	if (seq == h->cut_seen && atomic_load(&b->cut_done) == seq && !h->cut_pending)
		return;
	LOG("backend %d: cut %u asked with no PCM (seen %u, done %u): nothing left to cut, done", i, seq, h->cut_seen, atomic_load(&b->cut_done));
	h->cut_seen = seq;
	h->cut_pending = 0;
	atomic_store(&b->cut_done, seq);
	cutlog_note(i, CE_MOOT, seq, b->cut_from);
}

/* the slow half of an OPEN, on a worker thread: only the PCM it opens and
 * the backend's request fields (fixed while the request is pending) */
static void *be_open_worker(void *arg)
{
	int i = (int)(intptr_t)arg;
	struct yse_backend *b = &S->be[i];
	struct open_job *j = &hb[i].job;
	snd_pcm_t *pcm = NULL;
	int err;
	uint64_t t0 = now_raw();
	j->pcm = NULL;
	if ((err = snd_pcm_open(&pcm, b->pcm, SND_PCM_STREAM_PLAYBACK, SND_PCM_NONBLOCK)) < 0)
		goto out;
	set_card_controls(pcm, b, i);
	snd_pcm_hw_params_t *hw;
	snd_pcm_hw_params_alloca(&hw);
	snd_pcm_uframes_t period = b->period_frames, buffer = b->buffer_frames, boundary;
	unsigned rate = b->rate;
	if ((err = snd_pcm_hw_params_any(pcm, hw)) < 0 ||
	    (err = snd_pcm_hw_params_set_access(pcm, hw, SND_PCM_ACCESS_MMAP_INTERLEAVED)) < 0 ||
	    (err = snd_pcm_hw_params_set_format(pcm, hw, b->format)) < 0 ||
	    (err = snd_pcm_hw_params_set_channels(pcm, hw, b->channels)) < 0 ||
	    (err = snd_pcm_hw_params_set_rate(pcm, hw, rate, 0)) < 0 ||
	    (err = snd_pcm_hw_params_set_period_size_near(pcm, hw, &period, NULL)) < 0 ||
	    (err = snd_pcm_hw_params_set_buffer_size_near(pcm, hw, &buffer)) < 0 ||
	    (err = snd_pcm_hw_params(pcm, hw)) < 0)
		goto fail;
	pcm_mark_configured(b->pcm);
	snd_pcm_sw_params_t *sw;
	snd_pcm_sw_params_alloca(&sw);
	snd_pcm_sw_params_current(pcm, sw);
	snd_pcm_sw_params_get_boundary(sw, &boundary);
	/* started explicitly; never stopped on an underrun, which plays digital
	 * zero (silence fill) rather than stale data */
	if ((err = snd_pcm_sw_params_set_tstamp_mode(pcm, sw, SND_PCM_TSTAMP_ENABLE)) < 0 ||
	    (err = snd_pcm_sw_params_set_tstamp_type(pcm, sw, SND_PCM_TSTAMP_TYPE_MONOTONIC_RAW)) < 0 ||
	    (err = snd_pcm_sw_params_set_start_threshold(pcm, sw, boundary)) < 0 ||
	    (err = snd_pcm_sw_params_set_stop_threshold(pcm, sw, boundary)) < 0 ||
	    (err = snd_pcm_sw_params_set_silence_threshold(pcm, sw, 0)) < 0 ||
	    (err = snd_pcm_sw_params_set_silence_size(pcm, sw, boundary)) < 0 ||
	    (err = snd_pcm_sw_params_set_avail_min(pcm, sw, period)) < 0 ||
	    (err = snd_pcm_sw_params(pcm, sw)) < 0)
		goto fail;
	/* asked only of a PCM that offers a map for that many channels (after
	 * hw_params: a control the card creates at its first prepare exists);
	 * one that offers none plays its one order, and there is nothing to set */
	if (b->chmap_n && !pcm_offers_map(pcm, b->chmap_n))
		DBG("backend %d: %s offers no %u-channel map: none set", i, b->pcm, b->chmap_n);
	else if (b->chmap_n) {
		snd_pcm_chmap_t *m = alloca(sizeof(*m) + b->chmap_n * sizeof(unsigned int));
		m->channels = b->chmap_n;
		for (unsigned c = 0; c < b->chmap_n; c++)
			m->pos[c] = b->chmap[c];
		if ((err = snd_pcm_set_chmap(pcm, m)) < 0) {
			/* said whole: what was asked, and what the device offers now (on
			 * the box after a core-only restart every open said ENXIO here and
			 * no stream played until the holder restarted) */
			char want[96] = "", got[160] = "";
			for (unsigned c = 0, o = 0; c < b->chmap_n && o + 8 < sizeof(want); c++)
				o += snprintf(want + o, sizeof(want) - o, "%s%u", c ? "," : "", b->chmap[c]);
			snd_pcm_chmap_query_t **q = snd_pcm_query_chmaps(pcm);
			for (int k = 0, o = 0; q && q[k] && o + 24 < (int)sizeof(got); k++)
				o += snprintf(got + o, sizeof(got) - o, "%s%u ch", k ? "; " : "", q[k]->map.channels);
			if (q)
				snd_pcm_free_chmaps(q);
			LOG("backend %d: set_chmap [%s] on %s: %s (the device offers: %s)", i, want, b->pcm, snd_strerror(err), got[0] ? got : "none");
		}
	}
	if ((err = snd_pcm_prepare(pcm)) < 0)
		goto fail;
	j->fifo = b->fifo_frames_cfg >= 0 ? b->fifo_frames_cfg : fifo_from_card(pcm, b->frame_bytes);
	j->period = period;
	j->buffer = buffer;
	j->boundary = boundary;
	j->pcm = pcm;
	err = 0;
	fault_open_gate(i);
	goto out;
fail:
	snd_pcm_close(pcm);
out:
	j->err = err;
	j->ns = now_raw() - t0;
	atomic_store(&hb[i].opening, 2);
	return NULL;
}

/* the fast half, on the tick: the backend is in service from here on */
static int be_open_finish(int i)
{
	struct yse_backend *b = &S->be[i];
	struct hbe *h = &hb[i];
	struct open_job *j = &h->job;
	if (j->err < 0)
		return j->err;
	h->pcm = j->pcm;
	h->boundary = j->boundary;
	b->period_frames = j->period;
	b->buffer_frames = j->buffer;
	h->fb = b->frame_bytes;
	h->slot = b->slot_frames;
	h->rep = b->pause_rep_frames;
	h->padlen = b->pad_frames;
	h->pad = (uint8_t *)S + b->pad_off;
	int fifo = j->fifo;
	if (fifo < 0) {
		LOG("backend %d (%s): no \"FRDDR FIFO Bytes\" control and none configured: FIFO taken as 0", i, b->pcm);
		fifo = 0;
	}
	b->fifo_frames = fifo;
	fifo_track(i, h->pcm, b->frame_bytes);
	h->hw_total = h->appl = h->appl_core_end = 0;
	h->player_dry = 0;
	h->player_dry_frames = 0;
	h->c_e_end = 0;
	h->gen_end = ~0u;
	h->started = 0;
	h->drain_t = 0;
	h->assigned = 0;
	h->hw_ub_n = 0;
	h->ub_r = atomic_load(&b->ub_w);
	atomic_store(&b->core_r, 0);
	h->pad_phase = 0;
	h->tail_open = h->cut_pending = 0;
	h->fit_n = h->fit_w = 0;
	/* a cut asked of the slot until now was asked of the DMA it had, gone: taken as seen and
	 * done (the core's next landing here waits for cut_done = cut_seq; a cut seen and left
	 * undone held it 2 s, the box 12-05) */
	h->cut_seen = b->cut_seq;
	h->place_seen = b->place_seq;
	atomic_store(&b->cut_done, h->cut_seen);
	cutlog_note(i, CE_OPEN, b->cut_seq, b->cut_from);
	/* the last consistent view, for a first read found torn (the core inside a commit there, off
	 * its CPU for the reader's whole spin): the backend's fields as they stand now, which nothing
	 * writes until the open is answered (the core's own were written before it posted the OPEN;
	 * its commits come through an output made once the answer is there). Left zeroed, a torn
	 * first read gave cut_seq 0 against the cut taken as seen above: a cut taken up (cut_from 0,
	 * cut_done set back to 0), then at the next read this slot's last cut again, its cut_from
	 * from its earlier life, the backend's core_r put past everything the core wrote and the
	 * backend never started (the rig, 12-06, the read forced torn). The placement's fields as
	 * well: left zeroed, place_seq 0 against the placement taken as seen above was a placement
	 * not yet taken, applied with place_at 0 */
	cview_last[i] = (struct cview){ .c_gen = b->c_gen, .latch_applied = b->latch_applied, .cut_seq = b->cut_seq,
					.write_closed = b->write_closed, .any_boundary = b->any_boundary, .core_w = b->core_w,
					.c_e = b->c_e, .cut_from = b->cut_from, .hide_shift = b->hide_shift,
					.place_seq = b->place_seq, .place_from = b->place_from, .place_at = b->place_at };
	torn_open_view[i] = fault_torn_open_view();
	h->seg_ok = 0;
	h->hold_seen = atomic_load(&b->hold_seq);
	h->hold_active = h->hold_placed = 0;
	h->place_wait = 0;
	h->resuming = 0;
	h->hold_lead = 0;
	h->hold_pad = 0;
	h->place_to = 0;
	h->placed_end = 0;
	h->base_fixed = 0;
	h->base = 0;
	h->sil_to = 0;
	atomic_store(&b->hw_appl, 0);
	atomic_store(&b->hw_core_end, 0);
	atomic_fetch_add(&b->hw_seq, 1);
	atomic_store(&b->hw_total, 0);
	atomic_store(&b->hw_ns, 0);
	atomic_fetch_add(&b->hw_seq, 1);
	LOG("backend %d open %s: %u Hz x %u, fmt %d, period %lu, buffer %lu, fifo %d (%.2f ms off the tick)", i, b->pcm, b->rate,
	    b->channels, b->format, (unsigned long)j->period, (unsigned long)j->buffer, fifo, j->ns / 1e6);
	return 0;
}

/* The openers: one thread per backend slot at normal priority and on every CPU (an SCHED_FIFO
 * worker on the tick's CPU would hold it just the same), made at the start. An OPEN wakes its
 * slot's (Y4: a thread was created per OPEN on the tick, its stack mmapped under mmap_lock) */
static sem_t open_sem[YSE_MAX_BACKENDS];
static int opener_up[YSE_MAX_BACKENDS];

static void *opener(void *arg)
{
	for (;;) {
		while (sem_wait(&open_sem[(int)(intptr_t)arg]) < 0 && errno == EINTR)
			;
		be_open_worker(arg);
	}
	return NULL;
}

static void openers_start(void)
{
	pthread_attr_t a;
	pthread_attr_init(&a);
	pthread_attr_setdetachstate(&a, PTHREAD_CREATE_DETACHED);
	pthread_attr_setinheritsched(&a, PTHREAD_EXPLICIT_SCHED);
	pthread_attr_setschedpolicy(&a, SCHED_OTHER);
	struct sched_param sp = { .sched_priority = 0 };
	pthread_attr_setschedparam(&a, &sp);
	cpu_set_t all;
	CPU_ZERO(&all);
	for (int c = 0; c < CPU_SETSIZE; c++)
		CPU_SET(c, &all);
	pthread_attr_setaffinity_np(&a, sizeof(all), &all);
	for (int i = 0; i < YSE_MAX_BACKENDS; i++) {
		sem_init(&open_sem[i], 0, 0);
		pthread_t t;
		int rc = pthread_create(&t, &a, opener, (void *)(intptr_t)i);
		opener_up[i] = rc == 0;
		if (rc)
			LOG("backend %d: its opener thread: %s", i, strerror(rc));
	}
	pthread_attr_destroy(&a);
}

/* an OPEN: the slot is cleared here, the PCM opens on its opener thread, and the request is
 * answered when the tick finishes it */
static int be_open_start(int i)
{
	memset(&cview_last[i], 0, sizeof(cview_last[i]));
	be_close_now(i); /* (a slot is open here only if it was never closed: now, before its device opens again) */
	/* the slot is reused: a backend that followed what was here before
	 * follows nothing now (its base was fixed when this one closed), else
	 * slots reused in turn would point at each other */
	for (int k = 0; k < YSE_MAX_BACKENDS; k++)
		if (k != i && S->be[k].prev_backend == (uint32_t)i)
			S->be[k].prev_backend = ~0u;
	if (!opener_up[i])
		return -EAGAIN;
	atomic_store(&hb[i].opening, 1);
	sem_post(&open_sem[i]);
	return 0;
}

/* stream frame of a backend's hw frame 0 */
static int64_t be_base(int i);

/* stream frame just after everything committed to backend i */
static int64_t be_end(int i)
{
	struct yse_backend *b = &S->be[i];
	struct cview v;
	cview_read(b, &v);
	uint64_t unread = v.core_w - atomic_load(&b->core_r);
	return be_base(i) + (int64_t)hb[i].appl + (int64_t)unread;
}

static int64_t be_base(int i)
{
	struct hbe *h = &hb[i];
	struct yse_backend *b = &S->be[i];
	if (h->base_fixed)
		return h->base;
	uint32_t p = b->prev_backend;
	if (p < YSE_MAX_BACKENDS && p != (uint32_t)i && hb[p].pcm)
		return be_end(p); /* a route change: this backend follows the old one's last frame */
	return h->base;
}

static void hw_ub_add(struct hbe *h, uint64_t pos)
{
	if (h->hw_ub_n && h->hw_ub[h->hw_ub_n - 1] >= pos)
		return;
	if (h->hw_ub_n == HW_UB) {
		memmove(h->hw_ub, h->hw_ub + HW_UB / 2, sizeof(h->hw_ub[0]) * (HW_UB / 2));
		memmove(h->hw_ub_phase, h->hw_ub_phase + HW_UB / 2, sizeof(h->hw_ub_phase[0]) * (HW_UB / 2));
		h->hw_ub_n = HW_UB / 2;
	}
	h->hw_ub_phase[h->hw_ub_n] = h->pad_phase;
	h->hw_ub[h->hw_ub_n++] = pos;
}

static void hw_ub_prune(struct hbe *h)
{
	uint32_t k = 0;
	while (k + 1 < h->hw_ub_n && h->hw_ub[k + 1] <= h->hw_total)
		k++;
	if (k) {
		memmove(h->hw_ub, h->hw_ub + k, sizeof(h->hw_ub[0]) * (h->hw_ub_n - k));
		memmove(h->hw_ub_phase, h->hw_ub_phase + k, sizeof(h->hw_ub_phase[0]) * (h->hw_ub_n - k));
		h->hw_ub_n -= k;
	}
}

static snd_pcm_sframes_t pcm_write(int i, const uint8_t *src, uint64_t n)
{
	struct hbe *h = &hb[i];
	uint64_t done = 0;
	/* mmap_begin offers the room as of the last pointer sync: a kernel PCM
	 * whose status is not mmapped (the AML card) syncs it only here, on a
	 * rewind or forward, never on snd_pcm_status. Without it the DMA ran dry
	 * before each write (build 7: 2 ms of underrun every 18 ms in AC-3
	 * passthrough, the core ring full) */
	if (snd_pcm_avail_update(h->pcm) < 0)
		return 0;
	while (done < n) {
		const snd_pcm_channel_area_t *areas;
		snd_pcm_uframes_t off, frames = n - done;
		int err = snd_pcm_mmap_begin(h->pcm, &areas, &off, &frames);
		if (err < 0 || frames == 0)
			break;
		uint8_t *dst = (uint8_t *)areas[0].addr + (areas[0].first + off * areas[0].step) / 8;
		if (src)
			memcpy(dst, src + done * h->fb, frames * h->fb);
		else
			memset(dst, 0, frames * h->fb);
		snd_pcm_sframes_t c = snd_pcm_mmap_commit(h->pcm, off, frames);
		if (c < 0)
			break;
		done += c;
	}
	h->appl += done;
	atomic_store(&S->be[i].hw_appl, h->appl);
	return done;
}

/* core ring frames [from, from + n) into the DMA; returns frames copied */
static uint64_t copy_core(int i, uint64_t from, uint64_t n)
{
	struct yse_backend *b = &S->be[i];
	struct hbe *h = &hb[i];
	uint64_t done = 0;
	/* unit boundaries of what is being copied, now at hw positions */
	uint64_t ubw = atomic_load_explicit(&b->ub_w, memory_order_acquire);
	if (ubw - h->ub_r > YSE_UB)
		h->ub_r = ubw - YSE_UB;
	while (h->ub_r < ubw) {
		uint64_t u = b->ub[h->ub_r % YSE_UB];
		if (u >= from + n)
			break;
		if (u >= from)
			hw_ub_add(h, h->appl + (u - from));
		h->ub_r++;
	}
	if (!h->seg_ok || h->seg_next_appl != h->appl || h->seg_next_core != from) {
		h->seg_ok = 1;
		h->seg_appl0 = h->appl;
		h->seg_core0 = from;
	}
	while (done < n) {
		uint64_t pos = (from + done) % b->ring_frames;
		uint64_t k = n - done;
		if (k > b->ring_frames - pos)
			k = b->ring_frames - pos;
		snd_pcm_sframes_t w = pcm_write(i, h->ring + pos * h->fb, k);
		done += w;
		if ((uint64_t)w < k)
			break;
	}
	h->seg_next_appl = h->appl;
	h->seg_next_core = from + done;
	/* does the DMA now end at a unit start (or at the end of what is written)? */
	struct cview v;
	cview_read(b, &v);
	uint64_t end = from + done;
	h->tail_open = 0;
	if (b->iec && !v.any_boundary && end != v.core_w) {
		h->tail_open = 1;
		for (uint64_t r = ubw > YSE_UB ? ubw - YSE_UB : 0; r < ubw; r++)
			if (b->ub[r % YSE_UB] == end) {
				h->tail_open = 0;
				break;
			}
	}
	return done;
}

/* the core position where the unit holding pos ends: the next unit start, or core_w */
static uint64_t core_unit_end(int i, uint64_t pos, uint64_t core_w)
{
	struct yse_backend *b = &S->be[i];
	uint64_t ubw = atomic_load_explicit(&b->ub_w, memory_order_acquire);
	uint64_t r = ubw > YSE_UB ? ubw - YSE_UB : 0;
	for (; r < ubw; r++) {
		uint64_t u = b->ub[r % YSE_UB];
		if (u > pos)
			return u < core_w ? u : core_w;
	}
	return core_w;
}

/* n frames of pad: zeros (PCM), or the core's pattern (IEC: the pause chunk
 * Kodi's packer writes for the session), continued from where the last pad
 * stopped, so the pads are Kodi's chunks one after another. n is a whole
 * number of pause bursts. */
static uint64_t pad_run(int i, uint64_t n)
{
	struct yse_backend *b = &S->be[i];
	struct hbe *h = &hb[i];
	uint64_t done = 0;
	h->seg_ok = 0;
	if (!b->iec || !h->rep || !h->pad || !h->padlen) {
		hw_ub_add(h, h->appl);
		return pcm_write(i, NULL, n);
	}
	n = n / h->rep * h->rep;
	while (done < n) {
		uint64_t off = h->pad_phase % h->padlen;
		uint64_t k = n - done;
		if (k > h->padlen - off)
			k = h->padlen - off;
		hw_ub_add(h, h->appl);
		uint64_t w = pcm_write(i, h->pad + off * h->fb, k);
		done += w;
		h->pad_phase = (off + w) % h->padlen;
		if (w < k)
			break;
	}
	return done;
}

/* one pad unit: a whole data-burst slot of pause bursts (IEC), or what keeps
 * the PCM at its low water (PCM) */
static uint64_t pad_unit(int i, uint64_t want_pcm)
{
	struct yse_backend *b = &S->be[i];
	struct hbe *h = &hb[i];
	uint64_t n;
	if (b->iec && h->rep && h->pad) {
		/* whole pause bursts of the session's repetition: the DMA buffer can
		 * be shorter than a data slot (MAT: 3840 frames, 16 ms at 192 kHz is
		 * 3072), so a slot-sized unit would be cut by the room */
		uint64_t fill = h->appl > h->hw_total ? h->appl - h->hw_total : 0;
		uint64_t room = b->buffer_frames > fill ? b->buffer_frames - fill : 0;
		uint64_t k = (want_pcm + h->rep - 1) / h->rep * h->rep;
		if (k > room / h->rep * h->rep)
			k = room / h->rep * h->rep;
		n = k ? pad_run(i, k) : 0;
	} else {
		n = pad_run(i, want_pcm);
	}
	h->tail_open = 0;
	if (trace)
		fprintf(trace, "pad %d t %llu n %llu at %llu\n", i, (unsigned long long)now_raw(), (unsigned long long)n, (unsigned long long)(h->appl - n));
	atomic_fetch_add(&b->pads, 1);
	atomic_fetch_add(&b->pad_total, n);
	return n;
}

/* drop what is not yet past the driver point, keeping a burst boundary:
 * rewind the DMA to the first unit start past hw + margin */
static int cut_dma(int i);

/* a cut from the holder itself (it owns the stream): what the core wrote
 * before now goes, after the unit the DMA is in */
static void holder_cut(int i)
{
	struct cview v;
	if (!hb[i].pcm || cview_read(&S->be[i], &v) < 0)
		return;
	hb[i].cut_pending = 1;
	hb[i].cut_from = v.core_w;
	cut_dma(i);
}

/* the cut margin (YSE_CUT_MARGIN_NS) in frames: a rewind keeps this far past the DMA pointer,
 * which moves while the holder rewinds */
static uint64_t cut_margin_frames(uint64_t rate)
{
	return rate * YSE_CUT_MARGIN_NS / 1000000000u;
}

/* rewind the DMA tail to the first unit start at or past both hw + margin
 * and `at_least` (an appl position); the pad pattern resumes in the phase it
 * had there */
static int cut_dma_to(int i, uint64_t at_least)
{
	struct yse_backend *b = &S->be[i];
	struct hbe *h = &hb[i];
	if (!h->pcm)
		return 0;
	snd_pcm_sframes_t rw = snd_pcm_rewindable(h->pcm);
	if (rw <= 0)
		return 0;
	uint64_t margin = cut_margin_frames(b->rate);
	if ((uint64_t)rw <= margin)
		return 0;
	uint64_t lowest = h->appl - (uint64_t)rw + margin;
	if (lowest < at_least)
		lowest = at_least;
	uint64_t to = h->appl, phase = h->pad_phase;
	struct cview v;
	cview_read(b, &v);
	if (b->iec) {
		for (uint32_t k = 0; k < h->hw_ub_n; k++)
			if (h->hw_ub[k] >= lowest) {
				to = h->hw_ub[k];
				phase = h->hw_ub_phase[k];
				break;
			}
	} else {
		to = lowest;
	}
	if (to >= h->appl)
		return 0;
	snd_pcm_sframes_t r = snd_pcm_rewind(h->pcm, h->appl - to);
	if (r <= 0)
		return 0;
	h->appl -= r;
	if (h->appl == to) {
		h->tail_open = 0; /* it ends at a unit start now */
		h->pad_phase = phase;
	}
	if (h->appl_core_end > h->appl)
		h->appl_core_end = h->appl;
	if (h->placed_end > h->appl)
		h->placed_end = h->appl;
	while (h->hw_ub_n && h->hw_ub[h->hw_ub_n - 1] >= h->appl)
		h->hw_ub_n--;
	if (h->seg_ok && h->seg_next_appl > h->appl) {
		if (h->appl >= h->seg_appl0) {
			h->seg_next_core -= h->seg_next_appl - h->appl;
			h->seg_next_appl = h->appl;
		} else {
			h->seg_ok = 0;
		}
	}
	atomic_store(&b->hw_appl, h->appl);
	DBG("backend %d: cut %ld frames of the DMA tail", i, (long)r);
	return 1;
}

static int cut_dma(int i)
{
	return cut_dma_to(i, 0);
}

static void driver_line(int i, double *x_at_stamp, double *ns_per_frame);

/* the driver point (pointer units less the FIFO) at a RAW instant */
static double driver_at(int i, uint64_t t)
{
	double xs, p;
	driver_line(i, &xs, &p);
	return xs - fifo_frames_now(i) + ((double)(int64_t)(t - hb[i].t_stamp)) / p;
}

/* frames past the driver point at the restart a release can still place the first held frame
 * at: the core sees the restart on the page within its tick, later by its worst wake lateness,
 * and kicks the holder (YSE_MSG_KICK), which acts at once, later by its own; the DMA's FIFO
 * lies between the driver point and the frames a rewind can reach, and the rewind keeps its
 * cut margin. Without the FIFO and the two latenesses the release came a few frames late
 * after any restart the core saw at the end of its tick (the rig, 12-06: "released 0.06 ms
 * late", "+2.8 frames placed", and every delay told while stopped that much early; 4 frames
 * under load), the holder unable to place a frame in the past */
static uint64_t hold_margin(int i)
{
	uint64_t rate = S->be[i].rate;
	uint64_t ns = (uint64_t)tick_us * 1000 + atomic_load(&S->core_late_play_ns) + atomic_load(&S->holder_late_play_ns);
	return cut_margin_frames(rate) + (uint64_t)ceil(fifo_frames_now(i)) + (ns * rate + 999999999) / 1000000000;
}

/* a hold's lead: `lead` frames heard past the stop (hold_lead), and the pad a release puts
 * before the first held frame where that is nearer the driver point than a release can place
 * (`hold_margin`), both said to the core with it: the timeline tells the direct route with
 * both, the core the renderer route, the release places them. Fixed for the hold: told while
 * stopped is where the first held frame goes */
static void hold_tell(int i, double lead)
{
	struct yse_backend *b = &S->be[i];
	struct hbe *h = &hb[i];
	double m = (double)hold_margin(i);
	h->hold_lead = lead;
	h->hold_pad = lead < m ? m - lead : 0;
	atomic_store(&b->hold_pad, (int64_t)llround(h->hold_pad * 1000.0));
	atomic_store(&b->hold_lead, (int64_t)llround(h->hold_lead * 1000.0));
}

/* the soft hold begins: the DMA tail past the driver point (plus the
 * rewind margin) goes back, at a unit start; the core frames in it go back
 * into the core ring (core_r moves back), so nothing is lost; from here no
 * core frame is copied and the carrier plays */
static void hold_begin(int i, uint64_t t_stop)
{
	struct yse_backend *b = &S->be[i];
	struct hbe *h = &hb[i];
	h->hold_active = 1;
	h->hold_placed = 0;
	h->resuming = 0;
	h->hold_lead = 0;
	h->hold_pad = 0;
	h->place_to = 0;
	h->placed_end = 0;
	if (!h->started)
		return;
	uint64_t was = h->appl;
	cut_dma_to(i, h->seg_ok ? h->seg_appl0 : h->appl_core_end);
	if (h->seg_ok && h->seg_next_appl == h->appl && h->seg_next_core < atomic_load(&b->core_r)) {
		uint64_t back = h->seg_next_core;
		pub_core_pos(b, back, h->appl_core_end);
		/* their unit starts are translated again when they are copied again */
		uint64_t ubw = atomic_load_explicit(&b->ub_w, memory_order_acquire);
		uint64_t oldest = ubw > YSE_UB ? ubw - YSE_UB : 0;
		while (h->ub_r > oldest && b->ub[(h->ub_r - 1) % YSE_UB] >= back)
			h->ub_r--;
	}
	/* the content heard after the stop ends at the last core frame left in
	 * the DMA: the first held frame lies that far past the stop's driver point */
	double lead = (double)h->appl_core_end - driver_at(i, t_stop);
	hold_tell(i, lead > 0 ? lead : 0);
	LOG("backend %d: held at the clock's stop: %llu frames of the DMA tail back, the first held frame %.1f frames past the stop (told %.1f: %.1f frames of pad for what a release can place)",
	    i, (unsigned long long)(was - h->appl), h->hold_lead, h->hold_lead + h->hold_pad, h->hold_pad);
}

/* the lead a release keeps: what the hold was told with (`hold_tell`) */
static double hold_lead_told(int i)
{
	return hb[i].hold_lead + hb[i].hold_pad;
}

/* What each pause hold's release did, for when one lands late: a fixed ring per backend of its
 * last HOLDLOG_N releases, each with the restart asked (hold_t_ns) and the instant it was
 * acted on, the driver point at both, the lead told while stopped, the FIFO and the
 * rewindable frames then, where the first held frame was to go and where it could go at the
 * earliest (`lowest`). Written at each release, never formatted on the tick: said with the
 * "released ... late" line, the error every delay told while stopped then has (the first
 * held frame heard that much later than told) */
#define HOLDLOG_N 8
struct holdrec {
	uint64_t t_req, t_proc;
	double x_req, x_proc, lead, fifo, to, lowest;
	int64_t rw;
};
static struct holdrec holdlog[YSE_MAX_BACKENDS][HOLDLOG_N];
static unsigned holdlog_n[YSE_MAX_BACKENDS];

static void holdlog_say(int i)
{
	/* one record per line: joined, they passed the log's line (LOGL) and were cut short */
	unsigned n = holdlog_n[i];
	LOG("backend %d: its last %u releases follow (frames past the driver point at the restart asked)", i, n > HOLDLOG_N ? HOLDLOG_N : n);
	for (unsigned k = n > HOLDLOG_N ? n - HOLDLOG_N : 0; k < n; k++) {
		struct holdrec *r = &holdlog[i][k % HOLDLOG_N];
		LOG("backend %d: release: acted on %.3f ms after the restart, the driver point moved %.1f frames; lead told %.1f, FIFO %.1f, rewindable %lld; to %.1f, lowest %.1f (%+.1f frames late)",
		    i, (r->t_proc - r->t_req) / 1e6, r->x_proc - r->x_req, r->lead, r->fifo, (long long)r->rw, r->to - r->x_req, r->lowest - r->x_req,
		    r->lowest - r->to);
	}
}

/* a release's placement: pads up to place_to as far as the DMA has room */
static void place_pads(int i)
{
	struct yse_backend *b = &S->be[i];
	struct hbe *h = &hb[i];
	if (h->place_to <= h->appl) {
		h->place_to = 0;
		return;
	}
	uint64_t fill = h->appl > h->hw_total ? h->appl - h->hw_total : 0;
	uint64_t room = b->buffer_frames > fill ? b->buffer_frames - fill : 0;
	uint64_t n = h->place_to - h->appl;
	if (n > room)
		n = room;
	if (b->iec && h->rep)
		n = n / h->rep * h->rep;
	if (n)
		pad_run(i, n);
	if (h->appl >= h->place_to)
		h->place_to = 0;
}

enum { PLACE_NONE, PLACE_FIRST, PLACE_FILLING };

/* a placement (yse_shm.h place_at), its frame next in the core ring: the pads before it up to
 * place_at, or its own pads past it taken back (never a core frame, never inside the rewind
 * margin: then as early as the DMA allows, said). A bitstream's pads are whole pause bursts:
 * up to the last that fits, as a release places (hold_end) */
static void place_apply(int i, const struct cview *v)
{
	struct yse_backend *b = &S->be[i];
	struct hbe *h = &hb[i];
	h->place_seen = v->place_seq;
	h->hold_placed = 1; /* no promise cut before it (cleared once its frames are read) */
	uint64_t at = v->place_at;
	/* Its first frame goes at `at` (or at appl, the DMA past it already): until a frame of it is
	 * in, the carrier's pads stay out (be_service). A placement the core committed before the
	 * frames after it (its tick's write after the commit outlasting this tick) found the core
	 * ring empty behind it, and the carrier padded up to its start fill there: the first frame
	 * after those pads, the copy that many frames off its instant from there on (the rig: 431
	 * frames after the start's re-placement, 9 ms). The DMA holds the pads up to `at` meanwhile;
	 * should no frame come by the time the pointer reaches it, the carrier pads again */
	h->place_wait = PLACE_FIRST;
	h->place_wait_at = at > h->appl ? at : h->appl;
	if (h->appl > at)
		cut_dma_to(i, at > h->appl_core_end ? at : h->appl_core_end);
	if (h->appl > at) {
		/* (a bitstream's DMA goes back to a unit start: up to a pause burst past it is that) */
		if (h->appl - at >= (b->iec && h->rep ? h->rep : 1))
			LOG("backend %d: a placement %.2f ms late: the DMA no longer goes back to it", i, (double)(h->appl - at) * 1e3 / b->rate);
		return;
	}
	uint64_t n = at - h->appl;
	if (b->iec && h->rep)
		n = n / h->rep * h->rep;
	DBG("backend %d: placement %u: core frame %llu at DMA frame %llu, %llu frames of pads before it (pointer %llu)", i, v->place_seq,
	    (unsigned long long)v->place_from, (unsigned long long)at, (unsigned long long)n, (unsigned long long)h->hw_total);
	if (n) {
		h->place_to = h->appl + n;
		place_pads(i);
	}
}

/* the timed start's lead-in: the core frames before the first held frame,
 * still in the core ring (the core chose them inside it), are taken again:
 * core_r moves back, the release places the first of them, the held frames
 * follow them */
static void hold_replay(int i, uint64_t n)
{
	struct yse_backend *b = &S->be[i];
	struct hbe *h = &hb[i];
	if (!n || !h->started)
		return;
	uint64_t r = atomic_load_explicit(&b->core_r, memory_order_acquire);
	struct cview v;
	cview_read(b, &v);
	if (n > r || v.core_w - (r - n) > b->ring_frames) {
		LOG("backend %d: the lead-in of %llu frames is no longer in the core ring: none played", i, (unsigned long long)n);
		return;
	}
	uint64_t back = r - n;
	pub_core_pos(b, back, h->appl_core_end);
	uint64_t ubw = atomic_load_explicit(&b->ub_w, memory_order_acquire);
	uint64_t oldest = ubw > YSE_UB ? ubw - YSE_UB : 0;
	while (h->ub_r > oldest && b->ub[(h->ub_r - 1) % YSE_UB] >= back)
		h->ub_r--;
	h->seg_ok = 0;
	LOG("backend %d: the lead-in: %llu frames before the first held frame play again first", i, (unsigned long long)n);
}

/* the soft hold ends at the clock's restart: the first held frame goes at
 * the restart's driver point plus the lead, so the content keeps its place
 * on the clock; the pads before it are cut to there, or added */
static void hold_end(int i, uint64_t t_restart)
{
	struct yse_backend *b = &S->be[i];
	struct hbe *h = &hb[i];
	h->hold_active = 0;
	if (!h->started)
		return;
	h->resuming = 1;
	/* The first held frame where the clock puts it: the lead past the restart's driver point.
	 * A release acted on after its restart came places it there as long as the DMA can still
	 * be rewound to it (`lowest`), and only as late as this release really is when it cannot.
	 * The pad told while stopped (`hold_tell`, the worst a release can be late) is no part of
	 * where it goes: placed with it, the content moved later by the whole pad at every
	 * restart learned from the page, told so (the rig under load: 0.5 to 3.7 ms for a pad of
	 * 28 to 180 frames, its margin grown by one late wake; the box's margins, core 1.74 ms and
	 * holder 2.97 ms at worst, several ms at each). What was told while stopped is long by the
	 * unused pad until the release; the timeline is exact from the release on (placed_end) */
	uint64_t now = now_raw();
	double T = driver_at(i, t_restart) + h->hold_lead;
	uint64_t to = T > 0 ? (uint64_t)llround(T) : 0;
	if (to < h->appl_core_end)
		to = h->appl_core_end;
	snd_pcm_sframes_t rw = snd_pcm_rewindable(h->pcm);
	uint64_t lowest = rw > 0 ? h->appl - (uint64_t)rw + cut_margin_frames(b->rate) : h->appl;
	if (lowest < h->appl_core_end)
		lowest = h->appl_core_end;
	struct holdrec *rec = &holdlog[i][holdlog_n[i]++ % HOLDLOG_N];
	*rec = (struct holdrec){ .t_req = t_restart, .t_proc = now, .x_req = driver_at(i, t_restart), .x_proc = driver_at(i, now),
				 .lead = T - driver_at(i, t_restart), .fifo = fifo_frames_now(i), .to = (double)to, .lowest = (double)lowest, .rw = rw };
	if (to < lowest) {
		LOG("backend %d: released %.2f ms late for the clock's restart", i, (double)(lowest - to) * 1e3 / b->rate);
		holdlog_say(i);
		to = lowest;
	}
	if (to < h->appl) {
		/* back to `to` itself (PCM), or (IEC) to the last pause-burst start
		 * at or before it: the pads past the last core frame are whole pause
		 * bursts of the session's repetition from each pad run's start */
		uint64_t at = to, phase = h->pad_phase;
		if (b->iec && h->rep) {
			uint64_t base = h->appl_core_end, bphase = ~0ull;
			for (uint32_t k = 0; k < h->hw_ub_n; k++)
				if (h->hw_ub[k] >= h->appl_core_end && h->hw_ub[k] <= to) {
					base = h->hw_ub[k];
					bphase = h->hw_ub_phase[k];
				}
			at = base + (to - base) / h->rep * h->rep;
			if (at < lowest)
				at = base + (lowest - base + h->rep - 1) / h->rep * h->rep;
			phase = bphase == ~0ull ? h->pad_phase : h->padlen ? (bphase + (at - base)) % h->padlen : 0;
			if (bphase == ~0ull)
				at = h->appl; /* no pad run known before it: keep what is there */
		}
		if (at < h->appl) {
			snd_pcm_sframes_t r = snd_pcm_rewind(h->pcm, h->appl - at);
			if (r > 0) {
				h->appl -= r;
				if (h->appl == at)
					h->pad_phase = phase;
				while (h->hw_ub_n && h->hw_ub[h->hw_ub_n - 1] >= h->appl)
					h->hw_ub_n--;
				atomic_store(&b->hw_appl, h->appl);
			}
		}
	}
	/* the pads up to it go in as the DMA has room: a lead longer than the
	 * DMA buffer (a burst's on a bitstream, the pipeline target after a cut)
	 * is placed over the next ticks, the held frames only after it */
	if (h->appl < to) {
		uint64_t n = to - h->appl;
		if (b->iec && h->rep)
			n = n / h->rep * h->rep;
		h->place_to = h->appl + n;
		place_pads(i);
	}
	h->tail_open = 0;
	h->hold_placed = 1;
	h->placed_end = h->place_to ? h->place_to : h->appl;
	double first = (double)h->placed_end;
	LOG("backend %d: released at the clock's restart: the first held frame %.1f frames past its driver point (%+.1f frames placed)%s",
	    i, first - driver_at(i, t_restart), first - T, h->place_to ? ", the pads before it going in over the next ticks" : "");
}

static void status_update(int i);

/* the core's hold requests, in order */
static void hold_service(int i)
{
	struct yse_backend *b = &S->be[i];
	struct hbe *h = &hb[i];
	uint32_t q = atomic_load_explicit(&b->hold_seq, memory_order_acquire);
	if (q == h->hold_seen || h->cut_pending)
		return;
	if (!b->hold_on && h->hold_active && fault_late_release_ns()) {
		/* (the fault: acted on at that instant, the tick held to it) */
		uint64_t at = b->hold_t_ns + fault_late_release_ns(), now = now_raw();
		if (now < at) {
			struct timespec ts = { (time_t)((at - now) / 1000000000ull), (long)((at - now) % 1000000000ull) };
			nanosleep(&ts, NULL);
		}
		/* acted on as a tick that starts then: the pointer read then (a stale one leaves the
		 * rewind more room than a release acted on then has) */
		status_update(i);
	}
	h->hold_seen = q;
	uint32_t on = b->hold_on;
	uint64_t t = b->hold_t_ns;
	if (on && !h->hold_active)
		hold_begin(i, t);
	else if (!on && h->hold_active) {
		hold_replay(i, b->hold_replay);
		hold_end(i, t);
	}
	atomic_store_explicit(&b->hold_done, q, memory_order_release);
}

static void status_update(int i)
{
	struct hbe *h = &hb[i];
	snd_pcm_status_t *s;
	snd_pcm_status_alloca(&s);
	if (snd_pcm_status(h->pcm, s) < 0)
		return;
	/* the snapshot's avail is hw + buffer - appl (playback), at the same
	 * instant as its stamp; it exceeds the buffer once the pointer passes appl */
	int64_t hw = (int64_t)h->appl + (int64_t)snd_pcm_status_get_avail(s) - (int64_t)S->be[i].buffer_frames;
	if (hw > (int64_t)h->hw_total)
		h->hw_total = hw;
	snd_htimestamp_t ts;
	snd_pcm_status_get_htstamp(s, &ts);
	h->t_stamp = (uint64_t)ts.tv_sec * 1000000000ull + ts.tv_nsec;
	if (!h->t_stamp)
		h->t_stamp = now_raw();
	if (h->started) {
		if (!h->fit_n)
			h->fit_t_base = h->t_stamp;
		h->fit_t[h->fit_w] = (double)(int64_t)(h->t_stamp - h->fit_t_base);
		h->fit_x[h->fit_w] = (double)hw;
		h->fit_w = (h->fit_w + 1) % FIT_N;
		if (h->fit_n < FIT_N)
			h->fit_n++;
	}
	/* where in its frame the pointer's line puts it at the stamp: the core
	 * places frames from this pair (vs.rs off_land), and the integer alone
	 * is up to a frame short of the position the timelines tell */
	double xs, npf;
	driver_line(i, &xs, &npf);
	double frac = xs - (double)h->hw_total;
	uint32_t frac_m = frac <= 0 ? 0 : frac >= 1 ? 1000 : (uint32_t)llround(frac * 1000.0);
	/* the pointer and its instant, for the core's view of the DMA fill */
	atomic_fetch_add(&S->be[i].hw_seq, 1);
	atomic_store(&S->be[i].hw_total, h->hw_total);
	atomic_store(&S->be[i].hw_ns, h->started && snd_pcm_status_get_state(s) == SND_PCM_STATE_RUNNING ? h->t_stamp : 0);
	atomic_store(&S->be[i].hw_frac_mframes, frac_m);
	atomic_fetch_add(&S->be[i].hw_seq, 1);
	if (h->hw_total > h->appl)
		atomic_store(&S->be[i].xruns, h->hw_total - h->appl); /* frames of silence fill past appl */
	hw_ub_prune(h);
}

/* the stream whose plugin ring the holder consumes for backend i, or -1 */
static int holder_stream_of(int i)
{
	uint32_t s = S->be[i].stream_slot;
	if (s >= YSE_MAX_STREAMS || !hs[s].st || !atomic_load(&S->streams[s].used))
		return -1;
	if (atomic_load(&hs[s].st->owner) != YSE_OWNER_HOLDER || atomic_load(&S->streams[s].backend) != (uint32_t)i)
		return -1;
	return s;
}

static void notify(struct hstream *x)
{
	uint64_t r = atomic_load(&x->st->rpos);
	if (r - atomic_load(&x->st->notified) >= x->st->period_frames / 2 || r < atomic_load(&x->st->notified)) {
		atomic_store(&x->st->notified, r);
		uint64_t one = 1;
		/* a full eventfd is a pending wakeup already */
		(void)!write(x->evfd, &one, sizeof(one));
	}
}

/* the holder owns stream s: client frames pass at the pad's pace (they are
 * not played; the carrier is) */
static void holder_take(int s, uint64_t frames)
{
	struct hstream *x = &hs[s];
	struct yse_stream *st = x->st;
	uint32_t state = atomic_load(&st->state);
	if (state != YSE_ST_RUNNING && state != YSE_ST_DRAINING)
		return;
	uint64_t w = atomic_load_explicit(&st->wpos, memory_order_acquire), r = atomic_load(&st->rpos);
	uint64_t k = w - r < frames ? w - r : frames;
	atomic_store_explicit(&st->rpos, r + k, memory_order_release);
	x->c_e = r + k;
	notify(x);
}

/* The player was told its next frame goes at the promise (the end of the
 * timeline it read while all it wrote was committed). Pads added after that
 * (the carrier) are cut back to it now that the frames arrive, so every pad
 * is told or cut; with no promise since the last frames, all the pads go.
 * Only pads are cut: never below the last core frame, never what is played
 * or within a millisecond of it. */
static void promise_cut(int i)
{
	struct hbe *h = &hb[i];
	if (h->gen_end == ~0u)
		return;
	for (int s = 0; s < YSE_MAX_STREAMS; s++) {
		struct yse_stream *st = hs[s].st;
		if (!st || !atomic_load(&S->streams[s].used) || atomic_load(&S->streams[s].backend) != (uint32_t)i ||
		    atomic_load(&st->owner) != YSE_OWNER_CORE)
			continue;
		uint32_t q = atomic_load_explicit(&st->pr_seq, memory_order_acquire);
		if (q & 1)
			return; /* being made: it is a later promise, the next tick sees it */
		uint32_t g = st->pr_gen;
		uint64_t w = st->pr_wpos;
		int64_t e = st->pr_e;
		atomic_thread_fence(memory_order_acquire);
		if (atomic_load_explicit(&st->pr_seq, memory_order_relaxed) != q)
			return;
		/* no delay was told since the last frames: they follow on directly */
		int64_t to = g == h->gen_end && w == h->c_e_end ? e - be_base(i) : (int64_t)h->appl_core_end;
		if (to < (int64_t)h->appl_core_end)
			to = (int64_t)h->appl_core_end;
		if (to < (int64_t)h->appl) {
			uint64_t before = h->appl;
			cut_dma_to(i, (uint64_t)to);
			DBG("backend %d: %llu pad frames past the promise cut (%lld past it left)", i,
			    (unsigned long long)(before - h->appl), (long long)h->appl - to);
		}
		return;
	}
}

/* a stream on backend i the core owns is playing (running, its frames
 * the programme): no pad may go in under it, only its own frames */
/* a running core stream on backend i whose writer's own ring is empty: its writer wrote
 * nothing more, so no frame of it was late. Its role (a player, or the renderer's own output),
 * or -1 when none is empty. A latch still being applied does not make it the core's: with the
 * ring empty there is nothing of the writer's to play (the rig: a 1-frame dry at an idle VS
 * Off's landing, said as "the core late" while the sink wrote nothing) */
static int ring_empty_role(int i)
{
	for (int s = 0; s < YSE_MAX_STREAMS; s++) {
		struct yse_stream *st = hs[s].st;
		if (st && atomic_load(&S->streams[s].used) && atomic_load(&S->streams[s].backend) == (uint32_t)i &&
		    atomic_load(&st->owner) == YSE_OWNER_CORE && atomic_load(&st->state) == YSE_ST_RUNNING &&
		    atomic_load(&st->wpos) == atomic_load(&st->rpos))
			return (int)st->role;
	}
	return -1;
}

static int core_stream_running(int i)
{
	for (int s = 0; s < YSE_MAX_STREAMS; s++) {
		struct yse_stream *st = hs[s].st;
		if (st && atomic_load(&S->streams[s].used) && atomic_load(&S->streams[s].backend) == (uint32_t)i &&
		    atomic_load(&st->owner) == YSE_OWNER_CORE && atomic_load(&st->state) == YSE_ST_RUNNING)
			return 1;
	}
	return 0;
}

static void be_service(int i)
{
	int publish_pending = 0;
	struct yse_backend *b = &S->be[i];
	struct hbe *h = &hb[i];
	cuts_moot(i);
	cut_undone(i);
	if (!atomic_load(&S->render_input_ended))
		h->render_end_said = 0;
	if (!h->pcm)
		return;
	status_update(i);
	/* the levels the DMA is padded to, read before the view: the core raises
	 * an HDMI copy's start fill only once its frames over it are committed
	 * (beside.rs beside_start, a release store after the commit), so a start
	 * fill read raised comes with those frames in the view. Read after it, a
	 * commit and a raise between the two reads padded the copy up to the new
	 * fill under frames already there */
	uint32_t start_frames = __atomic_load_n(&b->start_frames, __ATOMIC_ACQUIRE);
	uint32_t low_frames = __atomic_load_n(&b->low_frames, __ATOMIC_ACQUIRE);
	/* a core preempted inside its commit: its last consistent view (older,
	 * never torn), so the DMA is still fed or padded; a late core is covered */
	struct cview v;
	if (cview_read(b, &v) < 0)
		cutlog_note(i, CE_TORN, v.cut_seq, v.cut_from);
	fault_late_view();
	/* a cut the core asked for: drop its unread frames before cut_from, then
	 * the DMA tail */
	if (v.cut_seq != h->cut_seen) {
		h->cut_seen = v.cut_seq;
		h->cut_from = v.cut_from;
		h->cut_pending = 1;
		cutlog_note(i, CE_TAKEN, v.cut_seq, v.cut_from);
		if (fault_drop_cut()) {
			h->cut_pending = 0;
			LOG("backend %d: fault: cut %u seen, not done", i, v.cut_seq);
		}
		cut_dma(i);
		/* what was held goes with the cut: what follows is new content,
		 * placed at the driver point when the hold ends */
		h->place_to = 0;
		h->placed_end = 0;
		h->resuming = 0;
		if (h->hold_active)
			hold_tell(i, (double)b->hold_cut_lead);
	}
	if (h->cut_pending) {
		/* never leave a burst in part: a DMA that ends inside a unit gets the
		 * rest of it first, then the frames before cut_from go */
		uint64_t cr = atomic_load(&b->core_r);
		if (h->tail_open && cr < v.cut_from) {
			uint64_t end = core_unit_end(i, cr, v.core_w);
			uint64_t fill0 = h->appl > h->hw_total ? h->appl - h->hw_total : 0;
			uint64_t room0 = b->buffer_frames > fill0 ? b->buffer_frames - fill0 : 0;
			uint64_t k = end - cr < room0 ? end - cr : room0;
			if (k) {
				uint64_t c = copy_core(i, cr, k);
				cr += c;
				h->appl_core_end = h->appl;
				pub_core_pos(b, cr, h->appl_core_end);
				if (cr == v.core_w) {
					h->c_e_end = v.c_e;
					h->gen_end = v.c_gen;
				}
			}
			if (cr == end)
				h->tail_open = 0;
		}
		if (!h->tail_open) {
			if (cr < h->cut_from)
				pub_core_pos(b, h->cut_from, h->appl_core_end);
			h->cut_pending = 0;
			atomic_store(&b->cut_done, h->cut_seen);
			cutlog_note(i, CE_DONE, h->cut_seen, h->cut_from);
		} else {
			publish_pending = 1;
		}
	}
	/* the pointer ran past what was written (an underrun, played as silence
	 * fill): writing at appl would land behind the pointer, so appl moves up
	 * to it first, as an ALSA client does after an xrun it does not stop on.
	 * Not on a backend write-closed with everything taken (a route change's
	 * play-out): nothing is written there again, and moved up, appl would
	 * count the silence fill as frames of the stream. The driver point would
	 * run on through it (its cap is appl) and the next backend's base, this
	 * one's end, would step by each move: between two publishes the told
	 * delay ran short by up to a tick of frames in the route change's gap,
	 * where nothing passes (41 frames at 96 kHz, 14 at 48 kHz) */
	int played_out = v.write_closed && v.core_w == atomic_load(&b->core_r) && !h->cut_pending;
	if (h->started && h->hw_total > h->appl && !played_out) {
		snd_pcm_sframes_t f = snd_pcm_forward(h->pcm, h->hw_total - h->appl);
		if (f > 0) {
			if (trace)
				fprintf(trace, "forward %d t %llu by %lld at %llu\n", i, (unsigned long long)now_raw(), (long long)f, (unsigned long long)h->appl);
			h->appl += f; /* silence fill, not client frames: appl_core_end stays */
			h->tail_open = 0;
			if (!core_stream_running(i))
				h->sil_to = h->appl;
			atomic_store(&b->hw_appl, h->appl);
			/* the DMA ran dry under a stream that plays: silence inside the
			 * programme, a defect of the engine's lead, said loudly */
			if (!b->iec && !h->hold_active && core_stream_running(i)) {
				/* Every frame of silence fill moves what plays after it (dry_frames: the
				 * renderer route's fit takes it as a step). Who had nothing decides what it
				 * is. The core late with the frames waiting, or the renderer's own output
				 * empty (the Virtual Sound pipeline behind: a set switch's rebuild), is the
				 * engine's defect: dry_events, said loudly. A player's own ring empty is the
				 * player's underrun, as hardware plays it (no pad, its next frame at once):
				 * Kodi's sink left running after a stop or with nothing playing writes
				 * nothing on this device (the box: 2000 to 3100 "defects" for 4 s after
				 * each, idle VS Offs among them); said once per run, its frames at its end */
				atomic_fetch_add(&S->dry_frames[i], (uint64_t)f);
				int role = ring_empty_role(i);
				/* a player's own underrun runs until its frames are copied again ("writes
				 * again"): a forward in the tick its first frames came, before the core took
				 * them, is the end of that underrun, not the core late (the rig: a 1-frame
				 * DEFECT as an idle player wrote again after 9 s of nothing, 1 run in 4) */
				if (role < 0 && h->player_dry)
					role = YSE_ROLE_PLAYER;
				if (role == YSE_ROLE_RENDER && atomic_load(&S->render_input_ended)) {
					/* the renderer's output empty with the programme ended (every player on
					 * the renderer route drained, the renderer given and having read all of
					 * it): the fill after its last frame is the end, no defect */
					if (!h->render_end_said)
						LOG("backend %d: the renderer's output ends with the programme: the hardware's silence fill after its last frame (no engine defect)", i);
					h->render_end_said = 1;
				} else if (role == YSE_ROLE_PLAYER) {
					if (!h->player_dry)
						LOG("backend %d: the player writes nothing under its running stream: the hardware's silence fill plays until it does (its underrun, no engine defect)", i);
					h->player_dry = 1;
					h->player_dry_frames += (uint64_t)f;
				} else {
					uint64_t ev = atomic_fetch_add(&S->dry_events[i], 1) + 1;
					h->dry_pub_from = now_raw();
					LOG("DEFECT backend %d: the DMA ran dry under a playing stream: %lld frames of the hardware's silence fill played (%llu in all, %llu frames); %s; the holder's worst tick lateness %.3f ms",
					    i, (long long)f, (unsigned long long)ev, (unsigned long long)atomic_load(&S->dry_frames[i]),
					    role == YSE_ROLE_RENDER ? "the renderer's output empty" : "the player's frames waiting (the core late)",
					    atomic_load(&S->holder_late.max_ns) / 1e6);
				}
			}
		}
	}
	hold_service(i);
	/* the first frames after a carrier: pads past the promise go first
	 * (not after a release, nor with the core's placement: the first frame is placed already) */
	if (h->started && !h->cut_pending && !h->hold_active && !h->hold_placed && v.place_seq == h->place_seen &&
	    v.core_w > atomic_load(&b->core_r) &&
	    h->appl > h->appl_core_end)
		promise_cut(i);
	uint64_t fill = h->appl > h->hw_total ? h->appl - h->hw_total : 0;
	uint64_t room = b->buffer_frames > fill ? b->buffer_frames - fill : 0;
	uint64_t cr = atomic_load(&b->core_r);
	uint64_t unread = v.core_w > cr ? v.core_w - cr : 0;
	if (unread > b->ring_frames) { /* cannot happen with a sane core: resynchronise */
		LOG("backend %d: core ring overrun (%llu unread)", i, (unsigned long long)unread);
		cr = v.core_w - b->ring_frames;
		unread = b->ring_frames;
	}
	/* the core's placement: its frame goes where it was placed, the frames before it first */
	int placing = v.place_seq != h->place_seen && v.place_at && !h->cut_pending && !h->hold_active;
	if (placing && cr > v.place_from)
		h->place_seen = v.place_seq; /* a cut took the ring past it: nothing of it to place */
	else if (placing && cr == v.place_from) {
		/* (the DMA as the placement left it: read before it, the fill was the cut's, a
		 * re-placement's margin, and the carrier below padded up to the start fill from
		 * there, after the placement's first frames) */
		place_apply(i, &v);
		fill = h->appl > h->hw_total ? h->appl - h->hw_total : 0;
		room = b->buffer_frames > fill ? b->buffer_frames - fill : 0;
	}
	placing = v.place_seq != h->place_seen;
	if (h->place_to && !h->cut_pending) {
		place_pads(i);
		fill = h->appl > h->hw_total ? h->appl - h->hw_total : 0;
		room = b->buffer_frames > fill ? b->buffer_frames - fill : 0;
	}
	uint64_t n = unread < room ? unread : room;
	if (placing && n > v.place_from - cr)
		n = v.place_from - cr;
	if (h->cut_pending || h->hold_active || h->place_to)
		n = 0;
	if (n) {
		uint64_t c = copy_core(i, cr, n);
		if (c && h->place_wait == PLACE_FIRST)
			h->place_wait = PLACE_FILLING;
		if (h->player_dry && c) {
			LOG("backend %d: the player writes again after %llu frames of its underrun", i, (unsigned long long)h->player_dry_frames);
			h->player_dry = 0;
			h->player_dry_frames = 0;
		}
		h->appl_core_end = h->appl;
		pub_core_pos(b, cr + c, h->appl_core_end);
		room -= c;
		fill += c;
		unread -= c;
		if (placing && cr + c == v.place_from) {
			place_apply(i, &v);
			fill = h->appl > h->hw_total ? h->appl - h->hw_total : 0;
			room = b->buffer_frames > fill ? b->buffer_frames - fill : 0;
		}
	}
	if (!h->hold_active && !h->place_to && (n || !unread))
		h->hold_placed = 0;
	/* everything committed is in the DMA: the promise key (a commit with no
	 * frames, a generation's, moves it too) */
	if (!unread && !h->cut_pending && !h->hold_active) {
		h->c_e_end = v.c_e;
		h->gen_end = v.c_gen;
	}
	(void)publish_pending;
	/* the core ring ran dry and the DMA would run out before two more ticks:
	 * pad (the carrier), unless this backend is playing out (route change) */
	/* the DMA must last until the next wake: a tick and its lateness */
	uint64_t low = low_frames ? low_frames : (2 * (uint64_t)tick_us * b->rate + 999999) / 1000000;
	uint64_t start_fill = start_frames ? start_frames : 2 * (uint64_t)b->period_frames;
	/* An underrun is the player's when it is running and its own ring is
	 * empty: then nothing is padded, the backend plays its silence fill as
	 * hardware does, and the plugin reports the xrun, as today. Otherwise the
	 * holder pads: the core is dead, hung or late with the player's frames
	 * waiting (the cover), or the player stopped writing on purpose (drain,
	 * close: the carrier kept after the close). */
	int starved = 0, live_core = 0, streaming = 0;
	for (int s2 = 0; s2 < YSE_MAX_STREAMS; s2++) {
		struct yse_stream *st2 = hs[s2].st;
		if (!st2 || !atomic_load(&S->streams[s2].used) || atomic_load(&S->streams[s2].backend) != (uint32_t)i)
			continue;
		if (atomic_load(&st2->owner) == YSE_OWNER_CORE) {
			live_core = 1;
			/* running, or frames written and not yet taken (a prefill or
			 * a drain the core is still passing on): the stream's own */
			/* paused: what is written is held for the resume, the
			 * carrier holds the output under a promise, as before a
			 * first write */
			uint32_t s2state = atomic_load(&st2->state);
			if (s2state == YSE_ST_RUNNING)
				h->resuming = 0;
			if (s2state == YSE_ST_RUNNING ||
			    (s2state != YSE_ST_PAUSED && atomic_load(&st2->wpos) != atomic_load(&st2->rpos)))
				streaming = 1;
		}
		/* a latch in progress (a cut and its fill) is the engine's, not an underrun */
		if (!h->hold_active && atomic_load(&st2->owner) == YSE_OWNER_CORE && atomic_load(&st2->state) == YSE_ST_RUNNING &&
		    atomic_load(&st2->wpos) == atomic_load(&st2->rpos) &&
		    atomic_load(&st2->latch_seq) == atomic_load(&st2->latch_done))
			starved = 1;
	}
	/* the player's underrun on a bitstream: pause bursts, never the silence
	 * fill's zeros, which receivers do not take as a stream (Kodi writes no
	 * keep-alive of its own on this device and stays running with nothing
	 * for up to its "keep audio device alive" time). The xrun is reported as
	 * before (the plugin), and the told delay is the player's to re-prepare */
	if (starved && b->iec)
		starved = 0;
	/* The view was read before the streams were looked at, and a route change
	 * write-closes the backend a stream leaves before it moves the stream
	 * (engine.rs switch_finish): a backend no core stream is on any more may
	 * be closed since the view. Padded as one whose player closed (the
	 * carrier), it would have pads behind the stream's last frames, or
	 * between them and the frames committed with the close: heard before the
	 * new backend's first frame, in no delay told before them. The flag read
	 * again after the streams were: a move seen implies its close is seen. */
	int closed = v.write_closed;
	if (!closed && !live_core) {
		struct cview v2;
		if (cview_read(b, &v2) == 0)
			closed = v2.write_closed;
	}
	if (h->place_wait == PLACE_FIRST && h->hw_total >= h->place_wait_at)
		h->place_wait = PLACE_NONE;
	/* (the core ahead of the DMA again, frames left in its ring: its pipeline is back) */
	if (h->place_wait == PLACE_FILLING && unread)
		h->place_wait = PLACE_NONE;
	if ((!unread || h->hold_active) && !closed && h->started && !h->cut_pending && !starved && h->place_wait != PLACE_FIRST) {
		int hold = holder_stream_of(i);
		/* the trigger is two ticks (the start ramp never pads); once padding,
		 * fill to two periods, so a late holder wakeup cannot run the DMA dry */
		/* covering for the core, or holding a carrier, latency is not at
		 * stake: the DMA stays at two periods, so a late holder wakeup cannot
		 * run it dry; padding a live stream's late core starts at two ticks */
		int covering = hold >= 0 || !live_core;
		uint64_t to = (fill < low || covering) ? start_fill : 0;
		/* a stream the core owns that plays: never a pad under it. Its
		 * frames are late (the core or its writer): the DMA plays what it
		 * holds and, run dry, the hardware's silence fill, which is counted
		 * and said as the defect it is (the forward above); the lead that
		 * keeps it from happening is the core's, sized from the lateness
		 * measured (engine.rs relead) */
		if (hold < 0)
			h->covering_said = 0;
		/* (a bitstream's pads are pause bursts, the stream's own "no data"
		 * a receiver keeps its lock on, never zeros in programme: kept) */
		if (!b->iec && live_core && hold < 0 && !h->hold_active && core_stream_running(i))
			to = 0;
		/* a placement's frames coming in, the core not ahead of the DMA yet: it commits them
		 * as it makes them, a holder tick's at a time, and this tick can find its ring empty
		 * between two of its commits, the DMA short of the start fill (a re-placement puts its
		 * first frame as early as the holder's next tick can reach). Padded up to the start
		 * fill there, the frames after the pads went that much later than placed, every frame
		 * of the copy off its instant (the rig: 169 to 322 frames, the re-placement placed
		 * again for it, and again). The DMA holds core frames past the next wake: nothing
		 * padded. Short of that, the core is late, a stall: the carrier as ever */
		if (h->place_wait == PLACE_FILLING) {
			if (fill >= low)
				to = 0;
			else
				h->place_wait = PLACE_NONE;
		}
		if ((live_core && !streaming && hold < 0 && !h->resuming) || h->hold_active) {
			/* a carrier under a core stream that is not running (between a
			 * prepare and the first write, a pause): the player's next frame
			 * goes at a promise, and the pads past it are cut when it
			 * arrives. The promise lies at least the pipeline target, a
			 * holder tick and the cut margin ahead, so the frame is in with
			 * the cut margin to spare: YSE_PROMISE_FRAMES of the tick the
			 * session says, the one the core keeps its promise by
			 * (yse_stream.promise_keep). */
			uint64_t c_low = start_fill + YSE_PROMISE_FRAMES(S->holder_tick_ns, b->rate);
			uint64_t buf = b->buffer_frames;
			if (c_low > buf - b->period_frames)
				c_low = buf - b->period_frames;
			to = fill < c_low ? c_low + b->period_frames : 0;
			if (to > buf)
				to = buf;
		}
		while (fill < to && room) {
			uint64_t p = pad_unit(i, to - fill);
			if (!p)
				break;
			if (hold >= 0) {
				/* carrying for a gone core: the player's frames go unplayed,
				 * the carrier in their place; a defect, said loudly (once per
				 * run of it, every frame counted) */
				if (!atomic_load(&S->cover_frames[i]) || !h->covering_said)
					LOG("DEFECT backend %d: the core is gone and the holder carries its stream: the player's frames taken unplayed under the carrier (%llu frames so far)",
					    i, (unsigned long long)atomic_load(&S->cover_frames[i]));
				h->covering_said = 1;
				atomic_fetch_add(&S->cover_frames[i], p);
				holder_take(hold, p);
			}
			fill += p;
			room = room > p ? room - p : 0;
		}
	}
	pub_core_pos(b, atomic_load(&b->core_r), h->appl_core_end);
	/* start once two periods are in, and only after the backend this one follows has played out.
	 * A backend write-closed before it started (the stream left it in its
	 * first ticks: a route change) starts with what it holds, so it plays
	 * that out and the one after it can start; else neither ever would. */
	if (!h->started && (fill >= start_fill || (v.write_closed && !unread && fill > 0))) {
		uint32_t p = b->prev_backend;
		int prev_busy = p < YSE_MAX_BACKENDS && p != (uint32_t)i && hb[p].pcm;
		if (!prev_busy) {
			/* the timeline says running from this instant before the DMA
			 * starts: a delay read between the start and this tick's publish
			 * would otherwise hold the position of a backend already playing */
			h->started = 1;
			h->t_stamp = now_raw();
			h->fit_n = 0;
			tl_holding = 1;
			for (int s = 0; s < YSE_MAX_STREAMS; s++)
				if (hs[s].st && atomic_load(&S->streams[s].used) && atomic_load(&S->streams[s].backend) == (uint32_t)i)
					publish(s);
			int64_t base = be_base(i);
			int started = snd_pcm_start(h->pcm) == 0;
			/* the trace after the start (`struct tl_line`) */
			tl_holding = 0;
			for (int k = 0; k < tl_held_n; k++)
				trace_tl(&tl_held[k]);
			tl_held_n = 0;
			if (trace)
				fprintf(trace, "start %d t %llu base %lld\n", i, (unsigned long long)h->t_stamp, (long long)base);
			if (started) {
				atomic_store(&b->hstate, YSE_BE_RUNNING);
				status_update(i);
				DBG("backend %d started at stream frame %lld", i, (long long)be_base(i));
			} else {
				h->started = 0;
				for (int s = 0; s < YSE_MAX_STREAMS; s++)
					if (hs[s].st && atomic_load(&S->streams[s].used) && atomic_load(&S->streams[s].backend) == (uint32_t)i)
						publish(s);
			}
		}
	}
	/* A stream continued on it (ASSIGN) while it played out what a stream
	 * before left, write-closed: it carries that stream, and is no backend
	 * played out (closed so, the stream would never play, its generation
	 * never acknowledged). Played out is a write-closed backend no stream is
	 * on: one a stream left, one whose stream went. */
	int carries = 0;
	for (int s = 0; s < YSE_MAX_STREAMS; s++)
		if (atomic_load(&S->streams[s].used) && atomic_load(&S->streams[s].backend) == (uint32_t)i)
			carries = 1;
	if (carries)
		h->assigned = 0;
	/* write-closed and played out (pointer at appl, then the FIFO time): close */
	if (v.write_closed && !carries && !h->assigned && !unread && h->hw_total >= h->appl) {
		uint64_t now = now_raw();
		if (!h->drain_t)
			h->drain_t = now;
		/* the pointer is an integer: at appl the position may still be a
		 * frame short of it; the FIFO and two more frames, so closing never
		 * cuts the last frame (a route change lost it, by the fake's clock) */
		if (now - h->drain_t >= ((uint64_t)b->fifo_frames + 2) * 1000000000ull / b->rate + fault_slow_playout_ns()) {
			if (trace)
				fprintf(trace, "played-out %d t %llu appl %llu hw %llu end %llu\n", i, (unsigned long long)now, (unsigned long long)h->appl,
					(unsigned long long)h->hw_total, (unsigned long long)h->appl_core_end);
			hb[i].close_state = YSE_BE_DRAINED;
			be_close(i);
			if (!atomic_load(&hb[i].closing))
				atomic_store(&b->hstate, YSE_BE_DRAINED);
			DBG("backend %d played out", i);
		}
	}
}

/* an OPEN the worker finished: in service, and the request answered */
static void be_open_poll(int i)
{
	if (atomic_load(&hb[i].opening) != 2)
		return;
	atomic_store(&hb[i].opening, 0);
	struct yse_backend *b = &S->be[i];
	int err = be_open_finish(i);
	atomic_store(&b->hstate, err ? YSE_BE_FAILED : YSE_BE_PREPARED);
	if (err)
		LOG("backend %d: request %u on %s: %s", i, YSE_BE_OPEN, b->pcm, snd_strerror(err));
	b->status = err;
	atomic_store_explicit(&b->ack_seq, hb[i].open_seq, memory_order_release);
}

static void be_request(int i)
{
	if (atomic_load(&hb[i].opening) || atomic_load(&hb[i].closing))
		return; /* one request at a time: the next waits for the open or the close */
	struct yse_backend *b = &S->be[i];
	uint32_t seq = atomic_load_explicit(&b->req_seq, memory_order_acquire);
	if (seq == hb[i].req_seen)
		return;
	if (b->req_op == YSE_BE_CLOSE && fault_close_gate(i))
		return;
	hb[i].req_seen = seq;
	int err = 0;
	switch (b->req_op) {
	case YSE_BE_OPEN:
		err = be_open_start(i);
		if (!err) {
			hb[i].open_seq = seq;
			return; /* answered when the worker is done (be_open_poll) */
		}
		atomic_store(&b->hstate, YSE_BE_FAILED);
		break;
	case YSE_BE_CLOSE:
		hb[i].close_state = YSE_BE_CLOSED;
		be_close(i);
		if (atomic_load(&hb[i].closing)) {
			hb[i].close_seq = seq;
			hb[i].close_ack = 1;
			return; /* answered when the closer is done (be_close_poll) */
		}
		atomic_store(&b->hstate, YSE_BE_CLOSED);
		break;
	case YSE_BE_PROBE:
		probe(b);
		break;
	case YSE_BE_SETPAD:
		hb[i].slot = b->slot_frames;
		hb[i].rep = b->pause_rep_frames;
		hb[i].padlen = b->pad_frames;
		hb[i].pad = (uint8_t *)S + b->pad_off;
		hb[i].pad_phase = 0;
		break;
	case YSE_BE_ASSIGN: {
		/* the new stream starts where everything committed so far ends: the last core
		 * frame, the pads written past it since (a carrier's, its stream gone or let go)
		 * cut where they have not played. Kept, they were taken for frames committed, and
		 * played before the new stream's first frame, which the core places by the DMA's
		 * end after the last core frame (an Off taken over late on the rig under load
		 * 12-07: 84 frames of pads, the player's content skipping as many) */
		if (hb[i].appl > hb[i].appl_core_end) {
			uint64_t before = hb[i].appl;
			cut_dma_to(i, hb[i].appl_core_end);
			if (before != hb[i].appl)
				DBG("backend %d: %llu pad frames past the last core frame cut at the assign (%lld past it left)", i,
				    (unsigned long long)(before - hb[i].appl), (long long)hb[i].appl - (long long)hb[i].appl_core_end);
		}
		struct cview v;
		cview_read(b, &v);
		uint64_t unread = v.core_w - atomic_load(&b->core_r);
		hb[i].base = -((int64_t)hb[i].appl + (int64_t)unread);
		hb[i].base_fixed = 1;
		hb[i].appl_core_end = hb[i].appl;
		hb[i].assigned = 1;
		hb[i].drain_t = 0; /* its play-out's, if it was write-closed: a later one starts anew */
		err = hb[i].pcm ? 0 : -EBADFD;
		break;
	}
	default:
		err = -EINVAL;
	}
	if (err)
		LOG("backend %d: request %u on %s: %s", i, b->req_op, b->pcm, snd_strerror(err));
	b->status = err;
	atomic_store_explicit(&b->ack_seq, seq, memory_order_release);
}

/* keeps the plugin's memfds so a core that attaches later gets them */
static int kept_memfd[YSE_MAX_STREAMS] = { -1, -1, -1, -1 };

/* ---- the mapper: stream mappings made and unmade off the tick ---------- */

/* Y4: the tick mmapped a plugin's stream memfd at each ATTACH and munmapped it at each drop,
 * under mmap_lock, which the open worker (snd_pcm_open), the housekeeper and the closer take
 * too at normal priority. A thread at normal priority does both now; the tick posts a job and
 * takes the result at a later wakeup (its ATTACHED answer then). Bounded queues under a mutex
 * with priority inheritance: the tick holds it only to copy a job in or out */
enum { MAP_MAKE = 1, MAP_UNMAKE = 2 };
struct mapjob {
	int kind;
	int c;
	uint32_t gen;
	int memfd, evfd;
	void *p;
	size_t len;
	int err;
};
#define MAPQ 16
static struct mapjob mq_in[MAPQ], mq_out[MAPQ];
static unsigned mq_in_h, mq_in_t, mq_out_h, mq_out_t;
static pthread_mutex_t mq_lock;
static pthread_cond_t mq_cv = PTHREAD_COND_INITIALIZER;

static void *mapper(void *arg)
{
	(void)arg;
	pthread_mutex_lock(&mq_lock);
	for (;;) {
		while (mq_in_h == mq_in_t)
			pthread_cond_wait(&mq_cv, &mq_lock);
		struct mapjob j = mq_in[mq_in_t++ % MAPQ];
		pthread_mutex_unlock(&mq_lock);
		if (j.kind == MAP_UNMAKE) {
			munmap(j.p, j.len);
			pthread_mutex_lock(&mq_lock);
			continue;
		}
		struct stat sb;
		j.p = NULL;
		j.err = 0;
		if (fstat(j.memfd, &sb) < 0 || (size_t)sb.st_size < sizeof(struct yse_stream)) {
			j.err = -EINVAL;
		} else {
			void *p = mmap(NULL, sb.st_size, PROT_READ | PROT_WRITE, MAP_SHARED, j.memfd, 0);
			if (p == MAP_FAILED) {
				j.err = -errno;
			} else {
				struct yse_stream *st = p;
				if (st->magic != YSE_STREAM_MAGIC || st->proto != YSE_PROTO || st->map_len != (uint64_t)sb.st_size ||
				    st->ring_off + (uint64_t)st->ring_frames * st->frame_bytes > st->map_len) {
					munmap(p, sb.st_size);
					j.err = -EPROTO;
				} else {
					/* every page faulted in now, not at the tick's first copy: read only (the
					 * plugin writes this memory, and a byte written back here could undo its
					 * store) */
					uint8_t sum = 0;
					for (size_t o = 0; o < (size_t)sb.st_size; o += 4096)
						sum ^= ((volatile uint8_t *)p)[o];
					(void)sum;
					j.p = p;
					j.len = sb.st_size;
				}
			}
		}
		pthread_mutex_lock(&mq_lock);
		/* MAPQ results at most are outstanding: one per job taken in */
		mq_out[mq_out_h++ % MAPQ] = j;
	}
	return NULL;
}

static void mapper_start(void)
{
	pthread_mutexattr_t ma;
	pthread_mutexattr_init(&ma);
	pthread_mutexattr_setprotocol(&ma, PTHREAD_PRIO_INHERIT);
	pthread_mutex_init(&mq_lock, &ma);
	pthread_mutexattr_destroy(&ma);
	pthread_t t;
	if (pthread_create(&t, NULL, mapper, NULL) == 0)
		pthread_detach(t);
}

/* a job to the mapper; -EAGAIN when its queue is full (in flight: MAPQ in all) */
static int mapper_post(const struct mapjob *j)
{
	pthread_mutex_lock(&mq_lock);
	if (mq_in_h - mq_in_t + (mq_out_h - mq_out_t) >= MAPQ) {
		pthread_mutex_unlock(&mq_lock);
		return -EAGAIN;
	}
	mq_in[mq_in_h++ % MAPQ] = *j;
	pthread_cond_signal(&mq_cv);
	pthread_mutex_unlock(&mq_lock);
	return 0;
}

/* a stream mapping unmade off the tick (at once here only if the mapper's queue is full) */
static void unmap_later(void *p, size_t len)
{
	struct mapjob j = { .kind = MAP_UNMAKE, .p = p, .len = len };
	if (mapper_post(&j) < 0)
		munmap(p, len);
}

static int stream_attach(int c, void *p, size_t len, int memfd, int evfd);

/* the mappings made since the last wakeup: each taken into a slot and its ATTACH answered,
 * or, its connection gone since, unmade */
static void mapped_poll(void)
{
	for (;;) {
		pthread_mutex_lock(&mq_lock);
		if (mq_out_h == mq_out_t) {
			pthread_mutex_unlock(&mq_lock);
			return;
		}
		struct mapjob j = mq_out[mq_out_t++ % MAPQ];
		pthread_mutex_unlock(&mq_lock);
		int c = j.c;
		if (conns[c].fd < 0 || conns[c].gen != j.gen) {
			if (j.p)
				unmap_later(j.p, j.len);
			close(j.memfd);
			close(j.evfd);
			continue;
		}
		struct yse_msg r = { .proto = YSE_PROTO };
		int s = j.err ? j.err : stream_attach(c, j.p, j.len, j.memfd, j.evfd);
		if (s < 0) {
			if (j.p)
				unmap_later(j.p, j.len);
			close(j.memfd);
			close(j.evfd);
			r.type = YSE_MSG_ERROR;
			r.a = s;
		} else {
			kept_memfd[s] = j.memfd;
			r.type = YSE_MSG_ATTACHED;
			r.a = s;
		}
		msg_send(conns[c].fd, &r, NULL, 0);
	}
}

/* ---- streams ---------------------------------------------------------- */

/* tests: YSE_HOLDER_FAULT=late-gone:MS, a stream's STREAM_GONE reaches the core MS after the
 * holder let the stream go (its slot no longer used): the core's tick that read its messages
 * just before the holder's drop, then served the stream and the backends after it, made as
 * long as a test needs. Sent from the tick once due */
static long fault_late_gone_ms(void)
{
	static long ms = -1;
	if (ms < 0) {
		const char *f = holder_fault;
		ms = f && !strncmp(f, "late-gone:", 10) ? atol(f + 10) : 0;
	}
	return ms;
}
static struct {
	uint64_t at;
	uint32_t id;
} late_gone[YSE_MAX_STREAMS];

static void late_gone_poll(void)
{
	for (int s = 0; s < YSE_MAX_STREAMS; s++)
		if (late_gone[s].at && now_raw() >= late_gone[s].at) {
			late_gone[s].at = 0;
			if (core_conn >= 0) {
				struct yse_msg m = { .type = YSE_MSG_STREAM_GONE, .proto = YSE_PROTO, .a = s, .b = late_gone[s].id };
				msg_send(conns[core_conn].fd, &m, NULL, 0);
				LOG("stream %d: fault: its STREAM_GONE sent %ld ms late", s, fault_late_gone_ms());
			}
		}
}

static void stream_drop(int s)
{
	struct hstream *x = &hs[s];
	if (!x->st)
		return;
	if (core_conn >= 0 && fault_late_gone_ms() > 0) {
		late_gone[s].at = now_raw() + (uint64_t)fault_late_gone_ms() * 1000000ull;
		late_gone[s].id = S->streams[s].id;
	} else if (core_conn >= 0) {
		struct yse_msg m = { .type = YSE_MSG_STREAM_GONE, .proto = YSE_PROTO, .a = s, .b = S->streams[s].id };
		msg_send(conns[core_conn].fd, &m, NULL, 0);
	}
	unmap_later(x->st, x->len);
	close(x->evfd);
	memset(x, 0, sizeof(*x));
	x->evfd = -1;
	atomic_store(&S->streams[s].closed, 1);
	atomic_store(&S->streams[s].used, 0);
}

/* a stream mapped by the mapper (checked there) taken into a slot, on the tick */
static int stream_attach(int c, void *p, size_t len, int memfd, int evfd)
{
	int s = -1;
	for (int k = 0; k < YSE_MAX_STREAMS; k++)
		if (!atomic_load(&S->streams[k].used) && !hs[k].st) {
			s = k;
			break;
		}
	if (s < 0)
		return -EBUSY;
	struct yse_stream *st = p;
	struct hstream *x = &hs[s];
	memset(x, 0, sizeof(*x));
	x->st = st;
	x->len = len;
	x->ring = (uint8_t *)p + st->ring_off;
	x->evfd = evfd;
	x->conn = c;
	atomic_store(&st->owner, YSE_OWNER_HOLDER); /* until the core claims it */
	S->streams[s].id = next_stream_id++;
	atomic_store(&S->streams[s].closed, 0);
	atomic_store(&S->streams[s].owner_req, 0);
	atomic_store(&S->streams[s].backend, ~0u);
	atomic_store(&S->streams[s].core_tl, 0);
	atomic_store(&S->streams[s].used, 1);
	conns[c].slot = s;
	DBG("stream %d (id %u) attached: %u Hz x %u, fmt %d, iec %u, codec %u, ring %u, period %u", s, S->streams[s].id,
	    st->rate, st->channels, st->format, st->iec, st->codec, st->ring_frames, st->period_frames);
	if (core_conn >= 0) {
		struct yse_msg m = { .type = YSE_MSG_STREAM, .proto = YSE_PROTO, .a = s, .b = S->streams[s].id };
		int fds[2] = { memfd, evfd };
		msg_send(conns[core_conn].fd, &m, fds, 2);
	}
	return s;
}


/* the holder owns stream s: generations and latches without the core */
static void holder_latches(int s)
{
	struct hstream *x = &hs[s];
	struct yse_stream *st = x->st;
	uint32_t ls = atomic_load_explicit(&st->latch_seq, memory_order_acquire);
	uint32_t done = atomic_load(&st->latch_done);
	uint32_t be = atomic_load(&S->streams[s].backend);
	while (done != ls) {
		uint32_t seq = done + 1;
		struct yse_latch *l = &st->latch[seq % YSE_LATCHES];
		if (l->kind != YSE_LATCH_GEN && atomic_load(&st->wpos) < l->wpos && l->gen == atomic_load(&st->gen))
			break; /* the boundary frame is not published yet */
		switch (l->kind) {
		case YSE_LATCH_GEN:
			atomic_store(&st->rpos, 0);
			x->c_e = 0;
			x->c_gen = l->gen;
			x->hide_shift = 0; /* the cut takes what the live re-lands moved */
			if (be < YSE_MAX_BACKENDS)
				holder_cut(be);
			break;
		case YSE_LATCH_FLUSH:
		case YSE_LATCH_DROP:
			if (atomic_load(&st->rpos) < l->wpos)
				atomic_store(&st->rpos, l->wpos);
			x->c_e = l->wpos;
			if (l->kind == YSE_LATCH_FLUSH)
				x->hide_shift = 0;
			if (be < YSE_MAX_BACKENDS)
				holder_cut(be);
			break;
		default:
			break;
		}
		/* the insertion stays pending (the plugin keeps counting it): the
		 * core applies it before the first audible sample when it takes the
		 * stream (back), so the landing is never lost and never doubled */
		done = seq;
		atomic_store(&st->latch_done, done);
	}
	if (be < YSE_MAX_BACKENDS)
		cview_write(&S->be[be], x->c_e, x->c_gen, x->latch_applied, x->hide_shift);
	uint32_t g = atomic_load(&st->gen);
	/* with a core attached the core acknowledges, once the stream is routed
	 * and its timeline published: the first delay after prepare is exact */
	if (core_conn < 0 && atomic_load(&st->ack_gen) != g && x->c_gen == g)
		atomic_store(&st->ack_gen, g);
}

/* the driver position (pointer units, before the FIFO) at t0, and the
 * frame period: a least-squares line through the recent samples, each read
 * as the middle of its frame; the stamp's own reading until there are enough */
static void driver_line(int i, double *x_at_stamp, double *ns_per_frame)
{
	struct hbe *h = &hb[i];
	double nominal = 1e9 / S->be[i].rate;
	*x_at_stamp = (double)h->hw_total + 0.5;
	*ns_per_frame = nominal;
	trace_fit = 0;
	if (!h->fit_n)
		return;
	double mt = 0, mx = 0;
	for (uint32_t k = 0; k < h->fit_n; k++) {
		mt += h->fit_t[k];
		mx += h->fit_x[k];
	}
	mt /= h->fit_n;
	mx /= h->fit_n;
	double t_now = (double)(int64_t)(h->t_stamp - h->fit_t_base);
	if (h->fit_n < 16) {
		/* too few for a slope: the samples' mean phase at the nominal rate */
		double x = mx + 0.5 + (t_now - mt) / nominal;
		if (x < (double)h->hw_total)
			x = (double)h->hw_total;
		if (x > (double)h->hw_total + 1.0)
			x = (double)h->hw_total + 1.0;
		*x_at_stamp = x;
		trace_fit = 1;
		return;
	}
	double stt = 0, stx = 0;
	for (uint32_t k = 0; k < h->fit_n; k++) {
		stt += (h->fit_t[k] - mt) * (h->fit_t[k] - mt);
		stx += (h->fit_t[k] - mt) * (h->fit_x[k] - mx);
	}
	if (stt <= 0)
		return;
	double slope = stx / stt; /* frames per ns */
	/* a stall or a jump in the window is no clock: keep the stamp's reading */
	if (slope <= 0 || fabs(slope * nominal - 1.0) > 1e-3)
		return;
	double x = mx + 0.5 + slope * (t_now - mt);
	/* the line may not leave the frame the pointer says it is in: held to
	 * its edge, which is nearer the truth than the frame's middle */
	if (x < (double)h->hw_total)
		x = (double)h->hw_total;
	if (x > (double)h->hw_total + 1.0)
		x = (double)h->hw_total + 1.0;
	*x_at_stamp = x;
	*ns_per_frame = 1.0 / slope;
	trace_fit = 2;
}

/* the timeline the plugin's delay reads (yse_shm.h) */
static void trace_tl(const struct tl_line *l)
{
	fprintf(trace, "tl %d t0 %llu x0 %lld run %d e %lld c_e %llu gen %u be %u base %lld appl %llu fit %d n %u hw %llu pub %llu d %d x_end %lld\n", l->s,
		(unsigned long long)l->t0, (long long)l->x0, l->running, (long long)l->e, (unsigned long long)l->c_e, l->gen, l->be,
		(long long)l->base, (unsigned long long)l->appl, l->fit, l->fit_n, (unsigned long long)l->hw, (unsigned long long)l->pub, l->d,
		(long long)l->x_end);
}

static void publish(int s)
{
	struct hstream *x = &hs[s];
	struct yse_stream *st = x->st;
	uint32_t be = atomic_load(&S->streams[s].backend);
	int running = 0, trace_d = -1;
	int64_t x0, e, e_client, x_end = INT64_MAX;
	uint64_t t0 = now_raw(), c_e;
	double npf = 1e9 / st->rate;
	uint32_t gen, applied;
	int64_t shift; /* proto 5: the live re-lands' shift, with the c_e it goes with */
	/* on the renderer route the core publishes the timeline, from the renderer's mapping.
	 * Asked (1): acknowledged (2) here, on the tick, between two publishes of this stream,
	 * so none of the holder's is in flight; the core publishes once it reads 2 (Y10) */
	uint32_t ct = atomic_load(&S->streams[s].core_tl);
	if (ct) {
		if (ct == 1)
			atomic_store(&S->streams[s].core_tl, 2);
		return;
	}
	if (be < YSE_MAX_BACKENDS) {
		/* a cut asked for and not yet done: the old timeline stands until it is,
		 * so no published e ever holds the tail a cut is about to drop */
		struct cview cv;
		if (hb[be].pcm && cview_read(&S->be[be], &cv) == 0 && (cv.cut_seq != hb[be].cut_seen || hb[be].cut_pending))
			return;
		/* the driver point: the oldest backend of the chain still playing */
		int d = be;
		unsigned seen = 1u << be;
		for (;;) {
			uint32_t p = S->be[d].prev_backend;
			if (p >= YSE_MAX_BACKENDS || (seen & (1u << p)) || !hb[p].pcm)
				break;
			seen |= 1u << p;
			d = p;
		}
		trace_d = d;
		struct hbe *h = &hb[d];
		if (h->pcm && h->started) {
			double xs, p;
			int running_cap = 0;
			driver_line(d, &xs, &p);
			xs -= fifo_frames_now(d);
			if (xs < 0)
				xs = 0;
			uint64_t t_at = h->t_stamp;
			/* silence fill a forward skipped between two streams (sil_to):
			 * no frame passes in it, the position holds at its end until
			 * the pointer's driver point gets there (a t0 ahead: the plugin
			 * runs X from it). Run through it, the told delay counted the
			 * fill in the FIFO as frames still to play before the next
			 * stream's first (up to the FIFO; a stream continued on a
			 * backend that had played out) */
			if (xs < (double)h->sil_to) {
				t_at += (uint64_t)(((double)h->sil_to - xs) * p);
				xs = (double)h->sil_to;
			}
			/* past the last committed frame the DMA plays silence fill: no
			 * committed frame passes, so the position holds (the
			 * delay grows by the gap) */
			if (xs >= (double)h->appl) {
				xs = (double)h->appl;
				running_cap = 1;
			}
			/* an integer x0 at a t0 moved back by the fraction */
			double fl = floor(xs);
			x0 = be_base(d) + (int64_t)fl;
			/* the plugin runs X on between two publishes: never past the
			 * last frame written to the backend playing. A route change's
			 * old backend plays out its last frames inside a tick: run on
			 * past them, X counted the silence fill after them as frames
			 * until the next publish held it (the told delay up to a tick
			 * of frames short in the gap, where nothing passes) */
			x_end = be_base(d) + (int64_t)h->appl;
			t0 = t_at - (uint64_t)((xs - fl) * p);
			npf = p;
			running = !running_cap;
		} else {
			x0 = be_base(d);
		}
		/* one read of the core's state for e and c_e together: a commit
		 * between two reads would move c_e without e */
		struct cview v;
		if (cview_read(&S->be[be], &v) < 0)
			return; /* the old timeline stands until a consistent view */
		uint64_t unread = v.core_w - atomic_load(&S->be[be].core_r);
		e = be_base(be) + (int64_t)hb[be].appl + (int64_t)unread;
		e_client = unread ? e : be_base(be) + (int64_t)hb[be].appl_core_end;
		/* a release's pads are the stream's lead, not a carrier after its last
		 * frame: what it writes next goes after them, as the told delay says
		 * (e counts them). Counted short of them, the plugin's xrun rule found
		 * nothing unplayed once they were in while the told delay still stood
		 * over a paced renderer's threshold: after a pause hold's cut (a seek)
		 * every write of the renderer's that came then was an underrun */
		if (!unread && hb[be].placed_end > hb[be].appl_core_end)
			e_client = be_base(be) + (int64_t)hb[be].placed_end;
		/* a release still placing: the pads still to go in come before the held frames */
		if (hb[be].place_to > hb[be].appl && !hb[be].hold_active) {
			e = be_base(be) + (int64_t)hb[be].place_to + (int64_t)unread;
			e_client = e;
		}
		/* soft-held: the pads playing now are cut at the release, and the
		 * held frames follow the lead from the driver point (yse_shm.h) */
		if (hb[be].hold_active && hb[be].started && d == (int)be) {
			e = x0 + (int64_t)llround(hold_lead_told((int)be)) + (int64_t)unread;
			e_client = e;
			/* the player's clock stands: so does the delay, between publishes
			 * too, and no promise counts the pads (yse_shm.h: running 2) */
			running = 2;
		}
		if (atomic_load(&st->owner) == YSE_OWNER_HOLDER) {
			c_e = x->c_e;
			gen = x->c_gen;
			applied = x->latch_applied;
			shift = x->hide_shift;
		} else {
			c_e = v.c_e;
			gen = v.c_gen;
			applied = v.latch_applied;
			shift = v.hide_shift;
			x->hide_shift = v.hide_shift;
		}
		x->tl_backend = 1;
	} else if (st->role == YSE_ROLE_RENDER && x->tl_backend && atomic_load(&st->owner) != YSE_OWNER_HOLDER) {
		/* The renderer's own output let go of its backend (its renderer
		 * gone: the core's let_render_out_go): what it committed plays out
		 * there on the line last published, and what it writes after is
		 * taken and never played (the core moves rpos to wpos). So that line
		 * stands, run on up to its last client frame (frames the core had
		 * committed and this holder not yet copied at that publish go in
		 * next, after the frames before them), its client frame the one after
		 * what was taken, in the generation the core acknowledged with every
		 * latch it took applied (core_takeover's rule for a stream with no
		 * backend). Published as from no backend, its generation was the one
		 * the holder last owned the stream in (the hand-over's): the plugin
		 * then took c_e for 0, told every frame written since the open (49664
		 * on the rig), and a drain never saw its end and waited out its bound
		 * (1042 ms) */
		const struct yse_timeline *o = &st->tl;
		running = o->running;
		x0 = o->x0;
		t0 = o->t0_ns;
		npf = (double)o->ns_per_frame_q32 / 4294967296.0;
		x_end = o->x_end > o->e_client ? o->x_end : o->e_client;
		e = o->e;
		e_client = o->e_client;
		c_e = atomic_load(&st->rpos);
		gen = atomic_load(&st->ack_gen);
		applied = atomic_load(&st->latch_done);
		shift = o->hide_shift;
	} else {
		/* no backend: the holder's virtual output clock */
		x->tl_backend = 0;
		uint64_t r = atomic_load(&st->rpos);
		x0 = (int64_t)r;
		e = (int64_t)r;
		e_client = e;
		c_e = r;
		gen = x->c_gen;
		applied = x->latch_applied;
		shift = x->hide_shift;
	}
	struct yse_timeline *tl = &st->tl;
	/* the latch first: its readers take tl_b (whole since the last publish:
	 * the release) while tl is written (yse_shm.h) */
	uint32_t l = atomic_load_explicit(&st->tl_latch, memory_order_relaxed);
	atomic_store_explicit(&st->tl_latch, l + 1, memory_order_release);
	atomic_thread_fence(memory_order_release);
	uint32_t q = atomic_load_explicit(&tl->seq, memory_order_relaxed);
	atomic_store_explicit(&tl->seq, q + 1, memory_order_relaxed);
	atomic_thread_fence(memory_order_release);
	tl->running = running;
	tl->gen = gen;
	tl->latch_applied = applied;
	tl->x0 = x0;
	tl->t0_ns = t0;
	tl->ns_per_frame_q32 = (uint64_t)(npf * 4294967296.0);
	tl->e = e;
	tl->c_e = c_e;
	tl->e_client = e_client;
	tl->x_end = x_end;
	tl->hide_shift = shift;
	/* (no repay: the holder's own timeline is its backend's) */
	tl->repay_from = 0;
	tl->repay_ppb = 0;
	tl->repay_left_q32 = 0;
	tl->pub_ns = now_raw();
	fault_slow_publish();
	atomic_store_explicit(&tl->seq, q + 2, memory_order_release);
	/* tl whole: the latch's readers take it while tl_b follows */
	atomic_store_explicit(&st->tl_latch, l + 2, memory_order_release);
	atomic_thread_fence(memory_order_release);
	struct yse_timeline *b = &st->tl_b;
	b->running = running;
	b->gen = gen;
	b->latch_applied = applied;
	b->x0 = x0;
	b->t0_ns = t0;
	b->ns_per_frame_q32 = tl->ns_per_frame_q32;
	b->e = e;
	b->c_e = c_e;
	b->e_client = e_client;
	b->x_end = x_end;
	b->hide_shift = shift;
	b->repay_from = 0;
	b->repay_ppb = 0;
	b->repay_left_q32 = 0;
	b->pub_ns = tl->pub_ns;
	if (be < YSE_MAX_BACKENDS && hb[be].dry_pub_from) {
		LOG("backend %d: stream %d's timeline published after its run dry at %llu raw (%.3f ms after it was counted)", be, s,
		    (unsigned long long)tl->pub_ns, (tl->pub_ns - hb[be].dry_pub_from) / 1e6);
		hb[be].dry_pub_from = 0;
	}
	if (trace) {
		int on = be < YSE_MAX_BACKENDS;
		struct tl_line l = { .s = s, .running = running, .fit = trace_fit, .d = trace_d, .gen = gen, .be = be,
				     .fit_n = on ? hb[be].fit_n : 0, .x0 = x0, .e = e, .base = on ? be_base(be) : 0, .x_end = tl->x_end,
				     .t0 = t0, .c_e = c_e, .appl = on ? hb[be].appl : 0, .hw = on ? hb[be].hw_total : 0, .pub = tl->pub_ns };
		if (tl_holding && tl_held_n < YSE_MAX_STREAMS)
			tl_held[tl_held_n++] = l;
		else
			trace_tl(&l);
	}
}

/* a stream with no backend while the holder owns it: frames pass at the
 * nominal rate, so the player keeps its pace */
static void virt_consume(int s)
{
	struct hstream *x = &hs[s];
	struct yse_stream *st = x->st;
	uint32_t state = atomic_load(&st->state);
	if (state != YSE_ST_RUNNING && state != YSE_ST_DRAINING) {
		x->virt_running = 0;
		return;
	}
	uint64_t now = now_raw();
	if (!x->virt_running) {
		x->virt_running = 1;
		x->virt_t0 = now;
		x->virt_r0 = atomic_load(&st->rpos);
	}
	if (now < x->virt_t0)
		return;
	/* in 128 bits: (now - t0) * rate wraps 64 bits after 26.7 h at 192 kHz (96 h at 48 kHz),
	 * the target then fell under rpos and the player's writes blocked (Y9) */
	uint64_t target = x->virt_r0 + (uint64_t)((unsigned __int128)(now - x->virt_t0) * st->rate / 1000000000ull);
	uint64_t w = atomic_load(&st->wpos), r = atomic_load(&st->rpos);
	if (target > w)
		target = w;
	if (target > r) {
		atomic_store(&st->rpos, target);
		x->c_e = target;
		notify(x);
	}
}

/* ---- the core --------------------------------------------------------- */

/* a killed core still runs until the kernel reaps it: its pidfd turns
 * readable then. The streams are taken only after that, or the core could
 * still write core_w, cseq or rpos after the holder took them. */
static int dying_pidfd = -1;
static uint64_t dying_since;
static int pending_hello = -1; /* a new core's hello, answered once the old one is gone */
static void core_hello(int c);
static void core_takeover(void);
static void tick(void);

/* kill: a core that hangs (no beat) or was replaced is killed; one whose
 * connection closed is exiting by itself (its SIGTERM: a stop, the trim
 * switch's restart) and is only waited for. Killed then, systemd logged a
 * stop as "Main process exited, code=killed, status=9/KILL, Failed with
 * result 'signal'" within 2 ms of the core's own "exit (SIGTERM)". */
static void core_gone_how(const char *why, int kill)
{
	if (core_conn < 0)
		return;
	LOG("core gone (%s): the holder takes its streams once it has exited", why);
	close(conns[core_conn].fd);
	conns[core_conn].fd = -1;
	core_conn = -1;
	atomic_store(&S->core_attached, 0);
	if (core_pidfd >= 0) {
		if (kill)
			syscall(SYS_pidfd_send_signal, core_pidfd, SIGKILL, NULL, 0);
		dying_pidfd = core_pidfd;
		dying_since = now_raw();
		core_pidfd = -1;
		return;
	}
	/* no pidfd (an old kernel): the socket's end is all there is to go by */
	core_takeover();
}

static void core_gone(const char *why)
{
	core_gone_how(why, 1);
}

/* once a second the holder says it still waits (a core in an
 * uninterruptible sleep cannot be reaped until it leaves it) */
static void core_reap_poll(void)
{
	if (dying_pidfd < 0)
		return;
	struct pollfd p = { dying_pidfd, POLLIN, 0 };
	if (poll(&p, 1, 0) <= 0) {
		uint64_t w = now_raw() - dying_since;
		if (w > 1000000000ull && (w / 1000000) % 1000 < (uint64_t)tick_us / 1000 + 1)
			LOG("the killed core has not exited after %.1f s: its streams stay padded", w / 1e9);
		return;
	}
	close(dying_pidfd);
	dying_pidfd = -1;
	DBG("the killed core exited after %.3f ms", (now_raw() - dying_since) / 1e6);
	core_takeover();
	if (pending_hello >= 0) {
		int c = pending_hello;
		pending_hello = -1;
		if (conns[c].fd >= 0)
			core_hello(c);
	}
}

static void core_takeover(void)
{
	/* a soft hold is the core's: without it the held frames play (the
	 * holder's cover plays what the core left) */
	for (int i = 0; i < YSE_MAX_BACKENDS; i++)
		if (hb[i].hold_active) {
			LOG("backend %d: the core is gone soft-held: the held frames play", i);
			hb[i].hold_active = 0;
			hb[i].hold_placed = 0;
			hb[i].resuming = 0;
		}
	/* a stream the core published for (the renderer route) is the holder's to publish again */
	for (int s = 0; s < YSE_MAX_STREAMS; s++)
		atomic_store(&S->streams[s].core_tl, 0);
	for (int s = 0; s < YSE_MAX_STREAMS; s++) {
		struct hstream *x = &hs[s];
		if (!x->st || atomic_load(&x->st->owner) == YSE_OWNER_HOLDER)
			continue;
		uint32_t be = atomic_load(&S->streams[s].backend);
		struct cview v = { 0 };
		if (be < YSE_MAX_BACKENDS)
			cview_read(&S->be[be], &v);
		/* frames the core took but never committed are gone: c_e moves to rpos */
		x->c_e = atomic_load(&x->st->rpos);
		x->c_gen = be < YSE_MAX_BACKENDS ? v.c_gen : atomic_load(&x->st->ack_gen);
		x->latch_applied = be < YSE_MAX_BACKENDS ? v.latch_applied : atomic_load(&x->st->latch_done);
		/* the shift the core last committed (on the renderer route, the one it published) */
		x->hide_shift = be < YSE_MAX_BACKENDS ? v.hide_shift : x->st->tl.hide_shift;
		atomic_store(&x->st->owner, YSE_OWNER_HOLDER);
		atomic_store(&S->streams[s].owner_req, 0);
		atomic_fetch_add(&S->takeovers, 1);
		if (be < YSE_MAX_BACKENDS)
			cview_write(&S->be[be], x->c_e, x->c_gen, x->latch_applied, x->hide_shift);
	}
}

static void core_hello(int c)
{
	if (core_conn >= 0 && core_conn != c)
		core_gone("replaced");
	if (dying_pidfd >= 0) {
		pending_hello = c; /* answered once the old core has exited */
		return;
	}
	struct ucred cr;
	socklen_t l = sizeof(cr);
	core_conn = c;
	conns[c].is_core = 1;
	if (getsockopt(conns[c].fd, SOL_SOCKET, SO_PEERCRED, &cr, &l) == 0) {
		atomic_store(&S->core_pid, cr.pid);
		core_pidfd = syscall(SYS_pidfd_open, cr.pid, 0);
	}
	atomic_store(&S->core_beat_ns, now_raw());
	atomic_store(&S->core_attached, 1);
	struct yse_msg m = { .type = YSE_MSG_SESSION, .proto = YSE_PROTO };
	msg_send(conns[c].fd, &m, &S_fd, 1);
	for (int s = 0; s < YSE_MAX_STREAMS; s++)
		if (hs[s].st && kept_memfd[s] >= 0) {
			struct yse_msg sm = { .type = YSE_MSG_STREAM, .proto = YSE_PROTO, .a = s, .b = S->streams[s].id };
			int fds[2] = { kept_memfd[s], hs[s].evfd };
			msg_send(conns[c].fd, &sm, fds, 2);
		}
	LOG("core attached (pid %d)", (int)atomic_load(&S->core_pid));
}

/* the longest the core may be silent: half the time a player's ring takes
 * to fill once nobody takes from it */
static uint64_t hang_ns(void)
{
	uint64_t best = 0;
	for (int s = 0; s < YSE_MAX_STREAMS; s++) {
		struct yse_stream *st = hs[s].st;
		if (!st || st->ring_frames <= st->period_frames)
			continue;
		uint64_t ns = (uint64_t)(st->ring_frames - st->period_frames) * 1000000000ull / st->rate / 2;
		if (!best || ns < best)
			best = ns;
	}
	return best ? best : 1000000000ull;
}

/* ---- the loop --------------------------------------------------------- */

static void conn_close(int c)
{
	if (conns[c].fd < 0)
		return;
	if (c == core_conn) {
		core_gone_how("disconnected", 0);
		return;
	}
	if (c == pending_hello)
		pending_hello = -1;
	int s = conns[c].slot;
	if (s >= 0) {
		stream_drop(s);
		if (kept_memfd[s] >= 0)
			close(kept_memfd[s]);
		kept_memfd[s] = -1;
	}
	close(conns[c].fd);
	conns[c].fd = -1;
	conns[c].slot = -1;
}

static void conn_msg(int c)
{
	struct yse_msg m;
	int fds[2], nfds;
	ssize_t n = msg_recv(conns[c].fd, &m, fds, &nfds);
	if (n == 0 || (n < 0 && errno != EAGAIN)) {
		conn_close(c);
		return;
	}
	if (n < 0)
		return;
	if (n != (ssize_t)sizeof(m) || m.proto != YSE_PROTO) {
		for (int k = 0; k < nfds; k++)
			close(fds[k]);
		struct yse_msg e = { .type = YSE_MSG_ERROR, .proto = YSE_PROTO, .a = -EPROTO };
		msg_send(conns[c].fd, &e, NULL, 0);
		return;
	}
	switch (m.type) {
	case YSE_MSG_HELLO: {
		struct yse_msg r = { .type = S->caps.valid ? YSE_MSG_CAPS : YSE_MSG_NOTREADY, .proto = YSE_PROTO };
		r.caps = S->caps;
		msg_send(conns[c].fd, &r, NULL, 0);
		break;
	}
	case YSE_MSG_ATTACH: {
		struct yse_msg r = { .proto = YSE_PROTO };
		if (nfds != 2) {
			for (int k = 0; k < nfds; k++)
				close(fds[k]);
			r.type = YSE_MSG_ERROR;
			r.a = -EINVAL;
			msg_send(conns[c].fd, &r, NULL, 0);
			break;
		}
		if (conns[c].slot >= 0) { /* a new hw_params replaces the old stream */
			int old = conns[c].slot;
			stream_drop(old);
			if (kept_memfd[old] >= 0)
				close(kept_memfd[old]);
			kept_memfd[old] = -1;
			conns[c].slot = -1;
		}
		/* mapped off the tick (the mapper), taken and answered at a later wakeup (mapped_poll) */
		struct mapjob j = { .kind = MAP_MAKE, .c = c, .gen = conns[c].gen, .memfd = fds[0], .evfd = fds[1] };
		if (mapper_post(&j) < 0) {
			close(fds[0]);
			close(fds[1]);
			r.type = YSE_MSG_ERROR;
			r.a = -EAGAIN;
			msg_send(conns[c].fd, &r, NULL, 0);
		}
		break;
	}
	case YSE_MSG_CORE_HELLO:
		core_hello(c);
		break;
	case YSE_MSG_KICK:
		/* a soft hold's start or release: in this wakeup, not a tick later
		 * (the release lands at the clock's restart plus the lead it was
		 * told with only if it is done within that lead) */
		if (c == core_conn)
			tick();
		break;
	default:
		for (int k = 0; k < nfds; k++)
			close(fds[k]);
	}
}

/* when the core's silence starts to count: never before the holder's own
 * tick after a stall of its own. A holder that did not run for longer than
 * the core may be silent (stopped, starved) could not have read a beat in
 * that time either; a core stopped with it is not hung. It gets the whole
 * bound again from the holder's first tick back; one that is hung is then
 * found that bound later. */
static uint64_t last_tick_ns, silence_from_ns;

/* what a tick spent where, for one that runs long (said with "a tick ran"):
 * the reap, each backend's request handling, the streams' hand-overs, each
 * backend's service, the publishes */
static uint64_t tick_ph[2 + 2 * YSE_MAX_BACKENDS + 1];
/* tests: YSE_HOLDER_FAULT=late-publish-after-dry:MS, the holder stalled MS in the tick that
 * counted a run dry, after its backends' service and before its publishes: the timeline that
 * holds the run dry published that much later (the rig loaded, 12-06: a delay told 1.6 ms after
 * the run dry's end still without it). Not a publish held with the DMA fed: the core reads a
 * timeline not published again past its last frame as the output running dry (dry_showing), and
 * took a 60 ms hold for a run dry of 2800 frames that never was. Once */
static void fault_late_publish_after_dry(void)
{
	static long ms = -1;
	if (ms < 0) {
		const char *f = holder_fault;
		ms = f && !strncmp(f, "late-publish-after-dry:", 23) ? atol(f + 23) : 0;
	}
	if (ms <= 0)
		return;
	/* once: the run dry the stall makes is not stalled after again */
	static int done;
	for (int i = 0; i < YSE_MAX_BACKENDS && !done; i++)
		if (hb[i].dry_pub_from) {
			done = 1;
			LOG("backend %d: fault: the holder stalled %ld ms after its run dry, before its publishes", i, ms);
			struct timespec ts = { ms / 1000, (ms % 1000) * 1000000L };
			nanosleep(&ts, NULL);
		}
}

/* a stream the core owns played on a started backend at the last tick */
static int playing_last;
static uint32_t late_play_reset_seen;

static void tick(void)
{
	uint64_t now = now_raw(), ph0 = now;
	if (last_tick_ns && now > last_tick_ns && now - last_tick_ns > hang_ns()) {
		LOG("the holder itself did not run for %.1f ms: the core's silence counts from now",
		    (now - last_tick_ns) / 1e6);
		silence_from_ns = now;
	}
	last_tick_ns = now;
	core_reap_poll();
	late_gone_poll();
	{
		uint64_t t = now_raw();
		tick_ph[0] = t - ph0;
		ph0 = t;
	}
	if (core_conn >= 0) {
		uint64_t beat = atomic_load(&S->core_beat_ns);
		if (beat < silence_from_ns)
			beat = silence_from_ns;
		if (now > beat && now - beat > hang_ns())
			core_gone("no beat");
	}
	for (int i = 0; i < YSE_MAX_BACKENDS; i++) {
		be_close_poll(i);
		be_open_poll(i);
		be_request(i);
		uint64_t t = now_raw();
		tick_ph[1 + i] = t - ph0;
		ph0 = t;
	}
	for (int s = 0; s < YSE_MAX_STREAMS; s++) {
		struct hstream *x = &hs[s];
		if (!x->st)
			continue;
		uint32_t owner = atomic_load(&x->st->owner);
		if (owner == YSE_OWNER_HOLDER && core_conn >= 0 && atomic_load(&S->streams[s].owner_req)) {
			uint32_t be = atomic_load(&S->streams[s].backend);
			if (be < YSE_MAX_BACKENDS)
				cview_write(&S->be[be], x->c_e, x->c_gen, x->latch_applied, x->hide_shift);
			atomic_store(&S->streams[s].owner_req, 0);
			atomic_store(&x->st->owner, YSE_OWNER_CORE);
			x->virt_running = 0;
			DBG("stream %d handed to the core at rpos %llu, c_e %llu", s, (unsigned long long)atomic_load(&x->st->rpos),
			    (unsigned long long)x->c_e);
			continue;
		}
		if (owner == YSE_OWNER_HOLDER) {
			holder_latches(s);
			/* routeless and no core to route it: frames pass at the nominal rate */
			if (core_conn < 0 && atomic_load(&S->streams[s].backend) >= YSE_MAX_BACKENDS)
				virt_consume(s);
		}
	}
	{
		uint64_t t = now_raw();
		tick_ph[1 + YSE_MAX_BACKENDS] = t - ph0;
		ph0 = t;
	}
	for (int i = 0; i < YSE_MAX_BACKENDS; i++) {
		be_service(i);
		uint64_t t = now_raw();
		tick_ph[2 + YSE_MAX_BACKENDS + i] = t - ph0;
		ph0 = t;
	}
	fault_late_publish_after_dry();
	for (int s = 0; s < YSE_MAX_STREAMS; s++)
		if (hs[s].st)
			publish(s);
	tick_ph[2 + 2 * YSE_MAX_BACKENDS] = now_raw() - ph0;
	playing_last = 0;
	for (int i = 0; i < YSE_MAX_BACKENDS; i++)
		if (hb[i].pcm && hb[i].started && core_stream_running(i))
			playing_last = 1;
}

#ifndef MCL_ONFAULT
#define MCL_ONFAULT 4
#endif

/* Every page locked as it is touched, now and in later mappings (Y4): the tick's text, data
 * and rings are never evicted and faulted back in from storage under the box's memory
 * pressure. On fault: the memory locked is what is touched (the resident set), never whole
 * thread stacks or reserved arenas. Without CAP_IPC_LOCK and under RLIMIT_MEMLOCK (a user's
 * rig) it fails, said once, and nothing changes (MCL_FUTURE is then not set, so no later
 * mapping can fail on the limit) */
static void lock_memory(void)
{
	if (mlockall(MCL_CURRENT | MCL_FUTURE | MCL_ONFAULT) < 0)
		LOG("memory not locked (mlockall: %s): its pages can be evicted", strerror(errno));
	else
		LOG("memory locked as it is touched (mlockall on fault)");
}

static void set_rt(int cpu)
{
	cpu_set_t set;
	CPU_ZERO(&set);
	CPU_SET(cpu, &set);
	if (sched_setaffinity(0, sizeof(set), &set) < 0)
		LOG("affinity cpu %d: %s", cpu, strerror(errno));
	struct sched_param sp = { .sched_priority = 10 };
	if (sched_setscheduler(0, SCHED_FIFO, &sp) < 0)
		LOG("SCHED_FIFO: %s", strerror(errno));
}

static volatile sig_atomic_t quit;
static void on_term(int sig)
{
	(void)sig;
	quit = 1;
}

/* the test rig makes this process real-time from outside once it is spawned
 * and says so with a file (YSE_RIG_GO): nothing starts before, at normal
 * priority, where a loaded machine starves it. Unset on the box */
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
	holder_fault = getenv("YSE_HOLDER_FAULT");
	holder_uevent = getenv("YSE_HOLDER_UEVENT");
	rig_go();
	const char *sock = YSE_HOLDER_SOCK_DEFAULT;
	int rt_cpu = -1;
	for (int i = 1; i < argc; i++) {
		if (!strcmp(argv[i], "--sock") && i + 1 < argc)
			sock = argv[++i];
		else if (!strcmp(argv[i], "--tick-us") && i + 1 < argc)
			tick_us = atol(argv[++i]);
		else if (!strcmp(argv[i], "--rt-cpu") && i + 1 < argc)
			rt_cpu = atoi(argv[++i]);
		else if (!strcmp(argv[i], "--verbose"))
			verbose = 1;
		else if (!strcmp(argv[i], "--log-file") && i + 1 < argc)
			log_path = argv[++i];
		else if (!strcmp(argv[i], "--log-max-bytes") && i + 1 < argc)
			log_max = strtoull(argv[++i], NULL, 10);
		else {
			fprintf(stderr, "usage: yse-holder [--sock @name] [--tick-us N] [--rt-cpu N] [--log-file PATH] [--log-max-bytes N] [--verbose]\n");
			return 2;
		}
	}
	signal(SIGPIPE, SIG_IGN);
	signal(SIGTERM, on_term);
	signal(SIGUSR2, on_usr2);
	signal(SIGINT, on_term);
	setvbuf(stderr, NULL, _IOLBF, 0);
	log_start(); /* first: the writer runs at normal priority, as created here */
	atexit(log_stop); /* an exit from main's error paths writes what is queued */
	for (int c = 0; c < MAX_CONN; c++) {
		conns[c].fd = -1;
		conns[c].slot = -1;
	}
	for (int s = 0; s < YSE_MAX_STREAMS; s++)
		hs[s].evfd = -1;
	if (getenv("YSE_HOLDER_TRACE")) {
		/* tests only. Written by the tick: a buffer bigger than a run's trace
		 * (10 MB over the 100 s gate run), so the tick never writes it out
		 * itself (a write can block, see the log); written at exit. Its pages
		 * touched here, before the first tick: a page the tick touched first
		 * was faulted in by that line's fprintf (5 to 166 us). Resident from
		 * here, and locked once the memory is (`lock_memory`, after this),
		 * with no limit of their own to fail on (no mlock of the buffer).
		 * Nothing of it is written while a backend starts (`struct tl_line`) */
		trace = fopen(getenv("YSE_HOLDER_TRACE"), "w");
		char *tb = trace ? malloc(64u << 20) : NULL; /* glibc ignores a size without a buffer */
		if (tb) {
			memset(tb, 0, 64u << 20);
			setvbuf(trace, tb, _IOFBF, 64u << 20);
		}
		/* (the held lines' pages touched now, not at the first start) */
		for (int k = 0; k < YSE_MAX_STREAMS; k++)
			tl_held[k].s = -1;
	}
	session_create();
	for (int i = 0; i < YSE_MAX_BACKENDS; i++)
		atomic_store(&fs[i].card, -1);
	/* the cards and the FIFO readings, at normal priority and on every CPU:
	 * created before the tick takes SCHED_FIFO and its CPU */
	closer_lock_init();
	mapper_start();
	openers_start();
	pthread_t sampler;
	if (pthread_create(&sampler, NULL, housekeeper, NULL) != 0 || pthread_create(&closer_thr, NULL, closer, NULL) != 0) {
		LOG("housekeeping threads: %s", strerror(errno));
		return 1;
	}
	int ls = listen_on(sock);
	/* The tick is re-armed each time at the nominal instant plus a random
	 * offset of up to one frame at the lowest rate (32 kHz: 31.25 us). A
	 * tick commensurate with the frame period (1 ms is 48 frames at 48 kHz)
	 * reads the pointer at the same phase inside a frame every time, and the
	 * driver line then cannot place the position inside its frame: measured
	 * as a +-0.5 frame sawtooth against the fake backend's clock. */
	int tfd = timerfd_create(CLOCK_MONOTONIC, TFD_CLOEXEC | TFD_NONBLOCK);
	struct timespec base;
	clock_gettime(CLOCK_MONOTONIC, &base);
	uint64_t t_base = (uint64_t)base.tv_sec * 1000000000ull + base.tv_nsec, n_tick = 0, rng = t_base | 1;
	struct itimerspec its = { { 0, 0 }, { 0, 0 } };
#define REARM()                                                                              \
	do {                                                                                   \
		rng ^= rng << 13;                                                              \
		rng ^= rng >> 7;                                                               \
		rng ^= rng << 17;                                                              \
		uint64_t at = t_base + ++n_tick * (uint64_t)tick_us * 1000 + rng % 31250;      \
		its.it_value.tv_sec = at / 1000000000ull;                                      \
		its.it_value.tv_nsec = at % 1000000000ull;                                     \
		timerfd_settime(tfd, TFD_TIMER_ABSTIME, &its, NULL);                           \
	} while (0)
	REARM();
	lock_memory();
	if (rt_cpu >= 0)
		set_rt(rt_cpu);
	LOG("listening on %s, tick %ld us", sock, tick_us);
	while (!quit) {
		mapped_poll();
		struct pollfd pf[2 + MAX_CONN];
		int map[2 + MAX_CONN], n = 0;
		pf[n] = (struct pollfd){ tfd, POLLIN, 0 };
		map[n++] = -2;
		pf[n] = (struct pollfd){ ls, POLLIN, 0 };
		map[n++] = -1;
		for (int c = 0; c < MAX_CONN; c++)
			if (conns[c].fd >= 0) {
				pf[n] = (struct pollfd){ conns[c].fd, POLLIN, 0 };
				map[n++] = c;
			}
		if (poll(pf, n, 100) < 0 && errno != EINTR)
			break;
		for (int k = 0; k < n; k++) {
			if (!pf[k].revents)
				continue;
			if (map[k] == -2) {
				uint64_t exp;
				if (read(tfd, &exp, sizeof(exp)) > 0) {
					struct timespec w;
					clock_gettime(CLOCK_MONOTONIC, &w);
					uint64_t armed = (uint64_t)its.it_value.tv_sec * 1000000000ull + its.it_value.tv_nsec;
					uint64_t wn = (uint64_t)w.tv_sec * 1000000000ull + w.tv_nsec;
					/* as the DMA sees it: how much longer than a tick since the
					 * last tick started (a tick preempted midway, then a
					 * schedule that skips ahead, shows here, not against armed) */
					uint64_t late = wn > armed ? wn - armed : 0;
					if (last_wake_ns && wn - last_wake_ns > (uint64_t)tick_us * 1000 + late)
						late = wn - last_wake_ns - (uint64_t)tick_us * 1000;
					/* counted only between two ticks both run real-time: the
					 * box sets it before the first tick; in the rig rtkit sets
					 * it from outside, after the loop started at normal
					 * priority, and the wait for it read as one tick 123 ms
					 * late (with 4.98 ms the most between two ticks) */
					if (!rt_since) {
						int pol = sched_getscheduler(0) & ~SCHED_RESET_ON_FORK;
						if (pol == SCHED_FIFO || pol == SCHED_RR) {
							rt_since = wn;
							LOG("real-time from tick %llu: its lateness counted from the next",
							    (unsigned long long)n_tick);
						}
					} else {
						late_n++;
						if (S) {
							lat_add(&S->holder_late, late);
							/* the lead's measure: only while a stream plays */
							uint32_t rs = atomic_load(&S->late_play_reset);
							if (rs != late_play_reset_seen) {
								late_play_reset_seen = rs;
								atomic_store(&S->holder_late_play_ns, 0);
							}
							if (playing_last && late > atomic_load(&S->holder_late_play_ns))
								atomic_store(&S->holder_late_play_ns, late);
						}
						if (late > late_max_ns)
							late_max_ns = late;
						if (late > 1000000)
							late_over_1ms++;
						if (last_wake_ns && wn - last_wake_ns > gap_max_ns) {
							gap_max_ns = wn - last_wake_ns;
							gap_max_at = wn;
						}
					}
					last_wake_ns = wn;
					tick();
					struct timespec now;
					clock_gettime(CLOCK_MONOTONIC, &now);
					uint64_t nn = (uint64_t)now.tv_sec * 1000000000ull + now.tv_nsec;
					if (S && rt_since)
						lat_add(&S->holder_run, nn - wn);
					if (nn - wn > run_max_ns)
						run_max_ns = nn - wn;
					if (nn - wn > 3000000)
						LOG("a tick ran %.3f ms: reap %.3f, requests %.3f %.3f %.3f %.3f, streams %.3f, service %.3f %.3f %.3f %.3f, publish %.3f ms (backends 0-3)",
						    (nn - wn) / 1e6, tick_ph[0] / 1e6, tick_ph[1] / 1e6, tick_ph[2] / 1e6, tick_ph[3] / 1e6, tick_ph[4] / 1e6,
						    tick_ph[5] / 1e6, tick_ph[6] / 1e6, tick_ph[7] / 1e6, tick_ph[8] / 1e6, tick_ph[9] / 1e6, tick_ph[10] / 1e6);
					if (nn > t_base + (n_tick + 1) * (uint64_t)tick_us * 1000) /* late: do not catch up in a burst */
						n_tick = (nn - t_base) / ((uint64_t)tick_us * 1000);
					REARM();
				}
			} else if (map[k] == -1) {
				int fd = accept4(ls, NULL, NULL, SOCK_CLOEXEC | SOCK_NONBLOCK);
				if (fd < 0)
					continue;
				int c = 0;
				while (c < MAX_CONN && conns[c].fd >= 0)
					c++;
				if (c == MAX_CONN) {
					close(fd);
					continue;
				}
				conns[c].fd = fd;
				conns[c].is_core = 0;
				conns[c].slot = -1;
				conns[c].gen++;
			} else if (pf[k].revents & POLLIN) {
				conn_msg(map[k]);
			} else if (pf[k].revents & (POLLHUP | POLLERR)) {
				conn_close(map[k]);
			}
		}
	}
	atomic_store(&fifo_quit, 1);
	pthread_join(sampler, NULL);
	for (int i = 0; i < YSE_MAX_BACKENDS; i++)
		be_close_now(i);
	pthread_mutex_lock(&closer_lock);
	closer_quit = 1;
	pthread_cond_signal(&closer_cond);
	pthread_mutex_unlock(&closer_lock);
	pthread_join(closer_thr, NULL);
	LOG("tick gaps: max %.3f ms between two ticks (%.3f s after it ran real-time), a tick ran at most %.3f ms",
	    gap_max_ns / 1e6, gap_max_at ? (gap_max_at - rt_since) / 1e9 : 0.0, run_max_ns / 1e6);
	LOG("tick lateness: max %.3f ms over %llu ticks, %llu over 1 ms", late_max_ns / 1e6, (unsigned long long)late_n,
	    (unsigned long long)late_over_1ms);
	{
		struct rusage ru;
		if (getrusage(RUSAGE_SELF, &ru) == 0)
			LOG("page faults: %ld major, %ld minor; context switches %ld voluntary, %ld involuntary", ru.ru_majflt,
			    ru.ru_minflt, ru.ru_nvcsw, ru.ru_nivcsw);
	}
	LOG("exit");
	log_stop();
	return 0;
}
