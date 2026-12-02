// SPDX-License-Identifier: GPL-2.0-or-later
/* yse-hints: what a player that lists ALSA devices the way Kodi does sees.
 *
 *   yse-hints                 the PCM name hints, one per line:
 *                             NAME <tab> DESC <tab> IOID ("\n" in DESC as "\\n")
 *   yse-hints --info NAME     NAME opened for playback: "card N", "name S",
 *                             "channels_max M"
 *
 * Kodi (CAESinkALSA::EnumerateDevice) names a PCM whose snd_pcm_info has a
 * card from the card's and the PCM's names, and one without a card (an
 * ioplug, so the engine's plugin) from its hint's DESC as it stands, both
 * lines of it; "default" gets the DESC of the "default" hint, and a default
 * of two channels is listed as "@" instead (ALSA's surround mangling). */
#include <alsa/asoundlib.h>
#include <stdio.h>
#include <string.h>

static void put(const char *s)
{
	for (; s && *s; s++) {
		if (*s == '\n')
			fputs("\\n", stdout);
		else
			putchar(*s);
	}
}

static int hints(void)
{
	void **h;
	if (snd_device_name_hint(-1, "pcm", &h) < 0)
		return 1;
	for (void **p = h; *p; p++) {
		char *name = snd_device_name_get_hint(*p, "NAME");
		char *desc = snd_device_name_get_hint(*p, "DESC");
		char *io = snd_device_name_get_hint(*p, "IOID");
		put(name);
		putchar('\t');
		put(desc);
		putchar('\t');
		put(io);
		putchar('\n');
		free(name);
		free(desc);
		free(io);
	}
	snd_device_name_free_hint(h);
	return 0;
}

static int info(const char *name)
{
	snd_pcm_t *pcm;
	int err = snd_pcm_open(&pcm, name, SND_PCM_STREAM_PLAYBACK, SND_PCM_NONBLOCK);
	if (err < 0) {
		fprintf(stderr, "%s: %s\n", name, snd_strerror(err));
		return 1;
	}
	snd_pcm_info_t *i;
	snd_pcm_info_alloca(&i);
	if ((err = snd_pcm_info(pcm, i)) < 0) {
		fprintf(stderr, "%s: info: %s\n", name, snd_strerror(err));
		snd_pcm_close(pcm);
		return 1;
	}
	snd_pcm_hw_params_t *hw;
	snd_pcm_hw_params_alloca(&hw);
	unsigned max = 0;
	if (snd_pcm_hw_params_any(pcm, hw) >= 0)
		snd_pcm_hw_params_get_channels_max(hw, &max);
	printf("card %d\nname %s\nchannels_max %u\n", snd_pcm_info_get_card(i), snd_pcm_info_get_name(i), max);
	snd_pcm_close(pcm);
	return 0;
}

int main(int argc, char **argv)
{
	if (argc == 1)
		return hints();
	if (argc == 3 && !strcmp(argv[1], "--info"))
		return info(argv[2]);
	fprintf(stderr, "usage: yse-hints [--info NAME]\n");
	return 2;
}
