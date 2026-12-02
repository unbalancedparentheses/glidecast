#!/usr/bin/env bash
# The clipboard over glidecast, against a throwaway headless sway on the desktop (never the
# live session's clipboard): glidecast-server on loopback, glidecast-probe as the client,
# wl-copy / wl-paste as the desktop's other programs. Checks:
#   1. what was copied before the client connected is not sent to it;
#   2. a copy from the client becomes the desktop's selection, and isn't echoed back;
#   3. a copy on the desktop reaches the client, text or a PNG image;
#   4. a copy on the desktop while no client is connected reaches the next one (a reconnect).
# Everything is built from this working tree and stopped at the end.
set -euo pipefail
DESKTOP=${DESKTOP:-desktop}
rsync -a --delete --exclude target --exclude result --exclude .git \
  "$(git rev-parse --show-toplevel)/" "$DESKTOP:.cache/glidecast-bench-src/"
ssh "$DESKTOP" bash -s <<'REMOTE'
set -e
FLAKE=path:$HOME/.cache/glidecast-bench-src
dir=~/.cache/glidecast-test-clipboard; mkdir -p "$dir"; cd "$dir"
stop() {
  pkill -f '[g]lidecast-test-clipboard/server/bin/glidecast-server' || true
  pkill -f '[g]lidecast-test-clipboard/sway.config' || true
}
trap stop EXIT
printf 'output HEADLESS-1 resolution 1280x720 bg #202830 solid_color\n' > sway.config
export XDG_RUNTIME_DIR=/run/user/$(id -u) XDG_CONFIG_HOME=$dir
nix build -o server "$FLAKE#server" 2>/dev/null
nix build -o sway nixpkgs#sway 2>/dev/null
nix build -o wl nixpkgs#wl-clipboard 2>/dev/null
before=$(ls "$XDG_RUNTIME_DIR" | grep -E '^wayland-[0-9]+$' || true)
WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WAYLAND_DISPLAY= \
  SWAYSOCK=$XDG_RUNTIME_DIR/glidecast-test-clipboard-sway.sock \
  nohup timeout 120 "$dir/sway/bin/sway" -c "$dir/sway.config" > sway.log 2>&1 < /dev/null &
sleep 3
export WAYLAND_DISPLAY=$(comm -13 <(echo "$before") <(ls "$XDG_RUNTIME_DIR" | grep -E '^wayland-[0-9]+$') | head -1)
copy() { "$dir/wl/bin/wl-copy" "$1"; }
paste() { timeout 2 "$dir/wl/bin/wl-paste" -n 2>/dev/null || echo "(nothing)"; }
probe=$dir/server/bin/glidecast-probe
"$dir/server/bin/glidecast-server" allow "$("$probe" --fingerprint-self)" test >/dev/null
fp=$("$dir/server/bin/glidecast-server" fingerprint)
nohup timeout 110 "$dir/server/bin/glidecast-server" --listen 127.0.0.1:7423 --view-only \
  > server.log 2>&1 < /dev/null &
sleep 1
copy "copied before"
GLIDECAST_FINGERPRINT=$fp GLIDECAST_PROBE_CLIP=1 GLIDECAST_PROBE_CLIP_SEND="from the client" \
  timeout 20 "$probe" 127.0.0.1:7423 6 > a.log 2>&1 &
pa=$!
sleep 3
got=$(paste); echo "desktop pastes: $got"
copy "copied on the desktop"
sleep 1
printf '\x89PNG\r\n\x1a\nnot really an image' | "$dir/wl/bin/wl-copy" -t image/png
wait $pa || true
sleep 1
copy "copied while away"
GLIDECAST_FINGERPRINT=$fp GLIDECAST_PROBE_CLIP=1 timeout 20 "$probe" 127.0.0.1:7423 3 > b.log 2>&1 || true
ok=1
check() { if eval "$2"; then echo "ok: $1"; else echo "FAIL: $1"; ok=0; fi; }
check "the earlier copy wasn't sent" "! grep -q 'copied before' a.log"
check "the client's copy is the desktop's" "[ \"$got\" = 'from the client' ]"
check "no echo of the client's copy" "! grep -q 'clipboard: text.*from the client' a.log"
check "a desktop copy reached the client" "grep -q 'copied on the desktop' a.log"
check "an image copy reached the client" "grep -q 'clipboard: image/png 27' a.log"
check "a copy made while away reached the reconnect" "grep -q 'copied while away' b.log"
grep -E '^probe clipboard' a.log b.log || true
grep -i clipboard server.log || true
[ $ok = 1 ]
REMOTE
