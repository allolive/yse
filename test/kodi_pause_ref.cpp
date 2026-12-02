// SPDX-License-Identifier: GPL-2.0-or-later
// Reference pause chunks from Kodi's own packer: CAEPackIEC61937::PackPause
// (xbmc/cores/AudioEngine/Utils/AEPackIEC61937.cpp, compiled in as is).
// The parameters are those CAEBitstreamPacker::PackPause passes
// (AEBitstreamPacker.cpp: rep 4 for TrueHD and E-AC-3, else 3; channels from
// GetOutputChannelMap; rate from GetOutputRate; encodedRate = m_sampleRate)
// for millis = (int)CAEStreamInfo::GetDuration() (ActiveAESink.cpp:1071,
// pause_burst_ms is an int). Prints one line per case:
//   <name> <codec rate> <bytes> <crc32>
// make kodi-pause-ref KODI_SRC=<kodi>/xbmc && build/kodi-pause-ref > test/data/kodi_pause.txt
#include "cores/AudioEngine/Utils/AEPackIEC61937.cpp"
#include <cstdio>
#include <vector>

static uint32_t crc32(const uint8_t *p, size_t n)
{
	uint32_t c = 0xffffffffu;
	while (n--) {
		c ^= *p++;
		for (int k = 0; k < 8; k++)
			c = c & 1 ? 0xEDB88320u ^ (c >> 1) : c >> 1;
	}
	return ~c;
}

struct Case {
	const char *name;
	unsigned channels, rep;
	unsigned (*out_rate)(unsigned sr);
	double (*duration_ms)(unsigned sr);
};

static unsigned same(unsigned sr) { return sr; }
static unsigned x4(unsigned sr) { return sr * 4; }
static unsigned thd(unsigned sr) { return sr == 48000 || sr == 96000 || sr == 192000 ? 192000 : 176400; }
static unsigned hd(unsigned) { return 192000; }
static double d_ac3(unsigned sr) { return 1536.0 / sr * 1000; }
static double d_eac3(unsigned sr) { return 6144.0 / sr / 4 * 1000; }
static double d_thd(unsigned sr) { return 3840.0 / thd(sr) * 1000; }
static double d_512(unsigned sr) { return 512.0 / sr * 1000; }
static double d_1024(unsigned sr) { return 1024.0 / sr * 1000; }
static double d_2048(unsigned sr) { return 2048.0 / sr * 1000; }

int main()
{
	const Case cases[] = {
		{ "ac3", 2, 3, same, d_ac3 },       { "eac3", 2, 4, x4, d_eac3 },      { "truehd", 8, 4, thd, d_thd },
		{ "dts512", 2, 3, same, d_512 },    { "dts1024", 2, 3, same, d_1024 }, { "dts2048", 2, 3, same, d_2048 },
		{ "dtshd", 2, 3, hd, d_512 },       { "dtshd_ma", 8, 3, hd, d_512 },
	};
	const unsigned rates[] = { 32000, 44100, 48000, 88200, 96000, 176400, 192000 };
	std::vector<uint8_t> buf(MAX_IEC61937_PACKET * 2);
	for (const Case &c : cases)
		for (unsigned sr : rates) {
			if (c.out_rate(sr) > 192000)
				continue;
			int millis = (int)c.duration_ms(sr);
			std::fill(buf.begin(), buf.end(), 0xAA);
			int n = CAEPackIEC61937::PackPause(buf.data(), millis, c.channels * 2, c.out_rate(sr), c.rep, sr);
			printf("%s %u %d %08x\n", c.name, sr, n, n > 0 ? crc32(buf.data(), n) : 0);
		}
	return 0;
}
