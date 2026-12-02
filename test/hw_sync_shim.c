// SPDX-License-Identifier: GPL-2.0-or-later
/*
 * hw_sync_shim.so: LD_PRELOAD into the holder, it gives the rig's backends
 * the pointer contract of a kernel PCM whose status is not mmapped (the AML
 * card on the box: alsa-lib keeps the pointer in a SYNC_PTR copy). There,
 * snd_pcm_mmap_begin() offers the room as of the last pointer sync - an
 * snd_pcm_avail_update(), snd_pcm_avail(), snd_pcm_hwsync(), snd_pcm_delay(),
 * a rewind or forward or their queries - and snd_pcm_status() syncs nothing
 * it uses. The rig's fake is an ioplug, whose status syncs the pointer
 * mmap_begin reads, so a holder that never synced before writing worked in
 * the rig and on the box wrote only once the DMA had run dry (an underrun
 * every 18 ms in AC-3 passthrough, build 7). Here mmap_begin offers at most
 * what the last sync showed, less what was committed since.
 */
#define _GNU_SOURCE
#include <alsa/asoundlib.h>
#include <dlfcn.h>
#include <stdint.h>

#define SLOTS 8
static struct {
	snd_pcm_t *pcm;
	snd_pcm_sframes_t room; /* at the last sync, less commits since */
} slot[SLOTS];

static int find(snd_pcm_t *p, int make)
{
	for (int i = 0; i < SLOTS; i++)
		if (slot[i].pcm == p)
			return i;
	if (!make)
		return -1;
	for (int i = 0; i < SLOTS; i++)
		if (!slot[i].pcm) {
			slot[i].pcm = p;
			slot[i].room = 0;
			return i;
		}
	return -1;
}

#define REAL(ret, name, ...) static ret (*real)(__VA_ARGS__); if (!real) real = dlsym(RTLD_NEXT, #name)

static void synced(snd_pcm_t *p)
{
	static snd_pcm_sframes_t (*real_avail)(snd_pcm_t *);
	if (!real_avail)
		real_avail = dlsym(RTLD_NEXT, "snd_pcm_avail_update");
	int i = find(p, 1);
	snd_pcm_sframes_t a = real_avail(p);
	if (i >= 0)
		slot[i].room = a < 0 ? 0 : a;
}

snd_pcm_sframes_t snd_pcm_avail_update(snd_pcm_t *p)
{
	REAL(snd_pcm_sframes_t, snd_pcm_avail_update, snd_pcm_t *);
	snd_pcm_sframes_t a = real(p);
	int i = find(p, 1);
	if (i >= 0)
		slot[i].room = a < 0 ? 0 : a;
	return a;
}

snd_pcm_sframes_t snd_pcm_avail(snd_pcm_t *p)
{
	REAL(snd_pcm_sframes_t, snd_pcm_avail, snd_pcm_t *);
	snd_pcm_sframes_t a = real(p);
	synced(p);
	return a;
}

int snd_pcm_hwsync(snd_pcm_t *p)
{
	REAL(int, snd_pcm_hwsync, snd_pcm_t *);
	int r = real(p);
	synced(p);
	return r;
}

int snd_pcm_delay(snd_pcm_t *p, snd_pcm_sframes_t *d)
{
	REAL(int, snd_pcm_delay, snd_pcm_t *, snd_pcm_sframes_t *);
	int r = real(p, d);
	synced(p);
	return r;
}

snd_pcm_sframes_t snd_pcm_rewindable(snd_pcm_t *p)
{
	REAL(snd_pcm_sframes_t, snd_pcm_rewindable, snd_pcm_t *);
	snd_pcm_sframes_t r = real(p);
	synced(p);
	return r;
}

snd_pcm_sframes_t snd_pcm_forwardable(snd_pcm_t *p)
{
	REAL(snd_pcm_sframes_t, snd_pcm_forwardable, snd_pcm_t *);
	snd_pcm_sframes_t r = real(p);
	synced(p);
	return r;
}

snd_pcm_sframes_t snd_pcm_rewind(snd_pcm_t *p, snd_pcm_uframes_t n)
{
	REAL(snd_pcm_sframes_t, snd_pcm_rewind, snd_pcm_t *, snd_pcm_uframes_t);
	snd_pcm_sframes_t r = real(p, n);
	synced(p);
	return r;
}

snd_pcm_sframes_t snd_pcm_forward(snd_pcm_t *p, snd_pcm_uframes_t n)
{
	REAL(snd_pcm_sframes_t, snd_pcm_forward, snd_pcm_t *, snd_pcm_uframes_t);
	snd_pcm_sframes_t r = real(p, n);
	synced(p);
	return r;
}

int snd_pcm_prepare(snd_pcm_t *p)
{
	REAL(int, snd_pcm_prepare, snd_pcm_t *);
	int r = real(p);
	synced(p);
	return r;
}

int snd_pcm_mmap_begin(snd_pcm_t *p, const snd_pcm_channel_area_t **areas, snd_pcm_uframes_t *offset, snd_pcm_uframes_t *frames)
{
	REAL(int, snd_pcm_mmap_begin, snd_pcm_t *, const snd_pcm_channel_area_t **, snd_pcm_uframes_t *, snd_pcm_uframes_t *);
	int i = find(p, 0);
	int r = real(p, areas, offset, frames);
	if (r == 0 && i >= 0 && (snd_pcm_sframes_t)*frames > slot[i].room)
		*frames = slot[i].room;
	return r;
}

snd_pcm_sframes_t snd_pcm_mmap_commit(snd_pcm_t *p, snd_pcm_uframes_t offset, snd_pcm_uframes_t frames)
{
	REAL(snd_pcm_sframes_t, snd_pcm_mmap_commit, snd_pcm_t *, snd_pcm_uframes_t, snd_pcm_uframes_t);
	snd_pcm_sframes_t r = real(p, offset, frames);
	int i = find(p, 0);
	if (r > 0 && i >= 0)
		slot[i].room = slot[i].room > r ? slot[i].room - r : 0;
	return r;
}

int snd_pcm_close(snd_pcm_t *p)
{
	REAL(int, snd_pcm_close, snd_pcm_t *);
	int i = find(p, 0);
	if (i >= 0)
		slot[i].pcm = NULL;
	return real(p);
}
