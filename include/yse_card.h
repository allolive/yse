// SPDX-License-Identifier: GPL-2.0-or-later
/* The AML card, as the holder and the plugin's direct fallback find and set
 * it. Static helpers over alsa-lib; include once per program. */
#ifndef YSE_CARD_H
#define YSE_CARD_H

#include <alsa/asoundlib.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "yse_shm.h"

/* the AML card's id: the card whose id names the auge driver, as the player
 * recognises it (Kodi's GetAMLDeviceType matches "AUGESOUND") */
static inline int yse_aml_card_id(char *id, size_t n)
{
	int card = -1;
	while (snd_card_next(&card) == 0 && card >= 0) {
		char hwn[16];
		snprintf(hwn, sizeof(hwn), "hw:%d", card);
		snd_ctl_t *ctl;
		if (snd_ctl_open(&ctl, hwn, SND_CTL_NONBLOCK) < 0)
			continue;
		snd_ctl_card_info_t *ci;
		snd_ctl_card_info_alloca(&ci);
		int ok = snd_ctl_card_info(ctl, ci) == 0 && strstr(snd_ctl_card_info_get_id(ci), "AUGESOUND");
		if (ok)
			snprintf(id, n, "%s", snd_ctl_card_info_get_id(ci));
		snd_ctl_close(ctl);
		if (ok)
			return 0;
	}
	return -ENODEV;
}

/* Kodi's aml_get_cpufamily_id: /proc/cpuinfo's Serial, its first byte in hex */
static inline uint32_t yse_soc_family(void)
{
	FILE *f = fopen("/proc/cpuinfo", "r");
	char line[256];
	uint32_t id = 0;
	if (!f)
		return 0;
	while (fgets(line, sizeof(line), f)) {
		char *c = strchr(line, ':');
		if (strncmp(line, "Serial", 6) || !c)
			continue;
		c++;
		while (*c == ' ' || *c == '\t')
			c++;
		char hex[3] = { c[0], c[1], 0 };
		id = (uint32_t)strtoul(hex, NULL, 16);
		break;
	}
	fclose(f);
	return id;
}

/* the codec names Kodi's AMLCodecToStr gives, in IEC958_mode_codec order */
static const char *const yse_codec_names[YSE_CODEC_COUNT] = {
	"2 CH PCM", "DTS RAW Mode", "Dolby Digital", "DTS", "DD+", "DTS-HD", "8 CH PCM", "TrueHD", "DTS-HD MA", "HIGH_SR_Stereo_PCM",
};

/* set an enumerated mixer control on an open card: 0 or the error */
static inline int yse_set_enum(snd_ctl_t *ctl, const char *name, unsigned value)
{
	snd_ctl_elem_value_t *v;
	snd_ctl_elem_value_alloca(&v);
	snd_ctl_elem_value_set_interface(v, SND_CTL_ELEM_IFACE_MIXER);
	snd_ctl_elem_value_set_name(v, name);
	snd_ctl_elem_value_set_enumerated(v, 0, value);
	return snd_ctl_elem_write(ctl, v);
}

#endif
