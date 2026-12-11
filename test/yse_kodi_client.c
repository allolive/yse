// SPDX-License-Identifier: GPL-2.0-or-later
/* yse-kodi-client: a test player that drives an ALSA PCM the way Kodi's
 * CAESinkALSA does (Initialize/InitializeHW/InitializeSW, AddPackets,
 * GetDelay, Drain, Deinitialize), and writes the player page the way Kodi's
 * AML writer will (flush and generation marks, the picture/clock samples).
 * It never calls snd_pcm_pause: Kodi does not.
 *
 *   yse-kodi-client --device NAME --mode pcm|ac3|eac3|mat|dts|dtshd
 *       [--rate R] [--channels C] [--format s16|s32] [--seconds S]
 *       [--log FILE] [--page FILE] [--delta-ms D] [--aim-ms A] [--mode-id M]
 *       [--pulldown-ms P] (δ alternates D and D + P publish by publish: 3:2)
 *       [--settle-after S] [--seg N] [--script "t:action,..."]
 *   actions: flush, drop (drop + prepare, Kodi's HandleError path),
 *            pausez:MS (zeros, Kodi's pause without IEC bursts),
 *            pauseb:MS (Kodi's IEC pause bursts), gap:MS (write nothing),
 *            gen (a page generation without a flush), drain (drain + prepare),
 *            filmchange:MS (Kodi's next film on a sink kept open: MS with
 *            nothing written, the write's -EPIPE and recovery writing
 *            nothing, then the clock start's page generation),
 *            hold:MS (snd_pcm_pause(1), MS, snd_pcm_pause(0): what the
 *            player wrote stays; Kodi's pause on a sink that can hold),
 *            holddrop:MS (paused MS, then a drop + prepare: a seek while held),
 *            holdclose:MS (paused MS, then the PCM closed and the client ends:
 *            Kodi's stop or device change while held),
 *            spot:MS (a seek under the timed start: the clock stopped, drop +
 *            prepare and the flush mark, MS with nothing written, the SPOT
 *            request and its answer, --spot-kodi-ms, then new content;
 *            --spot-offset-ms: the first frame that long after the clock's start)
 *   the clock stopped before the pause reaches the device (Kodi: the page's
 *   SetSpeed publish, then --late-ms of writes before snd_pcm_pause):
 *            stop:MS (paused MS, then the clock's restart and, --resume-gap-ms
 *            later, snd_pcm_pause(0)), stopdrop:MS (paused, then a seek: drop +
 *            prepare and the page's flush mark, nothing written until the
 *            restart), stopclose:MS (paused MS, then closed: Kodi's stop),
 *            stopz:MS (no pause: silence written for MS with the clock
 *            stopped, then the restart), stopw:MS (no pause: content written
 *            for MS with the clock stopped, then the restart),
 *            stopreopen:MS (Kodi's display reset: the clock stopped, the PCM
 *            closed and opened again, content written for MS with the clock
 *            stopped, then the restart)
 *   --delay-every-ms MS: while a write waits for room, the delay is asked every MS (Kodi's
 *            sink asks it at every pass of its audio thread, not only after a write): a
 *            delay told within MS of any instant, not only once a period
 *   --restart-late-ms MS: the restart's publish comes MS after the instant it
 *            stamps (a player that stalled between its SetSpeed and the publish)
 *
 * Content, so the sink can be checked against it without the engine's figures:
 *   PCM: each frame starts with u32 LE 0x80000000 | seg << 24 | index (24 bit),
 *        then ~that u32 when the frame has room; the rest zero
 *   IEC: bursts with Pa Pb Pc Pd, payload = u32 seq, pseudo-random bytes,
 *        CRC-32 of the payload in its last 4 bytes
 *   --ramp (PCM, S32, 2 channels or more): channel 1 of every content frame carries the
 *        index's place in a period of RAMP_PERIOD frames, RAMP_STEP a frame, centred on 0,
 *        in place of ~tag: a stream read between its frames (the HDMI copy's speed) reads
 *        it as the place it read at, where the tag is read only to a few hundred frames
 *        (core/tests/common ramp_of, position)
 *   --chtags (PCM, S32, 3 channels or more): channel c >= 2 of every content
 *        frame carries 0x7a000000 | position << 8 | c, position the
 *        SND_CHMAP_* the map set on the device gives channel c (0: none set)
 * Log lines: "d t_before t_after seg written delay" per snd_pcm_delay, and
 * "# event ..." lines.
 */
#define _GNU_SOURCE
#include <alsa/asoundlib.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>

#include "yse_shm.h"

#define ALSA_OPTIONS (SND_PCM_NO_AUTO_FORMAT | SND_PCM_NO_AUTO_CHANNELS | SND_PCM_NO_AUTO_RESAMPLE)

static uint64_t now_raw(void)
{
	struct timespec ts;
	clock_gettime(CLOCK_MONOTONIC_RAW, &ts);
	return (uint64_t)ts.tv_sec * 1000000000ull + ts.tv_nsec;
}

static uint64_t now_mono(void)
{
	struct timespec ts;
	clock_gettime(CLOCK_MONOTONIC, &ts);
	return (uint64_t)ts.tv_sec * 1000000000ull + ts.tv_nsec;
}

static uint32_t crc_table[256];
static void crc_init(void)
{
	for (uint32_t i = 0; i < 256; i++) {
		uint32_t c = i;
		for (int k = 0; k < 8; k++)
			c = c & 1 ? 0xEDB88320u ^ (c >> 1) : c >> 1;
		crc_table[i] = c;
	}
}
static uint32_t crc32_buf(const uint8_t *p, size_t n)
{
	uint32_t c = 0xffffffffu;
	while (n--)
		c = crc_table[(c ^ *p++) & 0xff] ^ (c >> 8);
	return c ^ 0xffffffffu;
}

static void put16(uint8_t *b, uint16_t v)
{
	b[0] = v & 0xff;
	b[1] = v >> 8;
}

/* ---- modes -------------------------------------------------------------- */

struct mode {
	const char *name;
	unsigned rate, ch, iec_type, slot_frames, payload, pd_bits, pause_rep;
	uint8_t aes0, aes3;
	unsigned codec; /* what Kodi's AML step computes from m_streamInfo.m_type */
	unsigned pause_ms; /* (int)CAEStreamInfo::GetDuration() at the codec rate */
	unsigned codec_rate; /* m_sampleRate */
};

static const struct mode modes[] = {
	{ "pcm", 48000, 2, 0, 0, 0, 0, 0, 0x04, 0x02, YSE_CODEC_STEREO_PCM, 0, 0 },
	/* AC-3: 1536 frames 2ch 48 kHz, Pd in bits */
	{ "ac3", 48000, 2, 1, 1536, 1792, 1, 3, 0x06, 0x02, YSE_CODEC_DOLBY_DIGITAL, 32, 48000 },
	/* E-AC-3: 6144 frames 2ch at 4x48 kHz, Pd in bytes */
	{ "eac3", 192000, 2, 21, 6144, 8000, 0, 4, 0x06, 0x0e, YSE_CODEC_DD_PLUS, 32, 48000 },
	/* TrueHD in MAT: 61440 bytes = 3840 frames of 8 ch at 192 kHz */
	{ "mat", 192000, 8, 22, 3840, 61424, 0, 4, 0x06, 0x09, YSE_CODEC_TRUEHD, 20, 48000 },
	/* DTS type I: 512 frames 2ch 48 kHz, Pd in bits */
	{ "dts", 48000, 2, 11, 512, 1006, 1, 3, 0x06, 0x02, YSE_CODEC_DTS, 10, 48000 },
	/* DTS-HD MA, subtype 4: 8192 IEC frames = 2048 frames of 8 ch at 192 kHz, Pd in bytes */
	{ "dtshd", 192000, 8, 17 | (4 << 8), 2048, 20000, 0, 3, 0x06, 0x09, YSE_CODEC_DTS_HD_MA, 10, 48000 },
};

/* TrueHD: a major sync in every n-th burst only (--truehd-sync-every; a
 * real stream has one every 8 to 128 access units, 24 to a MAT frame) */
static unsigned truehd_sync_every = 1;
/* where in the MAT payload the sync goes (--truehd-sync-at: a later access unit) */
static unsigned truehd_sync_at = 16;

static void make_burst(uint8_t *b, size_t slot_bytes, const struct mode *m, uint32_t seq, unsigned *seed)
{
	memset(b, 0, slot_bytes);
	put16(b, 0xF872);
	put16(b + 2, 0x4E1F);
	put16(b + 4, m->iec_type);
	put16(b + 6, m->pd_bits ? m->payload * 8 : m->payload);
	uint8_t *p = b + 8;
	memcpy(p, &seq, 4);
	for (unsigned i = 4; i < m->payload - 4; i++)
		p[i] = rand_r(seed);
	/* what Kodi's parser reads the codec rate from, as stored (swapped words):
	 * a TrueHD major sync at 48 kHz, a DTS core header at 48 kHz (SFREQ 13)
	 * after the DTS-HD prefix */
	if ((m->iec_type & 0x7f) == 22 && seq % truehd_sync_every == 0) {
		static const uint8_t sync[6] = { 0x72, 0xF8, 0xBA, 0x6F, 0x00, 0x00 };
		memcpy(p + (truehd_sync_at + 6 <= m->payload - 4 ? truehd_sync_at : 16), sync, 6);
	} else if ((m->iec_type & 0x7f) == 17) {
		static const uint8_t core[4] = { 0xFE, 0x7F, 0x01, 0x80 };
		memcpy(p + 12, core, 4);
		p[21] = 13 << 2;
	}
	uint32_t c = crc32_buf(p, m->payload - 4);
	memcpy(p + m->payload - 4, &c, 4);
}

/* Kodi's CAEPackIEC61937::PackPause, same arithmetic (AEPackIEC61937.cpp):
 * periodsNeeded bursts of rep frames, Pc 3, Pd 32, gap in the first only */
static size_t kodi_pause(uint8_t *b, unsigned millis, unsigned framesize, unsigned samplerate, unsigned rep,
			 unsigned encoded_rate)
{
	int period_bytes = rep * framesize;
	double period_ms = (double)rep / samplerate * 1000;
	int periods = millis / period_ms;
	int max = 61440 / period_bytes;
	if (periods > max)
		periods = max;
	if (periods <= 0)
		return 0;
	uint16_t gap = encoded_rate * millis / 1000;
	memset(b, 0, period_bytes);
	put16(b, 0xF872);
	put16(b + 2, 0x4E1F);
	put16(b + 4, 3);
	put16(b + 6, 32);
	for (int i = 1; i < periods; i++)
		memcpy(b + i * period_bytes, b, period_bytes);
	put16(b + 8, gap);
	return (size_t)periods * period_bytes;
}

/* ---- the player page (Kodi's AML writer) ---------------------------------- */

static struct yse_kpage *kp;

static void page_open(const char *path)
{
	int fd = open(path, O_RDWR | O_CREAT | O_CLOEXEC, 0644);
	if (fd < 0 || ftruncate(fd, sizeof(struct yse_kpage)) < 0) {
		perror("page");
		exit(1);
	}
	kp = mmap(NULL, sizeof(*kp), PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
	close(fd);
	if (kp == MAP_FAILED) {
		perror("page mmap");
		exit(1);
	}
	if (kp->magic != YSE_KPAGE_MAGIC) {
		memset(kp, 0, sizeof(*kp));
		kp->proto = YSE_KPAGE_PROTO_GRID;
		kp->clock_speed = 1.0;
		kp->magic = YSE_KPAGE_MAGIC;
	}
}

static void page_begin(void)
{
	atomic_fetch_add_explicit(&kp->seq, 1, memory_order_relaxed);
	atomic_thread_fence(memory_order_release);
}
static void page_end(void)
{
	kp->pub_count++;
	atomic_fetch_add_explicit(&kp->seq, 1, memory_order_release);
}

/* a picture sample with delta = t_vblank - t_due(pts): the player clock reads
 * pts exactly at t_due, the frame started drawing delta later */
/* a clip join's PTS jump: the player's clock and the picture's PTS together
 * (seamless), so delta is unchanged */
static int64_t join_shift_us;
/* the player clock stops and restarts (the soft hold's tests): stopped since
 * clock_stop_raw (0: running), stopped so far in all */
static uint64_t clock_stop_raw, clock_paused_ns;

static int64_t clock_at(uint64_t raw)
{
	return (int64_t)((raw - clock_paused_ns) / 1000) + join_shift_us;
}

/* a restart's publish this long after the instant it stamps (--restart-late-ms) */
static double restart_late_ms;
static double close_after_ms;

/* Kodi's SetSpeed publish: the clock's speed, its value and the instant it
 * stamps, which it returns (what the log says: the engine is told that one) */
static uint64_t page_clock(int stop)
{
	uint64_t raw = now_raw(), mono = now_mono();
	if (!stop && restart_late_ms > 0) {
		struct timespec ts = { (time_t)(restart_late_ms / 1000), (long)(fmod(restart_late_ms, 1000.0) * 1e6) };
		nanosleep(&ts, NULL);
	}
	if (stop) {
		clock_stop_raw = raw;
	} else if (clock_stop_raw) {
		clock_paused_ns += raw - clock_stop_raw;
		clock_stop_raw = 0;
	}
	page_begin();
	kp->gen++;
	kp->pair_raw_ns = raw;
	kp->pair_mono_ns = mono;
	kp->clock_raw_ns = raw;
	kp->clock_us = clock_at(raw);
	kp->clock_speed = stop ? 0.0 : 1.0;
	/* as Kodi's SetSpeed publish: the frames' count stays */
	atomic_fetch_add_explicit(&kp->seq, 1, memory_order_release);
	return raw;
}

/* a display refreshing every refresh_ms (--refresh-ms): a picture is drawn
 * at the first vblank on its grid at or after it is due */
static double refresh_ms;
static uint64_t refresh_t0;

static void page_picture(double delta_ms, double aim_ms, unsigned mode_id, unsigned sync_state)
{
	uint64_t raw = now_raw(), mono = now_mono();
	if (refresh_ms > 0) {
		if (!refresh_t0)
			refresh_t0 = mono;
		double p = refresh_ms * 1e6, due = (double)mono + delta_ms * 1e6;
		double k = ceil((due - (double)refresh_t0) / p);
		delta_ms = ((double)refresh_t0 + k * p - (double)mono) / 1e6;
	}
	page_begin();
	kp->pair_raw_ns = raw;
	kp->pair_mono_ns = mono;
	kp->clock_raw_ns = raw;
	kp->clock_us = clock_at(raw); /* the player clock in us: arbitrary origin, less its stops */
	kp->clock_speed = 1.0;
	kp->pts_us = kp->clock_us;
	kp->t_vblank_mono_ns = (int64_t)mono + (int64_t)(delta_ms * 1e6);
	kp->aim_ns = (int64_t)(aim_ms * 1e6);
	kp->display_mode = mode_id;
	kp->sync_state = sync_state;
	kp->session_active = 1;
	page_end();
}

/* the timed start (as Kodi asks for it): the request on the page, the engine's
 * answer read from its file; the clock restarts reading its stop at at_ns.
 * No answer within the configured lead-in: the clock restarts now */
static const char *start_path;
static int start_grid;
static FILE *logfp;
static int timed_restart(void)
{
	struct yse_start_answer a = { 0 };
	FILE *f = start_path ? fopen(start_path, "rb") : NULL;
	if (!f || fread(&a, sizeof(a), 1, f) != 1 || a.magic != YSE_START_MAGIC || a.proto != YSE_START_PROTO) {
		if (f)
			fclose(f);
		return -1;
	}
	fclose(f);
	uint32_t wait_ms = a.leadin_cfg_ms;
	uint32_t seq = atomic_load_explicit(&kp->start_seq, memory_order_relaxed) + 1;
	if (!seq)
		seq = 1;
	kp->start_kind = YSE_START_UNPAUSE;
	kp->start_frame = 0;
	/* the player's grid (Kodi: its genlock phase): here the stopped clock's
	 * instant and the display's refresh (--start-grid) */
	kp->start_grid_ns = start_grid ? (int64_t)clock_stop_raw : 0;
	kp->start_period_ns = start_grid && refresh_ms > 0 ? (int64_t)llround(refresh_ms * 1e6) : 0;
	atomic_store_explicit(&kp->start_seq, seq, memory_order_release);
	uint64_t t0 = now_raw();
	for (;;) {
		f = fopen(start_path, "rb");
		if (f) {
			int ok = fread(&a, sizeof(a), 1, f) == 1;
			fclose(f);
			if (ok && a.magic == YSE_START_MAGIC && a.seq == seq)
				break;
		}
		if (now_raw() - t0 > (uint64_t)wait_ms * 1000000ull)
			return -1;
		struct timespec ts = { 0, 200000 };
		nanosleep(&ts, NULL);
	}
	/* the clock reads its stopped value at at_ns: the pause lasts until then */
	uint64_t at = (uint64_t)a.at_ns;
	clock_paused_ns += at - clock_stop_raw;
	clock_stop_raw = 0;
	uint64_t raw = now_raw(), mono = now_mono();
	page_begin();
	kp->gen++;
	kp->pair_raw_ns = raw;
	kp->pair_mono_ns = mono;
	kp->clock_raw_ns = raw;
	kp->clock_us = clock_at(raw);
	kp->clock_speed = 1.0;
	atomic_fetch_add_explicit(&kp->seq, 1, memory_order_release);
	if (logfp)
		fprintf(logfp, "# timedstart seq %u at %llu leadin %u frames %u ms asked %llu answered %llu\n", seq, (unsigned long long)at, a.leadin,
			a.leadin_ms, (unsigned long long)t0, (unsigned long long)raw);
	return 0;
}

/* the timed start of a stream (Kodi's start, seek or saved spot under T): with
 * the clock stopped and nothing of the new generation written, the request on
 * the page (kind SPOT, the first frame --spot-offset-ms after the clock's
 * start); the engine's answer: the instant the clock reads its start value,
 * which the clock is then put on. -1: no answer within the configured lead-in */
static double spot_offset_ms;
/* the player's path from the answer to its first write (--spot-kodi-ms) */
static double spot_kodi_ms = 5;
static int timed_spot(void)
{
	struct yse_start_answer a = { 0 };
	FILE *f = start_path ? fopen(start_path, "rb") : NULL;
	if (!f || fread(&a, sizeof(a), 1, f) != 1 || a.magic != YSE_START_MAGIC || a.proto != YSE_START_PROTO) {
		if (f)
			fclose(f);
		return -1;
	}
	fclose(f);
	uint32_t wait_ms = a.leadin_cfg_ms;
	uint32_t seq = atomic_load_explicit(&kp->start_seq, memory_order_relaxed) + 1;
	if (!seq)
		seq = 1;
	kp->start_kind = YSE_START_SPOT;
	kp->start_frame = 0;
	/* the player's grid: here the display's refresh from now (--start-grid) */
	uint64_t t0 = now_raw();
	kp->start_grid_ns = start_grid ? (int64_t)t0 : 0;
	kp->start_period_ns = start_grid && refresh_ms > 0 ? (int64_t)llround(refresh_ms * 1e6) : 0;
	kp->start_offset_ns = (int64_t)llround(spot_offset_ms * 1e6);
	if (kp->proto < YSE_KPAGE_PROTO_OFFSET)
		kp->proto = YSE_KPAGE_PROTO_OFFSET;
	atomic_store_explicit(&kp->start_seq, seq, memory_order_release);
	for (;;) {
		f = fopen(start_path, "rb");
		if (f) {
			int ok = fread(&a, sizeof(a), 1, f) == 1;
			fclose(f);
			if (ok && a.magic == YSE_START_MAGIC && a.seq == seq)
				break;
		}
		if (now_raw() - t0 > (uint64_t)wait_ms * 1000000ull)
			return -1;
		struct timespec ts = { 0, 200000 };
		nanosleep(&ts, NULL);
	}
	uint64_t at = (uint64_t)a.at_ns, raw = now_raw();
	/* the clock reads its start value at at_ns */
	if (clock_stop_raw) {
		clock_paused_ns += at - clock_stop_raw;
		clock_stop_raw = 0;
	}
	uint64_t mono = now_mono();
	page_begin();
	kp->gen++;
	kp->pair_raw_ns = raw;
	kp->pair_mono_ns = mono;
	kp->clock_raw_ns = raw;
	kp->clock_us = clock_at(raw);
	kp->clock_speed = 1.0;
	atomic_fetch_add_explicit(&kp->seq, 1, memory_order_release);
	if (logfp)
		fprintf(logfp, "# spotstart seq %u at %llu offset_ns %lld asked %llu answered %llu\n", seq, (unsigned long long)at,
			(long long)kp->start_offset_ns, (unsigned long long)t0, (unsigned long long)raw);
	return 0;
}

static void page_flush(void)
{
	page_begin();
	kp->flush_gen++;
	kp->sync_state = YSE_SYNC_STARTING;
	page_end();
}

static void page_gen(void)
{
	page_begin();
	kp->gen++;
	kp->sync_state = YSE_SYNC_STARTING;
	page_end();
}

/* ---- the script ----------------------------------------------------------- */

struct ev {
	double t;
	char what[16];
	double arg;
	int done;
};

static int parse_script(const char *s, struct ev *ev, int max)
{
	int n = 0;
	char *dup = strdup(s), *save = NULL;
	for (char *tok = strtok_r(dup, ",", &save); tok && n < max; tok = strtok_r(NULL, ",", &save)) {
		char *c = strchr(tok, ':');
		if (!c)
			continue;
		*c = 0;
		ev[n].t = atof(tok);
		char *a = strchr(c + 1, ':');
		if (a) {
			*a = 0;
			ev[n].arg = atof(a + 1);
		}
		snprintf(ev[n].what, sizeof(ev[n].what), "%s", c + 1);
		n++;
	}
	free(dup);
	return n;
}

/* ---- CAESinkALSA ----------------------------------------------------------- */

static snd_pcm_t *pcm;
static snd_pcm_uframes_t period, buffer;
/* --buffer-ms: the sink's buffer asked (Kodi's: 200 ms), a shorter one writing less ahead */
static double buffer_ms = 200;
/* --log-avail: each delay line also says snd_pcm_avail (what of the buffer
 * is free: the frames still in the player's own ring are the rest) */
static int log_avail;
/* --avail-min-periods N: a write waits for N periods of room (Kodi's: 1).
 * Kodi's write waits with less of its ring free than a period whenever its
 * chunks are not whole periods; more periods make that wait the rig's
 * every time: a ring moving by less than N periods never wakes it */
static unsigned avail_min_periods = 1;
/* --no-stop-threshold: the stop threshold at the boundary, a player that never takes an
 * underrun (Kodi's: its buffer); its write waits for room for as long as none comes */
static int no_stop_threshold;
static unsigned fb;
static FILE *logfp;
static unsigned long negative_delays, write_errors;
/* a starve asked for (--script starve): the one xrun it makes is the test's,
 * logged and counted apart, not a failure */
static int starve_owed;
static unsigned long starve_xruns;

/* Kodi's pre-open AML step for the YSE card: the mixer on the
 * card, "Audio Codec" set with snd_mixer_selem_set_enum_item, before the open */
static int set_codec(const char *card, unsigned codec)
{
	snd_mixer_t *h;
	snd_mixer_selem_id_t *sid;
	int err;
	snd_mixer_selem_id_alloca(&sid);
	snd_mixer_selem_id_set_index(sid, 0);
	snd_mixer_selem_id_set_name(sid, "Audio Codec");
	if ((err = snd_mixer_open(&h, 0)) < 0)
		return err;
	if ((err = snd_mixer_attach(h, card)) < 0 || (err = snd_mixer_selem_register(h, NULL, NULL)) < 0 ||
	    (err = snd_mixer_load(h)) < 0) {
		snd_mixer_close(h);
		return err;
	}
	snd_mixer_elem_t *e = snd_mixer_find_selem(h, sid);
	err = e ? snd_mixer_selem_set_enum_item(e, (snd_mixer_selem_channel_id_t)0, codec) : -ENOENT;
	snd_mixer_close(h);
	return err;
}

/* the channel map set at the open (--chtags), SND_CHMAP_* per channel */
static unsigned set_map_n, set_map[8];
static int chtags;
/* --ramp: channel 1 a ramp (core/tests/common RAMP_PERIOD, RAMP_STEP, ramp_of) */
static int ramp;
#define RAMP_PERIOD 4096u
#define RAMP_STEP 256

static int initialize(const char *dev, unsigned rate, unsigned ch, snd_pcm_format_t fmt, int passthrough)
{
	int err = snd_pcm_open(&pcm, dev, SND_PCM_STREAM_PLAYBACK, ALSA_OPTIONS);
	if (err < 0) {
		fprintf(stderr, "client: open %s: %s\n", dev, snd_strerror(err));
		return err;
	}
	snd_pcm_hw_params_t *hw, *copy;
	snd_pcm_hw_params_alloca(&hw);
	snd_pcm_hw_params_alloca(&copy);
	snd_pcm_hw_params_any(pcm, hw);
	snd_pcm_hw_params_set_access(pcm, hw, SND_PCM_ACCESS_RW_INTERLEAVED);
	unsigned r = rate;
	snd_pcm_hw_params_set_rate_near(pcm, hw, &r, NULL);
	unsigned c = ch;
	if (snd_pcm_hw_params_set_channels_min(pcm, hw, &c) == 0)
		snd_pcm_hw_params_set_channels_first(pcm, hw, &c);
	else
		snd_pcm_hw_params_set_channels_last(pcm, hw, &c);
	if (snd_pcm_hw_params_set_format(pcm, hw, fmt) < 0) {
		fprintf(stderr, "client: format %s refused\n", snd_pcm_format_name(fmt));
		return -EINVAL;
	}
	snd_pcm_uframes_t ps, bs;
	snd_pcm_hw_params_get_buffer_size_max(hw, &bs);
	snd_pcm_hw_params_get_period_size_max(hw, &ps, NULL);
	ps = ps < r / 20 ? ps : r / 20;
	snd_pcm_uframes_t want = (snd_pcm_uframes_t)(r * buffer_ms / 1000);
	bs = bs < want ? bs : want;
	ps = ps < bs / 4 ? ps : bs / 4;
	snd_pcm_hw_params_copy(copy, hw);
	snd_pcm_uframes_t pmax = bs / 3;
	if (snd_pcm_hw_params_set_period_size_max(pcm, copy, &pmax, NULL) != 0)
		snd_pcm_hw_params_copy(copy, hw);
	if (snd_pcm_hw_params_set_buffer_size_near(pcm, copy, &bs) != 0 ||
	    snd_pcm_hw_params_set_period_size_near(pcm, copy, &ps, NULL) != 0 || (err = snd_pcm_hw_params(pcm, copy)) != 0) {
		fprintf(stderr, "client: hw_params: %s\n", snd_strerror(err));
		return err ? err : -EINVAL;
	}
	period = ps;
	buffer = bs;
	snd_pcm_sw_params_t *sw;
	snd_pcm_uframes_t boundary;
	snd_pcm_sw_params_alloca(&sw);
	snd_pcm_sw_params_current(pcm, sw);
	snd_pcm_sw_params_set_start_threshold(pcm, sw, INT_MAX);
	snd_pcm_sw_params_set_silence_threshold(pcm, sw, 0);
	snd_pcm_sw_params_get_boundary(sw, &boundary);
	snd_pcm_sw_params_set_silence_size(pcm, sw, boundary);
	snd_pcm_sw_params_set_avail_min(pcm, sw, period * avail_min_periods);
	if (no_stop_threshold)
		snd_pcm_sw_params_set_stop_threshold(pcm, sw, boundary);
	if ((err = snd_pcm_sw_params(pcm, sw)) < 0) {
		fprintf(stderr, "client: sw_params: %s\n", snd_strerror(err));
		return err;
	}
	if (!passthrough) {
		snd_pcm_chmap_query_t **q = snd_pcm_query_chmaps(pcm);
		char said[128] = "";
		for (int k = 0, o = 0; q && q[k] && o + 8 < (int)sizeof(said); k++)
			o += snprintf(said + o, sizeof(said) - o, "%s%u", k ? "," : "", q[k]->map.channels);
		fprintf(stderr, "client: the device offers maps of %s channels\n", said[0] ? said : "no");
		for (int k = 0; q && q[k]; k++)
			if (q[k]->map.channels == c) {
				if (snd_pcm_set_chmap(pcm, &q[k]->map) == 0) {
					set_map_n = c;
					for (unsigned i = 0; i < c && i < 8; i++)
						set_map[i] = q[k]->map.pos[i];
					char m[96] = "";
					for (unsigned i = 0, o = 0; i < c && o + 8 < sizeof(m); i++)
						o += snprintf(m + o, sizeof(m) - o, "%s%u", i ? "," : "", q[k]->map.pos[i]);
					fprintf(stderr, "client: map set %s\n", m);
				}
				break;
			}
		if (q)
			snd_pcm_free_chmaps(q);
	}
	snd_pcm_nonblock(pcm, 0);
	snd_pcm_prepare(pcm);
	fb = snd_pcm_frames_to_bytes(pcm, 1);
	fprintf(stderr, "client: %s %u Hz x %u %s, period %lu, buffer %lu, can_pause %d\n", snd_pcm_name(pcm), r, c,
		snd_pcm_format_name(fmt), period, buffer, snd_pcm_hw_params_can_pause(copy));
	if (logfp)
		fprintf(logfp, "# open rate %u ch %u fb %u period %lu buffer %lu\n", r, c, fb, period, buffer);
	return 0;
}

static void handle_error(int err)
{
	(void)err;
	snd_pcm_prepare(pcm);
}

static uint64_t written_gen;
static void get_delay(void);
/* --delay-every-ms: the delay asked at this pace while a write waits for room (0: off) */
static double delay_every_ms;

static unsigned add_packets(const uint8_t *data, unsigned frames)
{
	unsigned written = 0;
	while (delay_every_ms > 0 && snd_pcm_state(pcm) == SND_PCM_STATE_RUNNING) {
		snd_pcm_sframes_t room = snd_pcm_avail_update(pcm);
		if (room < 0 || (snd_pcm_uframes_t)room >= frames)
			break;
		get_delay();
		struct timespec ts = { 0, (long)(delay_every_ms * 1e6) };
		nanosleep(&ts, NULL);
	}
	while (written < frames) {
		int ret = snd_pcm_writei(pcm, data + written * fb, frames - written);
		if (ret < 0 && ret == -EPIPE && starve_owed) {
			starve_owed = 0;
			starve_xruns++;
			if (logfp)
				fprintf(logfp, "# xrun %d at %llu written %llu starved\n", ret, (unsigned long long)now_raw(),
					(unsigned long long)written_gen);
			ret = snd_pcm_recover(pcm, ret, 1);
			if (ret < 0)
				handle_error(ret);
			continue;
		}
		if (ret < 0) {
			write_errors++;
			/* said for the first ones only: a device that keeps failing must
			 * not fill the disk with the same line */
			if (write_errors <= 20) {
				fprintf(stderr, "client: writei %s - recovering\n", snd_strerror(ret));
				if (logfp)
					fprintf(logfp, "# xrun %d at %llu written %llu\n", ret, (unsigned long long)now_raw(),
						(unsigned long long)written_gen);
			}
			ret = snd_pcm_recover(pcm, ret, 1);
			if (ret < 0) {
				handle_error(ret);
				ret = snd_pcm_writei(pcm, data + written * fb, frames - written);
				if (ret < 0) {
					handle_error(ret);
					ret = 0;
				}
			}
		}
		if (ret > 0 && snd_pcm_state(pcm) == SND_PCM_STATE_PREPARED) {
			static int first = 1;
			if (first && logfp)
				fprintf(logfp, "# first_write %llu\n", (unsigned long long)now_raw());
			first = 0;
			snd_pcm_start(pcm);
		}
		if (ret <= 0)
			break;
		written += ret;
	}
	return written;
}

/* written_gen: frames since the last prepare */
static unsigned seg;

static void get_delay(void)
{
	snd_pcm_sframes_t frames = 0;
	uint64_t t1 = now_raw();
	snd_pcm_delay(pcm, &frames);
	uint64_t t2 = now_raw();
	if (logfp && log_avail)
		fprintf(logfp, "d %llu %llu %u %llu %ld %ld\n", (unsigned long long)t1, (unsigned long long)t2, seg,
			(unsigned long long)written_gen, (long)frames, (long)snd_pcm_avail(pcm));
	else if (logfp)
		fprintf(logfp, "d %llu %llu %u %llu %ld\n", (unsigned long long)t1, (unsigned long long)t2, seg,
			(unsigned long long)written_gen, (long)frames);
	if (frames < 0) {
		negative_delays++;
		snd_pcm_forward(pcm, -frames);
	}
}

/* snd_pcm_drain alone, logged with the delay told just before it:
 * "# drain told FRAMES written N took MS" (the drain's contract: it returns
 * once the last frame written has played, the told delay after that) */
static void drain_said(void)
{
	snd_pcm_sframes_t told = 0;
	if (snd_pcm_delay(pcm, &told) < 0)
		told = 0;
	uint64_t t0 = now_raw();
	snd_pcm_drain(pcm);
	uint64_t t1 = now_raw();
	if (logfp)
		fprintf(logfp, "# drain told %ld written %llu took %.3f\n", (long)told, (unsigned long long)written_gen, (t1 - t0) / 1e6);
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
	const char *dev = "yse", *mode_name = "pcm", *log_path = NULL, *page_path = NULL, *script = "", *codec_card = NULL;
	unsigned rate = 0, ch = 0, mode_id = 1;
	snd_pcm_format_t fmt = SND_PCM_FORMAT_S16_LE;
	double seconds = 2, delta_ms = 0, aim_ms = 0, settle_after = 0.5, first_write_after_ms = 0, pulldown_ms = 0;
	double late_ms = 140, resume_gap_ms = 3;
	int pd_phase = 0;
	unsigned seed = 1;
	int tone = 0, end_session = 0;
	for (int i = 1; i < argc; i++) {
		if (!strcmp(argv[i], "--chtags")) {
			chtags = 1;
			continue;
		}
		if (!strcmp(argv[i], "--ramp")) {
			ramp = 1;
			continue;
		}
		if (!strcmp(argv[i], "--log-avail")) {
			log_avail = 1;
			continue;
		}
		if (!strcmp(argv[i], "--no-stop-threshold")) {
			no_stop_threshold = 1;
			continue;
		}
		if (!strcmp(argv[i], "--tone")) { /* constant 0x4000 in every 16-bit sample: a level to watch a fade on */
			tone = 1;
			continue;
		}
		if (!strcmp(argv[i], "--end-session")) { /* after the close, the page says the player session ended (Kodi's OnStop) */
			end_session = 1;
			continue;
		}
		if (!strcmp(argv[i], "--end-session-idle")) { /* after the drain, the session ended with the device kept open (--close-after-ms): Kodi's OnStop, its sink kept alive */
			end_session = 2;
			continue;
		}
		const char *a = argv[i], *v = i + 1 < argc ? argv[i + 1] : NULL;
		if (!v) {
			fprintf(stderr, "missing value for %s\n", a);
			return 2;
		}
		i++;
		if (!strcmp(a, "--device")) dev = v;
		else if (!strcmp(a, "--mode")) mode_name = v;
		else if (!strcmp(a, "--rate")) rate = atoi(v);
		else if (!strcmp(a, "--channels")) ch = atoi(v);
		else if (!strcmp(a, "--format")) fmt = !strcmp(v, "s32") ? SND_PCM_FORMAT_S32_LE : SND_PCM_FORMAT_S16_LE;
		else if (!strcmp(a, "--seconds")) seconds = atof(v);
		else if (!strcmp(a, "--log")) log_path = v;
		else if (!strcmp(a, "--page")) page_path = v;
		else if (!strcmp(a, "--start-file")) start_path = v;
		else if (!strcmp(a, "--refresh-ms")) refresh_ms = atof(v);
		else if (!strcmp(a, "--start-grid")) start_grid = atoi(v);
		else if (!strcmp(a, "--spot-offset-ms")) spot_offset_ms = atof(v);
		else if (!strcmp(a, "--spot-kodi-ms")) spot_kodi_ms = atof(v);
		else if (!strcmp(a, "--truehd-sync-every")) truehd_sync_every = atoi(v) > 0 ? atoi(v) : 1;
		else if (!strcmp(a, "--truehd-sync-at")) truehd_sync_at = (unsigned)atoi(v) & ~1u;
		else if (!strcmp(a, "--delta-ms")) delta_ms = atof(v);
		else if (!strcmp(a, "--pulldown-ms")) pulldown_ms = atof(v);
		else if (!strcmp(a, "--aim-ms")) aim_ms = atof(v);
		else if (!strcmp(a, "--mode-id")) mode_id = atoi(v);
		else if (!strcmp(a, "--settle-after")) settle_after = atof(v);
		else if (!strcmp(a, "--late-ms")) late_ms = atof(v);
		else if (!strcmp(a, "--buffer-ms")) buffer_ms = atof(v);
		else if (!strcmp(a, "--avail-min-periods")) avail_min_periods = (unsigned)atoi(v);
		else if (!strcmp(a, "--delay-every-ms")) delay_every_ms = atof(v);
		else if (!strcmp(a, "--resume-gap-ms")) resume_gap_ms = atof(v);
		else if (!strcmp(a, "--restart-late-ms")) restart_late_ms = atof(v);
		else if (!strcmp(a, "--close-after-ms")) close_after_ms = atof(v);
		else if (!strcmp(a, "--seg")) seg = atoi(v);
		/* prepared, then the first write that much later (Kodi demuxing) */
		else if (!strcmp(a, "--first-write-after-ms")) first_write_after_ms = atof(v);
		else if (!strcmp(a, "--seed")) seed = atoi(v);
		else if (!strcmp(a, "--script")) script = v;
		else if (!strcmp(a, "--codec-card")) codec_card = v;
		else {
			fprintf(stderr, "unknown %s\n", a);
			return 2;
		}
	}
	crc_init();
	const struct mode *m = NULL;
	for (unsigned k = 0; k < sizeof(modes) / sizeof(modes[0]); k++)
		if (!strcmp(modes[k].name, mode_name))
			m = &modes[k];
	if (!m) {
		fprintf(stderr, "unknown mode %s\n", mode_name);
		return 2;
	}
	int iec = m->iec_type != 0;
	if (!rate)
		rate = m->rate;
	if (!ch)
		ch = m->ch;
	if (iec)
		fmt = SND_PCM_FORMAT_S16_LE;
	if (log_path && !(logfp = fopen(log_path, "w"))) {
		perror("log");
		return 1;
	}
	if (page_path)
		page_open(page_path);
	struct ev ev[64];
	memset(ev, 0, sizeof(ev));
	int nev = parse_script(script, ev, 64);

	char name[256];
	if (iec)
		snprintf(name, sizeof(name), "%s:AES0=0x%02x,AES1=0x82,AES2=0x00,AES3=0x%02x", dev, m->aes0, m->aes3);
	else
		snprintf(name, sizeof(name), "%s", dev);
	if (page_path)
		page_picture(delta_ms, aim_ms, mode_id, YSE_SYNC_STARTING);
	if (codec_card) {
		unsigned codec = iec ? m->codec : ch > 2 ? YSE_CODEC_MULTI_CHANNEL_LPCM : YSE_CODEC_STEREO_PCM;
		int err = set_codec(codec_card, codec);
		if (err < 0)
			fprintf(stderr, "client: \"Audio Codec\" on %s: %s\n", codec_card, snd_strerror(err));
	}
	if (initialize(name, rate, ch, fmt, iec) < 0)
		return 1;
	if (first_write_after_ms > 0) {
		struct timespec ts = { (time_t)(first_write_after_ms / 1000), (long)(fmod(first_write_after_ms, 1000) * 1e6) };
		nanosleep(&ts, NULL);
	}

	unsigned chunk = iec ? m->slot_frames : period;
	uint8_t *buf = calloc(chunk, fb);
	uint64_t total = (uint64_t)(seconds * rate), played = 0;
	uint32_t burst_seq = 0;
	uint64_t t_start = now_raw();
	int settled = 0;
	if (logfp)
		fprintf(logfp, "# seg %u start\n", seg);
	/* Bounded by the wall clock too (its run plus 10 s), and by 100 writes
	 * in a row that took nothing: this client counts its seconds in frames
	 * written, so a device that only fails (a dead holder) would otherwise
	 * keep it retrying for ever. Kodi's sink reopens the device instead. */
	uint64_t deadline = t_start + (uint64_t)((seconds + 10.0) * 1e9);
	unsigned failed_in_a_row = 0;
	int gave_up = 0;
	/* a clock stop in progress: its kind, its argument, when the pause (or,
	 * with none, the restart) comes */
	char stop_kind[16] = "";
	double stop_arg = 0;
	uint64_t stop_due = 0, silence_written = 0;
	while (played < total) {
		if (now_raw() > deadline || failed_in_a_row >= 100) {
			fprintf(stderr, "client: gave up: %s (%lu write errors)\n",
				failed_in_a_row >= 100 ? "100 writes in a row took nothing" : "past the wall-clock deadline", write_errors);
			gave_up = 1;
			break;
		}
		double at = played / (double)rate;
		for (int k = 0; k < nev; k++) {
			if (ev[k].done || at < ev[k].t)
				continue;
			ev[k].done = 1;
			if (logfp)
				fprintf(logfp, "# event %s %g at %llu written %llu seg %u\n", ev[k].what, ev[k].arg,
					(unsigned long long)now_raw(), (unsigned long long)written_gen, seg);
			if (!strcmp(ev[k].what, "flush")) {
				/* Kodi: the sink is flushed (a no-op for ALSA), the page's
				 * generation moves, new content follows */
				if (page_path)
					page_flush();
				seg++;
				settled = 0;
				t_start = now_raw();
			} else if (!strcmp(ev[k].what, "fwd")) {
				/* the player moves appl forward (as Kodi does after a negative delay) */
				snd_pcm_sframes_t f = snd_pcm_forward(pcm, (snd_pcm_uframes_t)ev[k].arg);
				if (f > 0)
					written_gen += (uint64_t)f;
			} else if (!strcmp(ev[k].what, "join")) {
				/* a seamless clip join: PTS and clock jump together, no generation */
				join_shift_us += (int64_t)ev[k].arg;
			} else if (!strcmp(ev[k].what, "delta")) {
				/* a join that did not match: the picture's residual moves, no generation */
				delta_ms = ev[k].arg;
			} else if (!strcmp(ev[k].what, "gen")) {
				if (page_path)
					page_gen();
				settled = 0;
				t_start = now_raw();
			} else if (!strcmp(ev[k].what, "drop")) {
				snd_pcm_drop(pcm);
				snd_pcm_prepare(pcm);
				written_gen = 0;
				seg++;
			} else if (!strcmp(ev[k].what, "spot") || !strcmp(ev[k].what, "spotx")) {
				/* spotx: Kodi's flush is no drop: the sink runs dry
				 * through the caching (its stream in xrun), and its first
				 * write gets -EPIPE and is prepared again then
				 * (snd_pcm_recover): the generation comes after the answer */
				int late_prepare = !strcmp(ev[k].what, "spotx");
				/* Kodi's seek under the timed start: the clock stops, the sink
				 * is flushed (drop + prepare, the page's flush mark), MS of
				 * caching with nothing written, the request with the clock
				 * still stopped, the answer, then the new content after the
				 * player's path to its first write */
				page_clock(1);
				if (late_prepare) {
					starve_owed = 1;
				} else {
					snd_pcm_drop(pcm);
					snd_pcm_prepare(pcm);
				}
				if (page_path)
					page_flush();
				written_gen = 0;
				seg++;
				struct timespec ts = { (time_t)(ev[k].arg / 1000), (long)(fmod(ev[k].arg, 1000.0) * 1e6) };
				nanosleep(&ts, NULL);
				if (timed_spot() < 0) {
					page_clock(0);
					if (logfp)
						fprintf(logfp, "# spotstart none\n");
				}
				struct timespec kt = { (time_t)(spot_kodi_ms / 1000), (long)(fmod(spot_kodi_ms, 1000.0) * 1e6) };
				nanosleep(&kt, NULL);
				settled = 0;
				t_start = now_raw();
			} else if (!strcmp(ev[k].what, "drain")) {
				uint64_t t0 = now_raw();
				drain_said();
				snd_pcm_prepare(pcm);
				if (logfp)
					fprintf(logfp, "# drained in %.3f ms\n", (now_raw() - t0) / 1e6);
				written_gen = 0;
				seg++;
			} else if (!strcmp(ev[k].what, "gap")) {
				uint64_t end = now_raw() + (uint64_t)(ev[k].arg * 1e6);
				while (now_raw() < end) {
					struct timespec ts = { 0, 2000000 };
					nanosleep(&ts, NULL);
					get_delay();
				}
			} else if (!strcmp(ev[k].what, "hold") || !strcmp(ev[k].what, "holddrop") || !strcmp(ev[k].what, "holdclose")) {
				int drop = !strcmp(ev[k].what, "holddrop");
				int close_held = !strcmp(ev[k].what, "holdclose");
				int err = snd_pcm_pause(pcm, 1);
				if (logfp)
					fprintf(logfp, "# held at %llu err %d\n", (unsigned long long)now_raw(), err);
				uint64_t end = now_raw() + (uint64_t)(ev[k].arg * 1e6);
				while (now_raw() < end) {
					struct timespec ts = { 0, 5000000 };
					nanosleep(&ts, NULL);
					snd_pcm_sframes_t f = 0;
					snd_pcm_delay(pcm, &f);
					if (logfp)
						fprintf(logfp, "# helddelay %ld state %d avail %ld\n", (long)f, (int)snd_pcm_state(pcm), (long)snd_pcm_avail_update(pcm));
				}
				if (close_held) {
					int e = snd_pcm_close(pcm);
					if (logfp) {
						fprintf(logfp, "# closedheld at %llu err %d\n", (unsigned long long)now_raw(), e);
						fclose(logfp);
					}
					exit(e == 0 ? 0 : 1);
				}
				if (drop) {
					snd_pcm_drop(pcm);
					snd_pcm_prepare(pcm);
					written_gen = 0;
					seg++;
				} else {
					err = snd_pcm_pause(pcm, 0);
				}
				if (logfp)
					fprintf(logfp, "# resumed at %llu err %d\n", (unsigned long long)now_raw(), err);
			} else if (!strcmp(ev[k].what, "stopreopen")) {
				/* Kodi's display reset (an HDR mode switch): its clock stops,
				 * its sink is closed and opened again while the player stands,
				 * and the sink writes on with the clock stopped (stopw) for
				 * MS, then the restart */
				page_clock(1);
				snd_pcm_close(pcm);
				if (initialize(name, rate, ch, fmt, iec) < 0)
					return 1;
				written_gen = 0;
				seg++;
				snprintf(stop_kind, sizeof(stop_kind), "stopw");
				stop_arg = ev[k].arg;
				stop_due = now_raw() + (uint64_t)(stop_arg * 1e6);
				if (logfp)
					fprintf(logfp, "# clockstop %llu reopened seg %u\n", (unsigned long long)clock_stop_raw, seg);
			} else if (!strncmp(ev[k].what, "stop", 4)) {
				page_clock(1);
				snprintf(stop_kind, sizeof(stop_kind), "%s", ev[k].what);
				stop_arg = ev[k].arg;
				int nopause = !strcmp(stop_kind, "stopz") || !strcmp(stop_kind, "stopw");
				stop_due = now_raw() + (uint64_t)((nopause ? stop_arg : late_ms) * 1e6);
				if (logfp)
					fprintf(logfp, "# clockstop %llu\n", (unsigned long long)clock_stop_raw);
			} else if (!strcmp(ev[k].what, "starve")) {
				/* the sink running with nothing to write (Kodi's PLAY and
				 * SILENCE loop, which writes nothing on this device) */
				if (logfp)
					fprintf(logfp, "# starve %llu ms %.0f\n", (unsigned long long)now_raw(), ev[k].arg);
				struct timespec ts = { (time_t)(ev[k].arg / 1000), (long)(fmod(ev[k].arg, 1000.0) * 1e6) };
				nanosleep(&ts, NULL);
				starve_owed = 1;
				if (logfp)
					fprintf(logfp, "# starved %llu\n", (unsigned long long)now_raw());
			} else if (!strcmp(ev[k].what, "filmchange")) {
				/* Kodi's film change on the sink it keeps open (2.0 PCM):
				 * nothing is written while no stream plays (the starve), so
				 * the output runs dry; the next film's first AddPackets gets
				 * -EPIPE, snd_pcm_recover prepares, and that call writes
				 * nothing (its ret is 0: it breaks); the player's clock
				 * starts (the page's generation) before the sink's next
				 * packet. The frames after it are the next segment. */
				struct timespec ts = { (time_t)(ev[k].arg / 1000), (long)(fmod(ev[k].arg, 1000.0) * 1e6) };
				nanosleep(&ts, NULL);
				int ret = snd_pcm_writei(pcm, buf, chunk);
				if (ret == -EPIPE) {
					starve_xruns++;
					if (logfp)
						fprintf(logfp, "# xrun %d at %llu written %llu filmchange\n", ret, (unsigned long long)now_raw(),
							(unsigned long long)written_gen);
					if (snd_pcm_recover(pcm, ret, 1) < 0)
						handle_error(ret);
				} else {
					fprintf(stderr, "client: filmchange: the first write after the starve returned %d, not -EPIPE\n", ret);
					write_errors++;
				}
				if (page_path)
					page_gen();
				written_gen = 0;
				seg++;
				settled = 0;
				t_start = now_raw();
				if (logfp)
					fprintf(logfp, "# filmchange %llu\n", (unsigned long long)now_raw());
			} else if (!strcmp(ev[k].what, "pausez") || !strcmp(ev[k].what, "pauseb")) {
				/* Kodi's m_sampleOfSilence: PackPause's chunk, zeroed unless bursts are wanted */
				uint64_t n = (uint64_t)(ev[k].arg * rate / 1000);
				uint8_t *z = calloc(61440 * 2, 1);
				unsigned pc = chunk;
				if (iec) {
					size_t bytes = kodi_pause(z, m->pause_ms, fb, rate, m->pause_rep, m->codec_rate);
					pc = bytes / fb;
					if (strcmp(ev[k].what, "pauseb"))
						memset(z, 0, bytes);
				}
				for (uint64_t d = 0; d < n; d += pc) {
					written_gen += add_packets(z, pc);
					get_delay();
				}
				free(z);
			}
		}
		if (stop_kind[0] && now_raw() >= stop_due) {
			int nopause = !strcmp(stop_kind, "stopz") || !strcmp(stop_kind, "stopw");
			if (!nopause) {
				int err = snd_pcm_pause(pcm, 1);
				if (logfp)
					fprintf(logfp, "# held at %llu err %d\n", (unsigned long long)now_raw(), err);
				int dropped = 0;
				uint64_t t_held = now_raw(), end = t_held + (uint64_t)(stop_arg * 1e6);
				while (now_raw() < end) {
					struct timespec ts = { 0, 5000000 };
					nanosleep(&ts, NULL);
					if (!strncmp(stop_kind, "stopdrop", 8) && !dropped && now_raw() >= t_held + (uint64_t)(stop_arg * 0.5e6)) {
						/* the seek while paused: the drop, the page's flush mark, new content after */
						snd_pcm_drop(pcm);
						snd_pcm_prepare(pcm);
						page_flush();
						/* the clock jumps to where the seek lands (Kodi: the
						 * clock is set to the new position, still stopped) */
						if (clock_stop_raw)
							join_shift_us += 30000000;
						written_gen = 0;
						seg++;
						dropped = 1;
						if (logfp)
							fprintf(logfp, "# seekheld at %llu seg %u\n", (unsigned long long)now_raw(), seg);
					}
					if (!dropped) {
						snd_pcm_sframes_t f = 0;
						snd_pcm_delay(pcm, &f);
						if (logfp)
							fprintf(logfp, "# helddelay %ld state %d avail %ld\n", (long)f, (int)snd_pcm_state(pcm),
								(long)snd_pcm_avail_update(pcm));
					}
				}
				if (!strcmp(stop_kind, "stopclose")) {
					int e = snd_pcm_close(pcm);
					if (end_session && kp) {
						page_begin();
						kp->session_active = 0;
						page_end();
					}
					if (logfp) {
						fprintf(logfp, "# closedheld at %llu err %d\n", (unsigned long long)now_raw(), e);
						fclose(logfp);
					}
					exit(e == 0 ? 0 : 1);
				}
				/* the restart the engine is told: the publish's own instant (a
				 * stall after it is the player's, not the engine's) */
				uint64_t t_start_raw = now_raw();
				if ((strcmp(stop_kind, "stopt") && strcmp(stop_kind, "stopdropt")) || timed_restart() < 0)
					t_start_raw = page_clock(0);
				if (logfp)
					fprintf(logfp, "# clockstart %llu\n", (unsigned long long)t_start_raw);
				struct timespec gap = { 0, (long)(resume_gap_ms * 1e6) };
				nanosleep(&gap, NULL);
				if (!dropped)
					err = snd_pcm_pause(pcm, 0);
				if (logfp)
					fprintf(logfp, "# resumed at %llu err %d\n", (unsigned long long)now_raw(), err);
			} else {
				uint64_t t_start_raw = page_clock(0);
				if (logfp)
					fprintf(logfp, "# clockstart %llu silence %llu\n", (unsigned long long)t_start_raw,
						(unsigned long long)silence_written);
			}
			stop_kind[0] = 0;
		}
		if (stop_kind[0] && !strcmp(stop_kind, "stopz")) {
			/* Kodi's sink with nothing to play: zeros (PCM) or its pause
			 * chunk (IEC); no content, so the content's own count stays */
			static uint8_t sil[61440 * 2];
			unsigned pc = chunk;
			memset(sil, 0, sizeof(sil));
			if (iec)
				pc = kodi_pause(sil, m->pause_ms, fb, rate, m->pause_rep, m->codec_rate) / fb;
			else if (pc * fb > sizeof(sil))
				pc = sizeof(sil) / fb;
			unsigned n = add_packets(sil, pc);
			failed_in_a_row = n ? 0 : failed_in_a_row + 1;
			written_gen += n;
			silence_written += n;
			get_delay();
			continue;
		}
		if (iec) {
			make_burst(buf, chunk * fb, m, burst_seq++, &seed);
		} else {
			for (unsigned f = 0; f < chunk && tone; f++)
				for (unsigned b = 0; b + 1 < fb; b += 2)
					put16(buf + f * fb + b, 0x4000);
			for (unsigned f = 0; f < chunk && !tone; f++) {
				uint8_t *fr = buf + f * fb;
				memset(fr, 0, fb);
				uint32_t v = 0x80000000u | (seg & 0x7f) << 24 | ((written_gen + f) & 0xffffff);
				memcpy(fr, &v, 4);
				if (fb >= 8 && ramp && fmt == SND_PCM_FORMAT_S32_LE) {
					uint32_t idx = v & 0xffffff;
					int32_t r = (int32_t)(idx % RAMP_PERIOD) * RAMP_STEP - (int32_t)(RAMP_PERIOD / 2) * RAMP_STEP;
					memcpy(fr + 4, &r, 4);
				} else if (fb >= 8) {
					uint32_t inv = ~v;
					memcpy(fr + 4, &inv, 4);
				}
				for (unsigned c = 2; chtags && c < fb / 4; c++) {
					uint32_t t = 0x7a000000u | (c < set_map_n ? set_map[c] : 0) << 8 | c;
					memcpy(fr + 4 * c, &t, 4);
				}
			}
		}
		unsigned n = add_packets(buf, chunk);
		failed_in_a_row = n ? 0 : failed_in_a_row + 1;
		written_gen += n;
		played += n;
		get_delay();
		if (page_path && !clock_stop_raw) {
			double since = (now_raw() - t_start) / 1e9;
			if (!settled && since >= settle_after)
				settled = 1;
			/* 3:2 pulldown: each frame's first scan-out a refresh off its due
			 * time in turn, --pulldown-ms apart (one publish a frame) */
			pd_phase ^= 1;
			page_picture(delta_ms + (pd_phase ? pulldown_ms : 0.0), aim_ms, mode_id, settled ? YSE_SYNC_SETTLED : YSE_SYNC_STARTING);
		}
	}
	if (logfp)
		fprintf(logfp, "# end written %llu seg %u at %llu\n", (unsigned long long)written_gen, seg,
			(unsigned long long)now_raw());
	/* Drain, then Deinitialize */
	uint64_t t0 = now_raw();
	drain_said();
	snd_pcm_prepare(pcm);
	double drain_ms = (now_raw() - t0) / 1e6;
	/* --close-after-ms N: the device kept open N ms after the drain, idle, before it is
	 * closed (Kodi's sink idle after a stream's end until its Deinitialize) */
	if (end_session == 2 && kp) {
		page_begin();
		kp->session_active = 0;
		page_end();
		if (logfp)
			fprintf(logfp, "# session ended at %llu\n", (unsigned long long)now_raw());
	}
	if (close_after_ms > 0)
		usleep((useconds_t)(close_after_ms * 1000));
	snd_pcm_drop(pcm);
	snd_pcm_close(pcm);
	if (end_session && kp) {
		page_begin();
		kp->session_active = 0;
		page_end();
	}
	fprintf(stderr, "client: done, drain %.2f ms, negative delays %lu, write errors %lu\n", drain_ms, negative_delays,
		write_errors);
	if (logfp) {
		fprintf(logfp, "# drain_ms %.3f negative %lu write_errors %lu\n", drain_ms, negative_delays, write_errors);
		fclose(logfp);
	}
	if (gave_up)
		return 4;
	return negative_delays || write_errors ? 3 : 0;
}
