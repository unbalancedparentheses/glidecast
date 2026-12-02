#!/usr/bin/env bash
# Input regression tests, on the desktop against a throwaway headless sway (foot running
# `cat > typed.txt`; nothing reaches the real session), the server on loopback:
#
#   1. text typed as input datagrams, with LOSS (default 10%) of the client's packets lost,
#      arrives exactly: nothing missing, nothing twice (and 6: Spanish, accents and € that
#      the server's us keymap lacks);
#   2. a client that dies holding a key (no release, no close): the server lets go of it
#      within STUCK (1.2 s), so the compositor repeats it a few times, not until QUIC's idle
#      timeout (10 s, ~240 repeats) or for ever;
#   3. the same, but another client connects at once (a reconnect): the old session's keys
#      go with it, before the compositor starts repeating.
#   4. bursts: each line's keys among pointer motions, sent at once (more events than a
#      datagram's window), with pauses: exact;
#   5. six clients one after another, each typing a line: all of it arrives.
#
#   scripts/test-input.sh              this working tree's server
#   REV=807bdde scripts/test-input.sh  an older one (from GitHub), to compare
set -euo pipefail

DESKTOP=${DESKTOP:-desktop}
rsync -a --delete --exclude target --exclude result --exclude .git \
  "$(git rev-parse --show-toplevel)/" "$DESKTOP:.cache/glidecast-bench-src/"
FLAKE=path:.cache/glidecast-bench-src
SERVER=$FLAKE
[ -n "${REV:-}" ] && SERVER=github:unbalancedparentheses/glidecast/$REV

ssh "$DESKTOP" FLAKE="$FLAKE" SERVER="$SERVER" LOSS="${LOSS:-0.1}" bash -s <<'REMOTE'
set -e
FLAKE=path:$HOME/${FLAKE#path:}
case $SERVER in path:*) SERVER=$FLAKE ;; esac
dir=~/.cache/glidecast-test-input; mkdir -p "$dir"; cd "$dir"
stop() {
  pkill -f '[g]lidecast-test-input/server/bin/glidecast-server' || true
  pkill -f '[g]lidecast-test-input/sway.config' || true
}
trap stop EXIT
rm -f typed.txt
cat > sway.config <<C
output HEADLESS-1 resolution 1280x720 bg #202830 solid_color
default_border none
exec foot sh -c 'cat > $dir/typed.txt'
C
export XDG_RUNTIME_DIR=/run/user/$(id -u) XDG_CONFIG_HOME=$dir
gpu=$(ls /dev/dri/renderD* | head -1)
nix build -o server "$SERVER#server" 2>/dev/null
nix build -o probe "$FLAKE#server" 2>/dev/null
nix build -o sway nixpkgs#sway 2>/dev/null
nix build -o foot nixpkgs#foot 2>/dev/null
before=$(ls "$XDG_RUNTIME_DIR" | grep -E '^wayland-[0-9]+$' || true)
WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDER_DRM_DEVICE=$gpu WAYLAND_DISPLAY= \
  PATH=$dir/foot/bin:$PATH SWAYSOCK=$XDG_RUNTIME_DIR/glidecast-test-input-sway.sock \
  nohup timeout 300 "$dir/sway/bin/sway" -c "$dir/sway.config" > sway.log 2>&1 < /dev/null &
sleep 3
export WAYLAND_DISPLAY=$(comm -13 <(echo "$before") <(ls "$XDG_RUNTIME_DIR" | grep -E '^wayland-[0-9]+$') | head -1)
"$dir/server/bin/glidecast-server" allow "$("$dir/probe/bin/glidecast-probe" --fingerprint-self)" test >/dev/null
export GLIDECAST_FINGERPRINT=$("$dir/server/bin/glidecast-server" fingerprint)
nohup timeout 280 "$dir/server/bin/glidecast-server" --listen 127.0.0.1:7423 > server.log 2>&1 < /dev/null &
sleep 2
# What foot's `cat` wrote (truncating the file under it leaves NULs where it was).
typed() { tr -d '\0' < typed.txt; }
probe() { timeout 60 "$dir/probe/bin/glidecast-probe" 127.0.0.1:7423 "$@" > /dev/null 2>> probe.log || true; }

# 1. Text, as datagrams, through loss.
text=$(for i in $(seq 1 20); do printf 'line %02d: The quick brown fox jumps over the lazy dog!\n' "$i"; done)
GLIDECAST_LOSS=$LOSS GLIDECAST_PROBE_TYPE="$text"$'\n' probe 15
sleep 1
if [ "$(typed)" = "$text" ]; then
  echo "test 1 ok: 20 lines typed through ${LOSS} loss arrived exactly"
else
  echo "test 1 FAILED: typed text differs"; diff <(echo "$text") <(typed) | head -10
fi

# 2. A client that dies holding x.
: > typed.txt
GLIDECAST_PROBE_HOLD=78 probe 30
sleep 12
GLIDECAST_PROBE_TYPE=$'\n' probe 3
sleep 1
n=$(typed | tr -cd x | wc -c)
if [ "$n" -le 40 ]; then
  echo "test 2 ok: a key held by a client that vanished repeated $n times"
else
  echo "test 2 FAILED: a key held by a client that vanished repeated $n times"
fi

# 3. A client that dies holding x, and a new one at once.
: > typed.txt
GLIDECAST_PROBE_HOLD=78 probe 30
GLIDECAST_PROBE_TYPE=$'\n' probe 3
sleep 1
n=$(typed | tr -cd x | wc -c)
if [ "$n" -le 3 ]; then
  echo "test 3 ok: replaced by a new client, the held key went at once ($n x)"
else
  echo "test 3 FAILED: replaced by a new client, the held key repeated $n times"
fi

# 4. Bursts: a line at a time, its keys among as many pointer motions, all at once (far more
#    events than a datagram's window of 16), with pauses between lines.
: > typed.txt
GLIDECAST_PROBE_BURST=1 GLIDECAST_PROBE_TYPE="$text"$'\n' probe 15
sleep 1
if [ "$(typed)" = "$text" ]; then
  echo "test 4 ok: 20 lines typed in bursts with pointer motion between keys arrived exactly"
else
  echo "test 4 FAILED: typed in bursts, the text differs"; diff <(echo "$text") <(typed) | head -10
fi

# 5. Many clients one after another (reconnects), each typing a line after a pause: every
#    session's keys arrive, none of the earlier sessions' state gets in the way.
: > typed.txt
for i in 1 2 3 4 5 6; do
  GLIDECAST_PROBE_TYPE="session $i"$'\n' probe 3
  sleep 0.5
done
sleep 1
want=$(for i in 1 2 3 4 5 6; do echo "session $i"; done)
if [ "$(typed)" = "$want" ]; then
  echo "test 5 ok: six sessions in a row each typed their line"
else
  echo "test 5 FAILED: sessions in a row"; diff <(echo "$want") <(typed) | head -10
fi
# 6. Characters the server's keymap (us) lacks: Spanish, accents, € (keys added to the
#    virtual keyboard's keymap as they come).
: > typed.txt
es='¿Qué año? ¡Señor Muñoz, pingüino, café! 5 € — ÁÉÍÓÚ Ñ ü'
GLIDECAST_PROBE_TYPE="$es"$'\n' probe 6
sleep 1
if [ "$(typed)" = "$es" ]; then
  echo "test 6 ok: Spanish and € typed exactly"
else
  echo "test 6 FAILED: Spanish"; diff <(echo "$es") <(typed) | head -10
fi
grep -E 'letting go|input:|no key for' server.log || true
REMOTE
