// SPDX-License-Identifier: GPL-2.0-or-later
/* pcm_yfake: a stand-in for an AML backend PCM, for the off-box tests only.
 *
 *   pcm.x { type yfake  sink "/path/name"  ppm 0  fifo_frames 0  ch_max 8 }
 *
 * The holder opens it as it opens hw: mmap access, snd_pcm_status, rewind.
 * Its "DMA" reads frame k of an instance (one hw_params + start) at
 *   t_k = t_start + k * 1e9 / (rate * (1 + ppm 1e-6))     (CLOCK_MONOTONIC_RAW)
 * the frame at the driver point; the pointer it reports is that count plus
 * fifo_frames (the FIFO prefetch). Every frame that reaches the driver point
 * is appended to <sink>.<instance>.raw, zeros where nothing was written
 * (counted as underrun). <sink>.meta gets one line per event:
 *   open <inst> rate <r> ch <c> fb <bytes> ppm <p> fifo <f>
 *   start <inst> <t_start_ns>
 *   under <inst> <first frame> <frames>      (nothing written there: silence fill)
 *   lost <inst> <frames>                     (written over before the sink took them: its thread
 *                                            more than the 2 s buffer behind; the file is void)
 *   stop <inst> frames <n> underrun <u>
 *   pause <inst> <frame> <t_ns> / resume <inst> <t_ns>  (snd_pcm_pause: the DMA stands at
 *                                            that frame from t_ns until the resume, its
 *                                            frames after it that much later)
 * That is the tests' independent reference: when each frame left, and what it
 * was, without any figure of the engine's.
 */
#define _GNU_SOURCE
#include <alsa/asoundlib.h>
#include <alsa/pcm_external.h>
#include <errno.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

struct fake {
	snd_pcm_ioplug_t io;
	char sink[200];
	double ppm;
	unsigned fifo;
	unsigned ch_max;
	int inst;
	FILE *raw, *meta;
	uint32_t fb;
	uint8_t *priv; /* frames by absolute position, priv_frames deep */
	uint64_t priv_frames;
	_Atomic uint64_t valid_end; /* end of the last write (absolute) */
	uint64_t appl_last, appl_abs;
	_Atomic uint64_t t_start;   /* 0 until started; moved on by each pause's length */
	_Atomic uint64_t paused_at; /* snd_pcm_pause(1)'s instant, 0 while it plays */
	_Atomic int running;
	_Atomic uint64_t out;       /* frames written to the sink (its thread's; read by a transfer) */
	/* frames a transfer wrote over in the buffer before the sink took them: the sink more
	 * than the buffer behind the DMA, the reference void (said in the meta: `lost`) */
	uint64_t lost;
	uint64_t underrun;
	uint64_t under_start, under_len;
	/* frames a forward skipped (appl moved without a write): the silence the
	 * kernel's silence fill puts there for a client with silence_size = boundary */
	uint64_t skip_from, skip_to;
	pthread_t thr;
	int thr_on;
	snd_pcm_uframes_t boundary;
};

static uint64_t now_raw(void)
{
	struct timespec ts;
	clock_gettime(CLOCK_MONOTONIC_RAW, &ts);
	return (uint64_t)ts.tv_sec * 1000000000ull + ts.tv_nsec;
}

static uint64_t consumed_at(struct fake *f, uint64_t t)
{
	uint64_t t0 = atomic_load(&f->t_start);
	uint64_t p = atomic_load(&f->paused_at);
	if (p && t > p)
		t = p; /* paused: the DMA stands where it was */
	if (!t0 || t <= t0)
		return 0;
	return (uint64_t)((double)(t - t0) * f->io.rate * (1.0 + f->ppm * 1e-6) / 1e9);
}

static void sink_to(struct fake *f, uint64_t target)
{
	static const uint8_t zero[64];
	uint64_t valid = atomic_load_explicit(&f->valid_end, memory_order_acquire);
	while (f->out < target) {
		int skipped = f->out >= f->skip_from && f->out < f->skip_to;
		if (f->out < valid && !skipped) {
			uint64_t pos = f->out % f->priv_frames;
			uint64_t k = target - f->out;
			if (k > valid - f->out)
				k = valid - f->out;
			if (f->out < f->skip_from && f->out + k > f->skip_from)
				k = f->skip_from - f->out;
			if (k > f->priv_frames - pos)
				k = f->priv_frames - pos;
			fwrite(f->priv + pos * f->fb, f->fb, k, f->raw);
			f->out += k;
		} else {
			/* nothing was written here: the silence fill of a real DMA. Logged
			 * as a run, so the tests can tell it from frames that were written */
			uint64_t k = target - f->out;
			if (skipped && k > f->skip_to - f->out)
				k = f->skip_to - f->out;
			if (!f->under_len || f->under_start + f->under_len != f->out) {
				if (f->under_len)
					fprintf(f->meta, "under %d %llu %llu\n", f->inst, (unsigned long long)f->under_start,
						(unsigned long long)f->under_len);
				f->under_start = f->out;
				f->under_len = 0;
			}
			for (uint64_t z = 0; z < k; z++)
				fwrite(zero, 1, f->fb, f->raw);
			f->under_len += k;
			f->out += k;
			f->underrun += k;
		}
	}
}

static void *sink_thread(void *arg)
{
	struct fake *f = arg;
	/* the start's line, here: fk_start runs on the holder's tick, as a
	 * driver's start would, and a file write there can block it (a 16 ms
	 * tick while the other fake's close wrote its file out) */
	fprintf(f->meta, "start %d %llu\n", f->inst, (unsigned long long)atomic_load(&f->t_start));
	fflush(f->meta);
	while (atomic_load(&f->running)) {
		sink_to(f, consumed_at(f, now_raw()));
		struct timespec ts = { 0, 500000 };
		nanosleep(&ts, NULL);
	}
	return NULL;
}

static void instance_end(struct fake *f)
{
	if (f->thr_on) {
		uint64_t t = now_raw();
		atomic_store(&f->running, 0);
		pthread_join(f->thr, NULL);
		f->thr_on = 0;
		sink_to(f, consumed_at(f, t));
	}
	if (f->under_len) {
		fprintf(f->meta, "under %d %llu %llu\n", f->inst, (unsigned long long)f->under_start, (unsigned long long)f->under_len);
		f->under_len = 0;
	}
	if (f->raw) {
		fclose(f->raw);
		f->raw = NULL;
		if (f->lost)
			fprintf(f->meta, "lost %d %llu\n", f->inst, (unsigned long long)f->lost);
		fprintf(f->meta, "stop %d frames %llu underrun %llu\n", f->inst, (unsigned long long)f->out,
			(unsigned long long)f->underrun);
		fflush(f->meta);
	}
	atomic_store(&f->t_start, 0);
}

static int fk_start(snd_pcm_ioplug_t *io)
{
	struct fake *f = io->private_data;
	uint64_t t = now_raw();
	atomic_store(&f->t_start, t);
	atomic_store(&f->running, 1);
	f->thr_on = pthread_create(&f->thr, NULL, sink_thread, f) == 0;
	return 0;
}

static int fk_stop(snd_pcm_ioplug_t *io)
{
	instance_end(io->private_data);
	return 0;
}

static snd_pcm_sframes_t fk_pointer(snd_pcm_ioplug_t *io)
{
	struct fake *f = io->private_data;
	uint64_t p = consumed_at(f, now_raw());
	if (atomic_load(&f->t_start))
		p += f->fifo;
	return (snd_pcm_sframes_t)(p % f->boundary);
}

static snd_pcm_sframes_t fk_transfer(snd_pcm_ioplug_t *io, const snd_pcm_channel_area_t *areas,
				     snd_pcm_uframes_t offset, snd_pcm_uframes_t size)
{
	struct fake *f = io->private_data;
	snd_pcm_uframes_t a = io->appl_ptr;
	if (a >= f->appl_last)
		f->appl_abs += a - f->appl_last;
	else if (f->appl_last - a > f->boundary / 2)
		f->appl_abs += f->boundary - f->appl_last + a;
	else
		f->appl_abs -= f->appl_last - a; /* rewound */
	f->appl_last = a;
	uint64_t valid = atomic_load(&f->valid_end);
	/* the places from valid_end on (written here, or filled with silence up to appl) held
	 * frames priv_frames back; one the sink has not taken yet (the DMA read it long since)
	 * is lost to the reference. Below valid_end a place holds its own frame, rewritten (a
	 * rewind) */
	uint64_t end = f->appl_abs + size, keep = atomic_load(&f->out) + f->priv_frames;
	uint64_t from = valid > keep ? valid : keep;
	if (end > from)
		f->lost += end - from;
	if (f->appl_abs > valid) { /* forwarded over: silence */
		for (uint64_t k = valid; k < f->appl_abs; k++)
			memset(f->priv + (k % f->priv_frames) * f->fb, 0, f->fb);
		f->skip_from = valid;
		f->skip_to = f->appl_abs;
	}
	const uint8_t *src = (const uint8_t *)areas[0].addr + (areas[0].first + areas[0].step * offset) / 8;
	for (snd_pcm_uframes_t done = 0; done < size;) {
		uint64_t pos = (f->appl_abs + done) % f->priv_frames;
		uint64_t k = size - done;
		if (k > f->priv_frames - pos)
			k = f->priv_frames - pos;
		memcpy(f->priv + pos * f->fb, src + done * f->fb, k * f->fb);
		done += k;
	}
	atomic_store_explicit(&f->valid_end, f->appl_abs + size, memory_order_release);
	return size;
}

/* the fake is named in the environment variable's comma-separated list
 * (by its sink's last path element, the PCM's name in the rig) */
static int named_in(const struct fake *f, const char *var)
{
	const char *list = getenv(var), *name = strrchr(f->sink, '/');
	name = name ? name + 1 : f->sink;
	size_t n = strlen(name);
	for (const char *p = list; p && *p;) {
		const char *e = strchr(p, ',');
		size_t l = e ? (size_t)(e - p) : strlen(p);
		if (l == n && !strncmp(p, name, n))
			return 1;
		p = e ? e + 1 : NULL;
	}
	return 0;
}

/* sinks configured (hw_params) at least once in this process */
static pthread_mutex_t hw_seen_lock = PTHREAD_MUTEX_INITIALIZER;
static char hw_seen[8][200];

static int hw_was_set(const struct fake *f)
{
	int r = 0;
	pthread_mutex_lock(&hw_seen_lock);
	for (int k = 0; k < 8 && hw_seen[k][0]; k++)
		if (!strcmp(hw_seen[k], f->sink))
			r = 1;
	pthread_mutex_unlock(&hw_seen_lock);
	return r;
}

static void hw_set(const struct fake *f)
{
	pthread_mutex_lock(&hw_seen_lock);
	for (int k = 0; k < 8; k++) {
		if (!hw_seen[k][0]) {
			snprintf(hw_seen[k], sizeof(hw_seen[k]), "%s", f->sink);
			break;
		}
		if (!strcmp(hw_seen[k], f->sink))
			break;
	}
	pthread_mutex_unlock(&hw_seen_lock);
}

static int fk_hw_params(snd_pcm_ioplug_t *io, snd_pcm_hw_params_t *params)
{
	struct fake *f = io->private_data;
	(void)params;
	instance_end(f);
	hw_set(f);
	f->fb = snd_pcm_format_physical_width(io->format) / 8 * io->channels;
	free(f->priv);
	f->priv_frames = (uint64_t)io->rate * 2;
	f->priv = calloc(f->priv_frames, f->fb);
	return f->priv ? 0 : -ENOMEM;
}

static int fk_prepare(snd_pcm_ioplug_t *io)
{
	struct fake *f = io->private_data;
	instance_end(f);
	snd_pcm_sw_params_t *sw;
	snd_pcm_sw_params_alloca(&sw);
	snd_pcm_sw_params_current(io->pcm, sw);
	snd_pcm_sw_params_get_boundary(sw, &f->boundary);
	f->inst++;
	char path[256];
	snprintf(path, sizeof(path), "%s.%d.raw", f->sink, f->inst);
	f->raw = fopen(path, "w");
	if (!f->raw)
		return -errno;
	/* t: when the backend was prepared (opened), for its open-to-run time */
	fprintf(f->meta, "open %d rate %u ch %u fb %u ppm %.3f fifo %u t %llu\n", f->inst, io->rate, io->channels, f->fb, f->ppm,
		f->fifo, (unsigned long long)now_raw());
	fflush(f->meta);
	atomic_store(&f->out, 0);
	f->underrun = f->lost = 0;
	f->under_start = f->under_len = 0;
	f->appl_last = io->appl_ptr;
	f->appl_abs = 0;
	atomic_store(&f->valid_end, 0);
	return 0;
}

static int fk_close(snd_pcm_ioplug_t *io)
{
	struct fake *f = io->private_data;
	instance_end(f);
	if (f->meta)
		fclose(f->meta);
	free(f->priv);
	free(f);
	return 0;
}

static snd_pcm_chmap_query_t **fk_query_chmaps(snd_pcm_ioplug_t *io)
{
	struct fake *f = io->private_data;
	/* YFAKE_NO_CHMAPS: these offer none, ever (the AML SPDIF-B PCM: no
	 * channel map control). YFAKE_CHMAPS_AFTER_HW: these offer theirs once
	 * configured in this process (the AML TDM PCM: its control is created
	 * at the DAI's first prepare, and kept) */
	if (named_in(f, "YFAKE_NO_CHMAPS"))
		return NULL;
	if (named_in(f, "YFAKE_CHMAPS_AFTER_HW") && !hw_was_set(f))
		return NULL;
	static const unsigned m2[] = { SND_CHMAP_FL, SND_CHMAP_FR };
	static const unsigned m6[] = { SND_CHMAP_FL, SND_CHMAP_FR, SND_CHMAP_FC, SND_CHMAP_LFE, SND_CHMAP_SL, SND_CHMAP_SR };
	static const unsigned m8[] = { SND_CHMAP_FL, SND_CHMAP_FR, SND_CHMAP_FC, SND_CHMAP_LFE,
				       SND_CHMAP_SL, SND_CHMAP_SR, SND_CHMAP_RL, SND_CHMAP_RR };
	const unsigned *maps[] = { m2, m6, m8 };
	const unsigned ns[] = { 2, 6, 8 };
	/* YFAKE_CHMAPS_FILE: no maps until that file exists (a card whose maps
	 * appear later, e.g. from an HDMI sink's ELD) */
	const char *gate = getenv("YFAKE_CHMAPS_FILE");
	if (gate && access(gate, F_OK) != 0)
		return NULL;
	snd_pcm_chmap_query_t **q = calloc(4, sizeof(*q));
	int k = 0;
	for (int i = 0; i < 3; i++) {
		if (ns[i] > f->ch_max)
			continue;
		q[k] = malloc(sizeof(snd_pcm_chmap_query_t) + ns[i] * sizeof(unsigned));
		q[k]->type = SND_CHMAP_TYPE_FIXED;
		q[k]->map.channels = ns[i];
		memcpy(q[k]->map.pos, maps[i], ns[i] * sizeof(unsigned));
		k++;
	}
	return q;
}

static int fk_set_chmap(snd_pcm_ioplug_t *io, const snd_pcm_chmap_t *map)
{
	struct fake *f = io->private_data;
	/* what hw answers for a PCM with no channel map control */
	if (named_in(f, "YFAKE_NO_CHMAPS") || (named_in(f, "YFAKE_CHMAPS_AFTER_HW") && !hw_was_set(f))) {
		fprintf(f->meta, "refused-chmap %d ch %u\n", f->inst, map->channels);
		fflush(f->meta);
		return -ENXIO;
	}
	fprintf(f->meta, "chmap %d channels %u\n", f->inst, map->channels);
	fflush(f->meta);
	return 0;
}

/* snd_pcm_pause: the DMA stands where it is, what was written kept, and goes on from there */
static int fk_pause(snd_pcm_ioplug_t *io, int enable)
{
	struct fake *f = io->private_data;
	uint64_t t = now_raw();
	if (enable && !atomic_load(&f->paused_at)) {
		uint64_t k = consumed_at(f, t);
		atomic_store(&f->paused_at, t);
		fprintf(f->meta, "pause %d %llu %llu\n", f->inst, (unsigned long long)k, (unsigned long long)t);
		fflush(f->meta);
	} else if (!enable && atomic_load(&f->paused_at)) {
		uint64_t p = atomic_load(&f->paused_at);
		atomic_store(&f->t_start, atomic_load(&f->t_start) + (t - p));
		atomic_store(&f->paused_at, 0);
		fprintf(f->meta, "resume %d %llu\n", f->inst, (unsigned long long)t);
		fflush(f->meta);
	}
	return 0;
}

static const snd_pcm_ioplug_callback_t fk_cb = {
	.start = fk_start,
	.pause = fk_pause,
	.stop = fk_stop,
	.pointer = fk_pointer,
	.transfer = fk_transfer,
	.close = fk_close,
	.hw_params = fk_hw_params,
	.prepare = fk_prepare,
	.query_chmaps = fk_query_chmaps,
	.set_chmap = fk_set_chmap,
};

SND_PCM_PLUGIN_DEFINE_FUNC(yfake)
{
	snd_config_iterator_t i, next;
	struct fake *f = calloc(1, sizeof(*f));
	int err;
	(void)root;
	if (!f)
		return -ENOMEM;
	f->ch_max = 8;
	snd_config_for_each(i, next, conf) {
		snd_config_t *n = snd_config_iterator_entry(i);
		const char *id, *s;
		long v;
		double d;
		if (snd_config_get_id(n, &id) < 0)
			continue;
		if (!strcmp(id, "comment") || !strcmp(id, "type") || !strcmp(id, "hint"))
			continue;
		if (!strcmp(id, "sink") && snd_config_get_string(n, &s) == 0) {
			snprintf(f->sink, sizeof(f->sink), "%s", s);
			continue;
		}
		if (!strcmp(id, "ppm")) {
			if (snd_config_get_ireal(n, &d) == 0)
				f->ppm = d;
			continue;
		}
		if (!strcmp(id, "fifo_frames") && snd_config_get_integer(n, &v) == 0) {
			f->fifo = v;
			continue;
		}
		if (!strcmp(id, "ch_max") && snd_config_get_integer(n, &v) == 0) {
			f->ch_max = v;
			continue;
		}
		SNDERR("yfake: unknown field %s", id);
		free(f);
		return -EINVAL;
	}
	if (!f->sink[0] || stream != SND_PCM_STREAM_PLAYBACK) {
		free(f);
		return -EINVAL;
	}
	char path[256];
	snprintf(path, sizeof(path), "%s.meta", f->sink);
	f->meta = fopen(path, "a");
	if (!f->meta) {
		free(f);
		return -errno;
	}
	/* instance numbers continue across opens of the same sink */
	FILE *m = fopen(path, "r");
	if (m) {
		char line[256];
		int inst;
		while (fgets(line, sizeof(line), m))
			if (sscanf(line, "open %d", &inst) == 1 && inst > f->inst)
				f->inst = inst;
		fclose(m);
	}
	f->io.version = SND_PCM_IOPLUG_VERSION;
	f->io.name = "yacer fake backend";
	f->io.callback = &fk_cb;
	f->io.private_data = f;
	f->io.mmap_rw = 0;
	f->io.flags = SND_PCM_IOPLUG_FLAG_MONOTONIC | SND_PCM_IOPLUG_FLAG_BOUNDARY_WA;
	if ((err = snd_pcm_ioplug_create(&f->io, name, stream, mode)) < 0) {
		fclose(f->meta);
		free(f);
		return err;
	}
	static const unsigned acc[] = { SND_PCM_ACCESS_MMAP_INTERLEAVED, SND_PCM_ACCESS_RW_INTERLEAVED };
	static const unsigned fmt[] = { SND_PCM_FORMAT_S16_LE, SND_PCM_FORMAT_S24_LE, SND_PCM_FORMAT_S32_LE };
	static const unsigned rates[] = { 32000, 44100, 48000, 88200, 96000, 176400, 192000 };
	if ((err = snd_pcm_ioplug_set_param_list(&f->io, SND_PCM_IOPLUG_HW_ACCESS, 2, acc)) < 0 ||
	    (err = snd_pcm_ioplug_set_param_list(&f->io, SND_PCM_IOPLUG_HW_FORMAT, 3, fmt)) < 0 ||
	    (err = snd_pcm_ioplug_set_param_minmax(&f->io, SND_PCM_IOPLUG_HW_CHANNELS, 2, f->ch_max)) < 0 ||
	    (err = snd_pcm_ioplug_set_param_list(&f->io, SND_PCM_IOPLUG_HW_RATE, 7, rates)) < 0 ||
	    (err = snd_pcm_ioplug_set_param_minmax(&f->io, SND_PCM_IOPLUG_HW_PERIOD_BYTES, 64, 1024 * 1024)) < 0 ||
	    (err = snd_pcm_ioplug_set_param_minmax(&f->io, SND_PCM_IOPLUG_HW_PERIODS, 2, 64)) < 0 ||
	    (err = snd_pcm_ioplug_set_param_minmax(&f->io, SND_PCM_IOPLUG_HW_BUFFER_BYTES, 1024, 8 * 1024 * 1024)) < 0) {
		snd_pcm_ioplug_delete(&f->io);
		return err;
	}
	*pcmp = f->io.pcm;
	return 0;
}

SND_PCM_PLUGIN_SYMBOL(yfake);
