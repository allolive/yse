#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-or-later
# ci-unit-tests.sh: the core's unit tests that do not depend on timing, as CI runs them.
#
# Only the library's unit tests run (cargo test --lib): the rig suites in core/tests run
# real processes against the wall clock and need real-time priority, so none of them is
# run here, whatever is added there later. Inside the library, a test that reads the
# wall clock or sleeps is either listed below as timing (skipped) or as reviewed (the
# clock only printed, never asserted). A test that does either and is in neither list
# fails this script, so a new timing test cannot slip into CI unreviewed.
set -euo pipefail
cd "$(dirname "$0")/../core"

# timing: an assert on elapsed wall-clock time
timing=(
  engine::tests::an_odd_pointer_sequence_does_not_hold_the_core
  picprobe::tests::the_reader_follows_a_file
)
# reviewed: reads the clock for a printout only
reviewed=(
  pump::tests::a_drop_over_pause_bursts_reads_each_frame_a_few_times
)

# every #[test] in src/ whose body reads the clock or sleeps, as module::tests::name
found=$(for f in $(find src -name '*.rs' | sort); do
  mod=${f#src/}; mod=${mod%.rs}; mod=${mod//\//::}
  awk -v mod="$mod" '
    /#\[test\]/ { want = 1; next }
    want && /fn [A-Za-z0-9_]+\(/ { match($0, /fn [A-Za-z0-9_]+\(/); name = substr($0, RSTART + 3, RLENGTH - 4); want = 0; next }
    name != "" && /Instant::|SystemTime|\.elapsed\(|thread::sleep|clock_gettime|nanosleep/ { print mod "::tests::" name; name = "" }
  ' "$f"
done | sort -u)
known=$(printf '%s\n' "${timing[@]}" "${reviewed[@]}" | sort -u)
if [ "$found" != "$known" ]; then
  echo "tests that read the wall clock changed; classify them in $0:" >&2
  diff <(echo "$known") <(echo "$found") >&2 || true
  exit 1
fi

skip=()
for t in "${timing[@]}"; do skip+=(--skip "$t"); done
cargo test --release --locked --lib -- --exact "${skip[@]}"
