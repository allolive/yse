# SPDX-License-Identifier: GPL-2.0-or-later
# The sync engine's C parts: the ALSA plugin (loaded by the player), the
# holder (a daemon), and the off-box test tools.
#
# A Makefile rather than a cargo build script: the plugin is an alsa-lib
# module and the holder a separate daemon; both are cross-built by
# yacer's yse package with its toolchain (make CC=... ALSA_CFLAGS=...),
# independently of the Rust core.
#
#   make                         plugin + holder into build/
#   make test-tools              also the fake backend and control, the Kodi-pattern client, the layout printer,
#                                the device-hint lister, the stream-end client
#   make ALSA_CFLAGS=-I<dir>     alsa headers outside the system include path

CC ?= cc
O ?= build
ALSA_CFLAGS ?= $(shell pkg-config --cflags alsa 2>/dev/null)
ALSA_LIBS ?= $(shell pkg-config --libs alsa 2>/dev/null || echo -l:libasound.so.2)
CFLAGS ?= -O2 -g
WARN = -Wall -Wextra -Werror=implicit-function-declaration -Wno-unused-parameter
CPPFLAGS += -Iinclude $(ALSA_CFLAGS)
ALL_CFLAGS = -std=gnu11 $(WARN) $(CFLAGS)

PLUGIN = $(O)/libasound_module_pcm_yse.so
HOLDER = $(O)/yse-holder
FAKE = $(O)/libasound_module_pcm_yfake.so
CFAKE = $(O)/libasound_module_ctl_yfake.so
CLIENT = $(O)/yse-kodi-client
LAYOUT = $(O)/yse-layout
RTABLE = $(O)/yse-route-table
RSTUB = $(O)/yse-render-stub
HINTS = $(O)/yse-hints
SYNCSHIM = $(O)/hw_sync_shim.so
LATESHIM = $(O)/late_shim.so
END = $(O)/yse-end

all: $(PLUGIN) $(HOLDER)
test-tools: all $(FAKE) $(CFAKE) $(CLIENT) $(LAYOUT) $(RTABLE) $(RSTUB) $(HINTS) $(SYNCSHIM) $(LATESHIM) $(END)

$(O):
	mkdir -p $(O)

$(PLUGIN): plugin/pcm_yse.c include/yse_shm.h include/yse_route.h include/yse_card.h | $(O)
	$(CC) $(CPPFLAGS) $(ALL_CFLAGS) -fPIC -DPIC -shared -o $@ $< $(ALSA_LIBS)

$(HOLDER): holder/yse_holder.c include/yse_shm.h include/yse_card.h | $(O)
	$(CC) $(CPPFLAGS) $(ALL_CFLAGS) -o $@ $< $(ALSA_LIBS) -lm -lpthread

$(FAKE): test/pcm_yfake.c | $(O)
	$(CC) $(CPPFLAGS) $(ALL_CFLAGS) -fPIC -DPIC -shared -o $@ $< $(ALSA_LIBS) -lpthread

$(CFAKE): test/ctl_yfake.c include/yse_shm.h | $(O)
	$(CC) $(CPPFLAGS) $(ALL_CFLAGS) -fPIC -DPIC -shared -o $@ $< $(ALSA_LIBS)

$(CLIENT): test/yse_kodi_client.c include/yse_shm.h | $(O)
	$(CC) $(CPPFLAGS) $(ALL_CFLAGS) -o $@ $< $(ALSA_LIBS) -lm

$(RSTUB): test/yse_render_stub.c include/yse_shm.h | $(O)
	$(CC) $(CPPFLAGS) $(ALL_CFLAGS) -o $@ $< $(ALSA_LIBS) -lm

$(END): test/yse_end.c include/yse_shm.h | $(O)
	$(CC) $(CPPFLAGS) $(ALL_CFLAGS) -o $@ $< $(ALSA_LIBS) -lm

$(HINTS): test/yse_hints.c | $(O)
	$(CC) $(CPPFLAGS) $(ALL_CFLAGS) -o $@ $< $(ALSA_LIBS)

$(SYNCSHIM): test/hw_sync_shim.c | $(O)
	$(CC) $(CPPFLAGS) $(ALL_CFLAGS) -shared -fPIC -o $@ $< -ldl

$(LATESHIM): test/late_shim.c | $(O)
	$(CC) $(CPPFLAGS) $(ALL_CFLAGS) -shared -fPIC -o $@ $< -ldl

$(LAYOUT): test/yse_layout.c include/yse_shm.h | $(O)
	$(CC) $(CPPFLAGS) $(ALL_CFLAGS) -o $@ $<

$(RTABLE): test/yse_route_table.c include/yse_route.h include/yse_shm.h | $(O)
	$(CC) $(CPPFLAGS) $(ALL_CFLAGS) -o $@ $<

# reference pause chunks from Kodi's own packer (KODI_SRC = a Kodi tree's xbmc/)
KODI_SRC ?=
$(O)/kodi-pause-ref: test/kodi_pause_ref.cpp | $(O)
	@test -n "$(KODI_SRC)" || { echo "kodi-pause-ref: set KODI_SRC to a Kodi tree's xbmc/ directory" >&2; exit 1; }
	$(CXX) -O1 -I$(KODI_SRC) -I$(KODI_SRC)/.. -o $@ $<
kodi-pause-ref: $(O)/kodi-pause-ref

clean:
	rm -rf $(O)

.PHONY: all test-tools clean kodi-pause-ref
