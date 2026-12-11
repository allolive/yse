// SPDX-License-Identifier: GPL-2.0-or-later
/* yse-end: a client that ends its stream, for the told delay and the drain
 * past its last frame.
 *
 *   yse-end --out PCM --end delay|drain [--sock @S] [--bye] [--seconds S]
 *           [--log FILE]
 *
 * --sock: a renderer first (HELLO on the core's renderer socket, Virtual
 * Sound On), so PCM can be its output (role "render"); --bye: a BYE once the
 * stream is played (Virtual Sound Off), before the end. The PCM is opened as
 * a renderer opens its output: FLOAT, non-blocking, period 256, buffer 8192,
 * start at 2048, stop at the buffer (an underrun stops it, as ALSA's
 * default), silence size the boundary. It is kept ~2048 frames ahead for S
 * seconds (1), then nothing more is written, and:
 * the delay is read once (before the BYE), then
 *   delay: snd_pcm_delay is read every 5 ms until 100 ms past the end that
 *          first read told;
 *   drain: snd_pcm_drain, blocking.
 * Log lines, instants in ms since the end:
 *   end queued Q written W            the delay told at the last write, frames written
 *   poll T0 T1 RC VALUE STATE         a delay read between T0 and T1, its return and value
 *   drain T0 T1 RC STATE              the drain, called at T0 and back at T1
 */
#define _GNU_SOURCE
#include <alsa/asoundlib.h>
#include <math.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>
#include "yse_shm.h"

static double now_ms(void)
{
	struct timespec ts;
	clock_gettime(CLOCK_MONOTONIC_RAW, &ts);
	return ts.tv_sec * 1e3 + ts.tv_nsec / 1e6;
}

/* one delay read, logged with the instants around it (ms since the end); the
 * end it tells (ms), or the read's own instant when it tells none */
static double poll_delay(snd_pcm_t *pcm, FILE *lg, double te)
{
	snd_pcm_sframes_t d = 0;
	double tb = now_ms() - te;
	int r = snd_pcm_delay(pcm, &d);
	double ta = now_ms() - te;
	fprintf(lg, "poll %.3f %.3f %d %ld %s\n", tb, ta, r, (long)d, snd_pcm_state_name(snd_pcm_state(pcm)));
	return r == 0 && d > 0 ? ta + d * 1e3 / 48000 : ta;
}

static int renderer_hello(const char *path)
{
	int s = socket(AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC, 0);
	struct sockaddr_un sa = { .sun_family = AF_UNIX };
	size_t n = strlen(path);
	if (s < 0 || n >= sizeof(sa.sun_path))
		return -1;
	memcpy(sa.sun_path, path, n);
	socklen_t len = sizeof(sa);
	if (path[0] == '@') {
		sa.sun_path[0] = 0;
		len = offsetof(struct sockaddr_un, sun_path) + n;
	}
	for (int t = 0; connect(s, (struct sockaddr *)&sa, len) < 0; t++) {
		if (t > 200) {
			close(s);
			return -1;
		}
		usleep(10000);
	}
	struct yse_rmsg h = { .type = YSE_RMSG_HELLO, .proto = YSE_PROTO, .flags = YSE_RFLAG_PAUSES, .lead_ns = 10000000,
			      .declared_ns = 20000000 };
	if (send(s, &h, sizeof(h), MSG_NOSIGNAL) != sizeof(h)) {
		close(s);
		return -1;
	}
	return s;
}

/* the rig makes this process real-time once spawned and says so with a file
 * (YSE_RIG_GO): nothing is opened before */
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
	const char *sock_path = NULL, *out = NULL, *end = "delay", *log_path = NULL;
	int bye = 0;
	double seconds = 1.0;
	for (int i = 1; i < argc; i++) {
		const char *a = argv[i], *v = i + 1 < argc ? argv[i + 1] : NULL;
		if (!strcmp(a, "--bye")) {
			bye = 1;
			continue;
		}
		if (!v) {
			fprintf(stderr, "%s: a value\n", a);
			return 2;
		}
		if (!strcmp(a, "--sock")) sock_path = v;
		else if (!strcmp(a, "--out")) out = v;
		else if (!strcmp(a, "--end")) end = v;
		else if (!strcmp(a, "--seconds")) seconds = atof(v);
		else if (!strcmp(a, "--log")) log_path = v;
		else {
			fprintf(stderr, "unknown %s\n", a);
			return 2;
		}
		i++;
	}
	if (!out || (strcmp(end, "delay") && strcmp(end, "drain")) || (bye && !sock_path)) {
		fprintf(stderr, "usage: yse-end --out PCM --end delay|drain [--sock @S [--bye]] [--seconds S] [--log FILE]\n");
		return 2;
	}
	FILE *lg = log_path ? fopen(log_path, "w") : stdout;
	if (!lg)
		return 1;
	int sock = -1;
	if (sock_path) {
		if ((sock = renderer_hello(sock_path)) < 0) {
			fprintf(lg, "error renderer socket\n");
			return 1;
		}
		usleep(100000);
	}

	snd_pcm_t *pcm;
	int err = snd_pcm_open(&pcm, out, SND_PCM_STREAM_PLAYBACK, SND_PCM_NONBLOCK);
	if (err < 0) {
		fprintf(lg, "error open %s\n", snd_strerror(err));
		return 1;
	}
	snd_pcm_hw_params_t *hw;
	snd_pcm_hw_params_alloca(&hw);
	snd_pcm_uframes_t period = 256, buffer = 8192;
	int dir = 0;
	snd_pcm_hw_params_any(pcm, hw);
	snd_pcm_hw_params_set_access(pcm, hw, SND_PCM_ACCESS_RW_INTERLEAVED);
	snd_pcm_hw_params_set_format(pcm, hw, SND_PCM_FORMAT_FLOAT_LE);
	snd_pcm_hw_params_set_channels(pcm, hw, 2);
	snd_pcm_hw_params_set_rate(pcm, hw, 48000, 0);
	snd_pcm_hw_params_set_period_size_near(pcm, hw, &period, &dir);
	snd_pcm_hw_params_set_buffer_size_near(pcm, hw, &buffer);
	if ((err = snd_pcm_hw_params(pcm, hw)) < 0) {
		fprintf(lg, "error hw_params %s\n", snd_strerror(err));
		return 1;
	}
	snd_pcm_sw_params_t *sw;
	snd_pcm_sw_params_alloca(&sw);
	snd_pcm_sw_params_current(pcm, sw);
	snd_pcm_uframes_t boundary;
	snd_pcm_sw_params_get_boundary(sw, &boundary);
	snd_pcm_sw_params_set_start_threshold(pcm, sw, 2048);
	snd_pcm_sw_params_set_stop_threshold(pcm, sw, buffer);
	snd_pcm_sw_params_set_avail_min(pcm, sw, period);
	snd_pcm_sw_params_set_silence_threshold(pcm, sw, 0);
	snd_pcm_sw_params_set_silence_size(pcm, sw, boundary);
	if ((err = snd_pcm_sw_params(pcm, sw)) < 0) {
		fprintf(lg, "error sw_params %s\n", snd_strerror(err));
		return 1;
	}
	snd_pcm_prepare(pcm);

	float blk[512 * 2];
	double ph = 0, t0 = now_ms();
	long written = 0;
	snd_pcm_sframes_t queued = 0;
	while (now_ms() - t0 < seconds * 1e3) {
		snd_pcm_sframes_t d = 0;
		if (snd_pcm_delay(pcm, &d) < 0 || d < 2048) {
			for (int i = 0; i < 512; i++) {
				float v = 0.01f * sinf(ph);
				ph += 2 * M_PI * 440 / 48000;
				blk[2 * i] = blk[2 * i + 1] = v;
			}
			snd_pcm_sframes_t w = snd_pcm_writei(pcm, blk, 512);
			if (w == -EPIPE || w == -ESTRPIPE)
				snd_pcm_recover(pcm, w, 1);
			else if (w > 0) {
				written += w;
				if (snd_pcm_delay(pcm, &d) == 0)
					queued = d;
			}
		}
		usleep(2000);
	}
	fprintf(lg, "end queued %ld written %ld\n", (long)queued, written);
	double te = now_ms();
	/* where the end is, as the delay tells it, before the BYE */
	double until = poll_delay(pcm, lg, te) + 100;
	if (bye) {
		struct yse_rmsg b = { .type = YSE_RMSG_BYE, .proto = YSE_PROTO };
		send(sock, &b, sizeof(b), MSG_NOSIGNAL);
	}
	if (!strcmp(end, "delay")) {
		while (now_ms() - te <= until) {
			usleep(5000);
			poll_delay(pcm, lg, te);
		}
	} else {
		snd_pcm_nonblock(pcm, 0);
		double tb = now_ms() - te;
		err = snd_pcm_drain(pcm);
		fprintf(lg, "drain %.3f %.3f %d %s\n", tb, now_ms() - te, err, snd_pcm_state_name(snd_pcm_state(pcm)));
	}
	snd_pcm_close(pcm);
	fflush(lg);
	if (sock >= 0) {
		usleep(200000);
		close(sock);
	}
	return 0;
}
