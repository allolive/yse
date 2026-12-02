// SPDX-License-Identifier: GPL-2.0-or-later
/* yse-route-table: the C route rule (yse_route.h) for every family, codec
 * and channel count the core's route.rs handles; core/tests/route_table.rs
 * holds the two equal. One line each: family iec codec channels role source codec */
#include <stdio.h>

#include "yse_route.h"

int main(void)
{
	static const unsigned fams[] = { 0x1F, 0x21, 0x22, 0x28, 0x29, 0x2B, 0x32, 0x36, 0x37, 0x3E, 0x46, 0x47, 0x48 };
	for (unsigned f = 0; f < sizeof(fams) / sizeof(fams[0]); f++) {
		for (unsigned c = 0; c < YSE_CODEC_COUNT; c++) {
			struct yse_route r;
			if (yse_route_of(fams[f], 1, c, 2, &r) == 0)
				printf("%u 1 %u 2 %d %d %u\n", fams[f], c, r.role, r.source, r.codec);
		}
		for (unsigned ch = 1; ch <= 8; ch++) {
			struct yse_route r;
			yse_route_of(fams[f], 0, YSE_CODEC_UNKNOWN, ch, &r);
			printf("%u 0 %u %u %d %d %u\n", fams[f], YSE_CODEC_UNKNOWN, ch, r.role, r.source, r.codec);
		}
	}
	return 0;
}
