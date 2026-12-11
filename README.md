# yse: the yacer sync engine

An ALSA device for the player that starts, pauses, seeks and stops sound in
step with the picture. On the box Kodi plays to it instead of the Amlogic
card's own PCMs; the engine puts what Kodi wrote on the card at the output
clock, answers `snd_pcm_delay()` from where the hardware actually is, and
lines the sound up with the picture Kodi reports. With Virtual Sound on it
also hands the stream to a renderer over the renderer link.

## How yacer uses it

yacer (github.com/allolive/yacer), a personal build based on CoreELEC for
Amlogic boxes, builds this repository as its `yse` package: every audio mode Kodi plays goes
through one ALSA device, `hdmi:CARD=YSE,DEV=0`, to the Amlogic card. The
package fetches a source release of this repository
(`https://github.com/allolive/yse/releases/download/yse-<ver>/yse-<ver>.tar.xz`,
`<ver>` the commit's 10-character short hash, its `PKG_VERSION`; the
tarball's sha256 is its `PKG_SHA256`), cross-builds the plugin and the
holder with `make CC=... ALSA_CFLAGS=...` and the core with
`cargo build --release --offline --locked` from the vendored crates, and
starts the holder and the core as systemd services.

## Parts

| Path | What | Runs as |
|---|---|---|
| `plugin/pcm_yse.c` | the ALSA ioplug PCM (`type yse`): the player's frames go into a ring the plugin owns; the delay is answered from the holder's timeline | inside the player |
| `holder/yse_holder.c` | owns the backend PCMs, writes them by mmap, publishes the timeline at the driver point; pads with silence or IEC pause bursts when nothing is there; keeps the output going if the core dies or hangs | `yse-holder`, SCHED_FIFO 10 |
| `core/` (Rust, `yse-core`) | routing to the card's PCMs (Kodi's own rule), whole-burst bitstream handling, the cuts at a flush or seek, the landing of the picture offset once per generation, the clock trim, the renderer link | `yse-core`, SCHED_FIFO 5 |
| `include/yse_shm.h` | the shared memory and socket protocol of all three; `core/src/shm.rs` is its Rust mirror | |
| `include/yse_route.h`, `include/yse_card.h` | the card's route for a stream, and finding and setting the card (plugin fallback and holder) | |
| `test/` | the off-box tools: a fake backend and control, a client that drives a PCM as Kodi does, a stand-in renderer, the layout and route-table printers, two `LD_PRELOAD` shims | |
| `core/tests/` | the test rig and its tests | |

## How it fits together

- **The stream page.** At each `hw_params` the plugin creates a memfd page
  (header, then the ring) and passes it to the holder over the holder's
  socket (`@yse-holder` by default), which passes it to the core. The holder
  publishes a timeline in it under a seqlock: the stream frame at the driver
  point, stamped on `CLOCK_MONOTONIC_RAW`, and the end of what is committed.
  The plugin's told delay is computed from it at every call
  (`yse_shm.h` gives the formula); it never fails and never goes below one
  period plus 2 ms.
- **The player page.** A file the player writes (default `/run/yse/page`,
  `struct yse_kpage`): flush and generation marks, the display mode, Kodi's
  audio delay setting, the frame on screen and the vblank it started at,
  Kodi's master clock, and a timed start request (un-pause, or a saved
  spot). The plugin reads the marks, the core lands the offset from the
  rest and writes its answer to a start request into `/run/yse/start`.
- **The session.** Created by the holder and mapped by the core; it lives
  as long as the holder, so a restarted core attaches to it as it is.
- **The renderer link (Virtual Sound).** A renderer connects
  to the core's socket (`@yse-render`): that is Virtual Sound On. For each
  player stream it gets a render ring holding what would have gone to the
  card, reads it up to what the core has released at the renderer's own
  output clock, and publishes when a frame leaves its output; the core tells
  the player its delay from that. A SET that moves the Virtual Sound offset
  re-lands each stream it plays at once (proto 5, `core/src/engine/reland.rs`):
  silence inserted or the player's next frames dropped after the ring's newest
  frame, 10 ms faded before, a record in the ring marking the frame; the
  player's delay does not move (the timeline's `hide_shift`). A renderer whose
  HELLO says `YSE_RFLAG_KEEPS` keeps its latency across a cut, PCM or bitstream: the
  core moves its release on by what the cut skips (`cut_skip`) and its fit with
  it, feeds the renderer silence while the player caches, and answers a timed
  start at once instead of measuring the renderer again. The core writes which bitstreams the
  renderer decodes to `/run/yse/renderer` for the player to read.
- **HDMI alongside the renderer.** A renderer whose output is not the HDMI
  (an analog, S/PDIF or USB output of its own) says in its HELLO or SET that
  the HDMI plays alongside it (`YSE_RFLAG_BESIDE`). The player is then offered
  the card's capabilities and told no codec in the renderer's file, so it
  sends what it sends with no renderer; each of its streams on the renderer
  route also plays on the card's PCM for its format, its channels where the
  card plays them, each frame at the instant the player was told plus the
  picture's δ (Virtual Sound's offset not in it), the clock trim following
  it where the renderer route does not use the trim, else (PCM) the copy
  read a little faster or slower (`core/src/resample.rs`). It joins and
  leaves faded (10 ms), the join once its tee (the player's frames as
  written, about a second more than the player's ring) is made off the
  core's tick, a tick or more after it is wanted; at Virtual Sound Off the stream takes the copy's
  backend and place over, no gap; without the flag nothing is written to
  the HDMI (`core/src/engine/beside.rs`).
- **No holder.** The plugin falls back to the card's own PCMs, routed by the
  same rule (`yse_route.h`).
- The core says `READY=1` to systemd once it advertises what the backends
  offer, so a player ordered after it names its device from the engine.

## The live re-land (proto 5)

A SET that moves the Virtual Sound offset while a stream plays on the renderer
route moves the stream's content at once (`core/src/engine/reland.rs`): the H
the stream should have against the H in force, dH, goes in right after the
render ring's newest frame, as silence (later) or the player's next frames
dropped (sooner). An offset that moves H by no whole frame does nothing.

- **Olivier's decision.** A delay change is applied at once; this is the
  only place silence is put in or frames left out. It does not wait for a
  quiet moment and is not walked in by the rate.

- **The fade.** Every lip-sync cut fades the ring's last 10 ms before the
  cut (the renderer's own stop ramp, `render::fade_gain`): a cut with no fade
  clicks. A bitstream has none (its bursts are whole).
- **The told delay** never moves: the timeline's `hide_shift` takes dH in the
  same publish as the frames that move by it.
- **The record.** Each cut, each landing and the ring's start write a record
  (`yse_render.reland`, kind LIVE, LANDING or START): the ring frame it marks,
  the frames inserted or dropped there, and the offset the content is fed
  early by from that frame on. The core writes record `reland_seq + 1` into
  slot `(reland_seq + 1) % YSE_RELANDS` whole, then moves `reland_seq` to it
  (release), all before any frame from its mark is released; it overwrites a
  slot only once the renderer's reads (`r`) are past the old record's mark.
- **Reading the records.** The renderer reads `reland_seq` (acquire); then,
  oldest first, each record after the last it took: the record, then
  `reland_seq` again (acquire). The record is record `q`'s only while that
  second read is under `q + YSE_RELANDS - 1` (the writer of `q + YSE_RELANDS`
  starts on the slot once `reland_seq` is `q + YSE_RELANDS - 1`); else it was
  overwritten under the reader (a renderer `YSE_RELANDS` records behind),
  which the renderer treats as a defect, taking the newest. It applies each
  record before it reads past the record's mark.

## Using it from a player

An `asound.conf` entry (the values shown are the defaults):

```
pcm.yse {
    type yse
    holder "@yse-holder"           # the holder's socket
    ctl "hw:CARD=YSE"              # the control card the codec setting is read from
    codec_control "Audio Codec"    # Kodi's IEC958 codec control
    page "/run/yse/page"           # the player page
    # AES0 .. AES3                 the IEC958 status bytes, as for the card's own PCMs
    # direct_hdmi, direct_surround71, direct_family   the fallback's PCMs and SoC family
    # role "render"                a renderer's own output, never sent back to the renderer
    # stall_bound false            no bound on a stream the engine takes nothing of (on by default:
    #                              an xrun and a DEFECT past the core's own nets, its waits on purpose aside)
}
```

The player opens it like any ALSA PCM, with the format, rate and channels
it would give the card: PCM, or IEC 61937 bursts of AC-3, E-AC-3, DTS,
DTS-HD and TrueHD. It writes the player page for picture sync; when the
page is not there the plugin and the core play on without it. `test/yse_kodi_client.c`
drives a PCM the way Kodi's ALSA sink does and writes the page the way the
player does.

## Build

Needs alsa-lib (headers and library) and Rust 1.93 or later.

```
make                         # plugin and holder into build/
make test-tools              # also the fake backend and control, the test client, the printers, the shims
make ALSA_CFLAGS=-I<dir>     # alsa headers outside the system include path
make CC=... ALSA_CFLAGS=...  # cross-built (yacer's package does this with its toolchain)
(cd core && cargo build --release)   # the core
```

## Source releases

`scripts/release-tarball.sh <commit> <out dir>` makes the release a
`yse-<ver>` tag publishes: the tree at that commit under `yse-<ver>/` and the
core's crates vendored at the versions in `core/Cargo.lock`, so it builds
offline. It is reproducible (sorted, owner 0, fixed modes, the commit's
time, xz on one thread) and prints the sha256. It runs with cargo 1.99.1
only: `cargo vendor` writes its checksum file differently in other versions.

CI (`.github/workflows/ci.yml`) builds the C parts with warnings as errors
and the core, and runs the core's unit tests that do not depend on timing
(`scripts/ci-unit-tests.sh`) on every push and pull request; for a published
release it makes the tarball again from the tag and fails if its sha256
differs from the release's.

## Tests

```
cd core && cargo test --release
```

The unit tests in `core/src` need nothing. The tests in `core/tests` build
the C parts with `make test-tools` (once per test binary; set
`YSE_ALSA_CFLAGS` to the compiler flags for the alsa headers when they are
not installed) and run a holder and a core as processes, fake backends
(`test/pcm_yfake.c`) behind them and real alsa-lib clients through the
plugin. What the fakes played and when is the reference; the engine's own
figures are never read.

The rig runs the holder and the core real-time, as on the box, by asking
rtkit over D-Bus (`busctl`, after `prlimit --rttime`). A test that measures
timing and cannot get real-time priority prints `SKIPPED <test>: the rig's
holder or core is not real-time ...` and passes without checking: a loaded
machine without it measures its scheduler, not the engine. The layout,
route-table and device-name tests do not need it.

Environment, all optional:

| Variable | Effect |
|---|---|
| `YSE_ALSA_CFLAGS` | `ALSA_CFLAGS` for the `make test-tools` the rig runs |
| `YSE_RIG_SHM` | the rigs in `/dev/shm` instead of `CARGO_TARGET_TMPDIR` |
| `YSE_RIG_TRACE`, `YSE_TRACE` | trace the writer's polls and the core's wakeups; the holder's published timelines |
| `YSE_RIG_UNGATED` | start the holder and core at once, not after their real-time grant |
| `YSE_RIG_RT_DELAY_MS` | wait this long before asking for real-time (with `YSE_RIG_UNGATED`: reproduces a tick before the grant) |
| `YSE_RIG_CLIENT_NORT` | the test clients at normal priority |
| `YSE_DUMP` | print every delay sample checked |

`cargo test --release --lib` runs the unit tests alone. Set
`YSE_RIG_REQUIRE_RT` to make a rig that cannot get real time fail instead
of skipping.

A failed test keeps its rig directory (logs, what the fakes played) as
`<test>.failed-<time>` beside the next run's.

`test/o16.sh` is a separate check of how alsa-lib's name hints list the
card's PCMs; `make kodi-pause-ref KODI_SRC=<a Kodi tree's xbmc/>` builds a
reference of Kodi's own pause bursts.

## Licence

GPL-2.0-or-later; the text is in `LICENSE`. `NOTICE` lists the third-party
work this builds on.
