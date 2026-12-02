// SPDX-License-Identifier: GPL-2.0-or-later
/* The AML card's route for a stream: which of the card's PCMs
 * carries it and how the HDMI TX is set for it. It is Kodi's own rule
 * (CAESinkALSA::EnumerateDevice and aml_configure_simple_control), the same
 * as core/src/route.rs; the plugin's direct fallback takes it from here, and
 * a test keeps the two equal (test/yse_route_table.c, core/tests/route_table.rs). */
#ifndef YSE_ROUTE_H
#define YSE_ROUTE_H

#include <errno.h>
#include <stdint.h>

#include "yse_shm.h"

enum yse_role { YSE_ROLE_HDMI = 0, YSE_ROLE_SURROUND71 = 1 };

/* Kodi's enum spdif_id (sound/soc/amlogic/auge/card.h) */
enum yse_source { YSE_SRC_SPDIF = 0, YSE_SRC_SPDIF_B = 1, YSE_SRC_TDM_A = 2, YSE_SRC_TDM_B = 3, YSE_SRC_TDM_C = 4 };

/* SoC family ids as Kodi's AMLUtils.h has them */
#define YSE_FAMILY_T7 0x36u
#define YSE_FAMILY_S5 0x3Eu

struct yse_route {
	int role;
	int source;
	uint32_t codec;
};

/* the card controls Kodi's pre-open step sets, in order: the source, then the codec on each */
#define YSE_ROUTE_CONTROLS 4
static const char *const yse_route_control[YSE_ROUTE_CONTROLS] = {
	"HDMITX Audio Source Select", "Audio spdif_b format", "Audio I2S to HDMITX Format", "Audio spdif format",
};

static inline uint32_t yse_route_control_value(const struct yse_route *r, int k)
{
	return k == 0 ? (uint32_t)r->source : r->codec;
}

/* 0, or -EINVAL for a bitstream whose codec is not known */
static inline int yse_route_of(uint32_t family, int iec, uint32_t codec, unsigned channels, struct yse_route *r)
{
	uint32_t c;
	if (iec) {
		if (codec == YSE_CODEC_UNKNOWN || codec >= YSE_CODEC_COUNT)
			return -EINVAL;
		c = codec;
	} else {
		c = channels > 2 ? YSE_CODEC_MULTI_CHANNEL_LPCM : YSE_CODEC_STEREO_PCM;
	}
	int hbr = c == YSE_CODEC_TRUEHD || c == YSE_CODEC_DTS_HD_MA;
	int splits = family >= YSE_FAMILY_S5 || family == YSE_FAMILY_T7;
	if (iec)
		r->role = splits && hbr ? YSE_ROLE_SURROUND71 : YSE_ROLE_HDMI;
	else
		r->role = channels > 2 ? YSE_ROLE_SURROUND71 : YSE_ROLE_HDMI;
	r->source = hbr && family >= YSE_FAMILY_S5 ? YSE_SRC_TDM_B : hbr && family == YSE_FAMILY_T7 ? YSE_SRC_TDM_C : YSE_SRC_SPDIF_B;
	r->codec = c;
	return 0;
}

#endif
