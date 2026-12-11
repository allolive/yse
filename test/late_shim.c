// SPDX-License-Identifier: GPL-2.0-or-later
/*
 * late_shim.so: LD_PRELOAD into the rig's processes (tests/late.rs), it makes
 * some calls late, as a process preempted under load is: the time between
 * what it read and what it does with it grows. Each named here sleeps that
 * long before (or, the core's tick, after) it goes through:
 *   YSE_LATE_REWIND_US  snd_pcm_rewind  (after snd_pcm_rewindable said how far)
 *   YSE_LATE_START_US   snd_pcm_start   (after the timeline said running)
 *   YSE_LATE_WRITE_US   snd_pcm_writei  (the player's, after the delay it read)
 *   YSE_LATE_TICK_US    every YSE_LATE_TICK_EVERY-th tick of the core, or
 *                       once, at the core's first tick at or after the
 *                       CLOCK_MONOTONIC_RAW ns written in YSE_LATE_TICK_AT_FILE
 *                       (said on stderr: when, and how late it woke)
 *   YSE_LATE_HOLDER_TICK_US  every YSE_LATE_HOLDER_TICK_EVERY-th poll of the
 *                       holder (its loop's wait, and the core reap's inside a
 *                       tick), after it returns; YSE_LATE_HOLDER_TICK_UNTIL:
 *                       only among its first that many polls
 *   YSE_LATE_DISK_FLUSH_US  fflush of a file on a disk (not tmpfs), in the
 *                       test client only (the player and the plugin in it)
 *   YSE_LATE_PLUGIN_CLOCK_US  every CLOCK_MONOTONIC_RAW read the plugin
 *                       (pcm_yse) makes, after it is read: the player
 *                       preempted between the instant it read and what it
 *                       does with it
 */
#define _GNU_SOURCE
#include <alsa/asoundlib.h>
#include <dlfcn.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <sys/stat.h>
#include <sys/vfs.h>
#include <linux/magic.h>

/* this process is the named program (its comm, as /proc says it) */
static int is_prog(const char *name)
{
	char comm[32] = "";
	FILE *f = fopen("/proc/self/comm", "r");
	if (f) {
		if (!fgets(comm, sizeof(comm), f))
			comm[0] = 0;
		fclose(f);
	}
	return !strncmp(comm, name, strlen(name));
}

static void late(const char *var)
{
	const char *v = getenv(var);
	long us = v ? atol(v) : 0;
	if (us > 0) {
		struct timespec ts = { us / 1000000, (us % 1000000) * 1000 };
		nanosleep(&ts, NULL);
	}
}

snd_pcm_sframes_t snd_pcm_rewind(snd_pcm_t *p, snd_pcm_uframes_t frames)
{
	static snd_pcm_sframes_t (*real)(snd_pcm_t *, snd_pcm_uframes_t);
	if (!real)
		real = dlsym(RTLD_NEXT, "snd_pcm_rewind");
	late("YSE_LATE_REWIND_US");
	return real(p, frames);
}

int snd_pcm_start(snd_pcm_t *p)
{
	static int (*real)(snd_pcm_t *);
	if (!real)
		real = dlsym(RTLD_NEXT, "snd_pcm_start");
	late("YSE_LATE_START_US");
	return real(p);
}

/* YSE_LATE_WRITE_US: the player's write (snd_pcm_writei), after the delay
 * it read, comes that much later: a player preempted between the two */
snd_pcm_sframes_t snd_pcm_writei(snd_pcm_t *p, const void *buf, snd_pcm_uframes_t n)
{
	static snd_pcm_sframes_t (*real)(snd_pcm_t *, const void *, snd_pcm_uframes_t);
	if (!real)
		real = dlsym(RTLD_NEXT, "snd_pcm_writei");
	late("YSE_LATE_WRITE_US");
	return real(p, buf, n);
}

/* YSE_LATE_PLUGIN_CLOCK_US: a CLOCK_MONOTONIC_RAW read the plugin makes (its
 * caller in libasound_module_pcm_yse.so) returns that much after the instant
 * it gives: whatever the plugin works out from that instant and another read
 * after it (a told delay and the instant a placement is for) is that far apart */
int clock_gettime(clockid_t clk, struct timespec *ts)
{
	static int (*real)(clockid_t, struct timespec *);
	if (!real)
		real = dlsym(RTLD_NEXT, "clock_gettime");
	int r = real(clk, ts);
	if (clk == CLOCK_MONOTONIC_RAW && getenv("YSE_LATE_PLUGIN_CLOCK_US")) {
		Dl_info i;
		if (dladdr(__builtin_return_address(0), &i) && i.dli_fname && strstr(i.dli_fname, "pcm_yse"))
			late("YSE_LATE_PLUGIN_CLOCK_US");
	}
	return r;
}

/* YSE_LATE_TICK_US, YSE_LATE_TICK_EVERY: every EVERY-th absolute sleep of
 * the core's tick (clock_nanosleep TIMER_ABSTIME, in yse-core only) wakes
 * that much late: a core tick preempted under load */
static long long raw_ns(void)
{
	struct timespec t;
	clock_gettime(CLOCK_MONOTONIC_RAW, &t);
	return t.tv_sec * 1000000000LL + t.tv_nsec;
}

/* YSE_LATE_TICK_AT_FILE: the tick to make late once, by an instant the test
 * writes there when it knows it (the file read each tick until it says one) */
static int late_once(void)
{
	static long long at = -1;
	static int done;
	const char *path = getenv("YSE_LATE_TICK_AT_FILE");
	if (!path || done)
		return 0;
	if (at < 0) {
		FILE *f = fopen(path, "r");
		if (!f)
			return 0;
		if (fscanf(f, "%lld", &at) != 1)
			at = -1;
		fclose(f);
		if (at < 0)
			return 0;
	}
	long long now = raw_ns();
	if (now < at)
		return 0;
	done = 1;
	late("YSE_LATE_TICK_US");
	fprintf(stderr, "late_shim: a core tick woke at %lld ns (CLOCK_MONOTONIC_RAW), held %lld us\n", now,
		(raw_ns() - now) / 1000);
	return 1;
}

int clock_nanosleep(clockid_t clk, int flags, const struct timespec *req, struct timespec *rem)
{
	static int (*real)(clockid_t, int, const struct timespec *, struct timespec *);
	static int is_core = -1;
	static unsigned long n;
	if (!real)
		real = dlsym(RTLD_NEXT, "clock_nanosleep");
	int r = real(clk, flags, req, rem);
	if (is_core < 0)
		is_core = is_prog("yse-core");
	if (!is_core || !(flags & TIMER_ABSTIME) || late_once())
		return r;
	const char *e = getenv("YSE_LATE_TICK_EVERY");
	if (e && atol(e) > 0 && ++n % (unsigned long)atol(e) == 0)
		late("YSE_LATE_TICK_US");
	return r;
}

/* YSE_LATE_DISK_FLUSH_US: in the test client, an fflush of a stream on a
 * regular file that is not on tmpfs sleeps that long first: the write of a
 * line on a loaded disk (an append and fflush on this host's ext4 at
 * SCHED_RR 1 blocked 32 ms in the kernel, on tmpfs 0.01 ms at most). The
 * plugin's trace flushes each poll's line on the player's thread, between
 * the poll that found room and the write */
int fflush(FILE *s)
{
	static int (*real)(FILE *);
	static int is_client = -1;
	if (!real)
		real = dlsym(RTLD_NEXT, "fflush");
	if (is_client < 0)
		is_client = is_prog("yse-kodi-clien");
	struct stat st;
	struct statfs sf;
	if (is_client && s && fstat(fileno(s), &st) == 0 && S_ISREG(st.st_mode) && fstatfs(fileno(s), &sf) == 0 &&
	    sf.f_type != TMPFS_MAGIC)
		late("YSE_LATE_DISK_FLUSH_US");
	return real(s);
}

/* YSE_LATE_HOLDER_TICK_US, YSE_LATE_HOLDER_TICK_EVERY: every EVERY-th poll of
 * the holder's loop (yse-holder only) returns that much late: a holder tick
 * held off under load (the box: 3.9 and 4.1 ms under a 3D film's decode) */
int poll(struct pollfd *fds, nfds_t nfds, int timeout)
{
	static int (*real)(struct pollfd *, nfds_t, int);
	static int is_holder = -1;
	static unsigned long n;
	if (!real)
		real = dlsym(RTLD_NEXT, "poll");
	int r = real(fds, nfds, timeout);
	if (is_holder < 0)
		is_holder = is_prog("yse-holder");
	const char *e = getenv("YSE_LATE_HOLDER_TICK_EVERY");
	const char *u = getenv("YSE_LATE_HOLDER_TICK_UNTIL"); /* only the first this many polls */
	if (is_holder && e && atol(e) > 0 && ++n % (unsigned long)atol(e) == 0 && (!u || n <= (unsigned long)atol(u)))
		late("YSE_LATE_HOLDER_TICK_US");
	return r;
}

/* the holder built with _FORTIFY_SOURCE calls poll through its checked entry */
int __poll_chk(struct pollfd *fds, nfds_t nfds, int timeout, size_t fdslen)
{
	(void)fdslen;
	return poll(fds, nfds, timeout);
}
