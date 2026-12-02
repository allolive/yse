#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-or-later
# Can the anchor card's own PCM names be hidden from
# alsa-lib's name hints (Kodi's device list) while still opening the plugin?
#
#   test/o16.sh [card-index]        on a laptop: the card's driver stands in for Dummy
#
# alsa-lib (src/control/namehint.c, try_config/get_dev_name):
# - "default" and "sysdefault" resolve through pcm/default.conf to the card's
#   cards.<driver>.pcm.default; namehint honours hint.show only on the first
#   level (default.conf's own definition), so a card-level "show off" is ignored;
# - hint.device is read on every level: a device the card does not have makes
#   get_dev_name() fail and the entry is skipped (__skip_add);
# - the card part is reached through cards.<index>, which load_for_all_cards
#   aliases to cards.<driver> when it loads cards/<driver>.conf. A card with a
#   /var/lib/alsa/card<N>.conf.d (UCM-generated) gets cards.<N> loaded from
#   there instead and the alias is lost; snd-dummy has none, so on the box the
#   file is cards/Dummy.conf. On a laptop the private config copy below drops
#   that conf.d entry to reproduce the box's situation.
set -e
card=${1:-0}
here=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cp -r /usr/share/alsa "$work/share"
rm -f "$work/share/alsa.conf.d/"*pipewire*
python3 - "$work/share/alsa.conf" <<'PY'
import sys
p = sys.argv[1]; s = open(p).read()
a = s.index('\t\t\t{\n\t\t\t\troot {\n\t\t\t\t\t@func private_integer')
b = s.index('\t\t]\n\t\ttable {')
open(p, 'w').write(s[:a] + s[b:])
PY
drv=$(sed -n "s/^ *$card \[[^]]*\]: \([^ ]*\) - .*/\1/p" /proc/asound/cards)
id=$(cat /proc/asound/card$card/id)
cat > "$work/share/cards/$drv.conf" <<CONF
$drv.pcm.hdmi.0 {
	@args [ CARD AES0 AES1 AES2 AES3 ]
	@args.CARD { type string }
	@args.AES0 { type integer }
	@args.AES1 { type integer }
	@args.AES2 { type integer }
	@args.AES3 { type integer }
	type yse
	holder "@yse-o16"
	AES0 \$AES0 AES1 \$AES1 AES2 \$AES2 AES3 \$AES3
}
$drv.pcm.!default {
	@args [ CARD ]
	@args.CARD { type string }
	type yse
	holder "@yse-o16"
	hint.device 999
}
CONF
echo "pcm_type.yse { lib \"$here/build/libasound_module_pcm_yse.so\" }" > "$work/type.conf"
export ALSA_CONFIG_DIR="$work/share" ALSA_CONFIG_PATH="$work/share/alsa.conf:$work/type.conf"
echo "== listed for card $id (driver $drv):"
aplay -L 2>/dev/null | grep -E "^(default|sysdefault|hdmi|front|surround|iec958)[^ ]*CARD=$id" || true
echo "== each name opens the plugin (no holder runs, so 'no holder' means the plugin was reached):"
for d in "sysdefault:CARD=$id" "hdmi:CARD=$id,DEV=0"; do
	printf '%s -> ' "$d"; aplay -q -D "$d" -d 1 /dev/zero 2>&1 | head -1
done
