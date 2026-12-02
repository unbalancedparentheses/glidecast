#!/usr/bin/env bash
# ⌘V through the real client (this Mac's glidecast as --bench, with a config directory of
# its own: the real one is never touched) into a throwaway niri nested in a headless sway on
# the desktop: foot running `cat > typed.txt` with Shift+Insert as paste (as the desktop's
# foot), niri's Mod+V bound to `wtype -M shift -k Insert -m shift` (as the desktop's), and
# the nested session's own clipboard set with wl-copy (the live clipboard is never touched).
#
#   1. ⌘V with no keys file: Super+V goes to foot; niri's binding doesn't fire (niri runs
#      key bindings only for real keyboards, never for a virtual one): nothing is pasted;
#   2. with `cmd+v = shift+Insert` in the keys file: the client sends Shift+Insert itself
#      (⌘ let go around it): pasted.
set -euo pipefail
DESKTOP=${DESKTOP:-desktop}
CLIENT=${CLIENT:-target/release/glidecast}
ADDR=${ADDR:-$(ssh "$DESKTOP" tailscale ip -4)}
PORT=7429
cfg=$(mktemp -d -t glidecast-test-paste)
trap 'rm -rf "$cfg"' EXIT
export XDG_CONFIG_HOME=$cfg
ME=$("$CLIENT" --fingerprint-self)
rsync -a --delete --exclude target --exclude result --exclude .git \
  "$(git rev-parse --show-toplevel)/" "$DESKTOP:.cache/glidecast-bench-src/"
remote() { ssh "$DESKTOP" ADDR="$ADDR" PORT=$PORT ME="$ME" bash -s; }
stop() {
  remote <<'R' || true
pkill -f '[g]lidecast-test-paste/' || true
R
  rm -rf "$cfg"
}
trap stop EXIT
FP=$(remote <<'R'
set -e
dir=~/.cache/glidecast-test-paste; mkdir -p "$dir"; cd "$dir"
pkill -f '[g]lidecast-test-paste/' || true
export XDG_RUNTIME_DIR=/run/user/$(id -u) XDG_CONFIG_HOME=$dir
FLAKE=path:$HOME/.cache/glidecast-bench-src
nix build -o server "$FLAKE#server" 2>/dev/null
for p in sway niri foot wtype wl-clipboard; do nix build -o $p nixpkgs#$p 2>/dev/null; done
cat > sway.config <<C
output HEADLESS-1 resolution 1280x720 bg #202830 solid_color
default_border none
C
mkdir -p footcfg/foot
cat > footcfg/foot/foot.ini <<C
[key-bindings]
clipboard-copy=Control+Shift+c XF86Copy
clipboard-paste=Control+Shift+v Shift+Insert XF86Paste
primary-paste=none
C
cat > niri.kdl <<C
hotkey-overlay { skip-at-startup; }
input { mod-key "Super"; mod-key-nested "Super"; }
prefer-no-csd
spawn-at-startup "env" "XDG_CONFIG_HOME=$dir/footcfg" "$dir/foot/bin/foot" "sh" "-c" "cat > $dir/typed.txt"
binds {
    Mod+V repeat=false { spawn "$dir/wtype/bin/wtype" "-M" "shift" "-k" "Insert" "-m" "shift"; }
}
C
gpu=$(ls /dev/dri/renderD* | head -1)
before=$(ls "$XDG_RUNTIME_DIR" | grep -E '^wayland-[0-9]+$' || true)
WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDER_DRM_DEVICE=$gpu WAYLAND_DISPLAY= \
  SWAYSOCK=$XDG_RUNTIME_DIR/glidecast-test-paste-sway.sock \
  nohup timeout 300 "$dir/sway/bin/sway" -c "$dir/sway.config" > sway.log 2>&1 < /dev/null &
for _ in $(seq 1 40); do
  sw=$(comm -13 <(echo "$before") <(ls "$XDG_RUNTIME_DIR" | grep -E '^wayland-[0-9]+$') | head -1)
  [ -n "$sw" ] && break; sleep 0.5
done
rm -f niri.log typed.txt
WAYLAND_DISPLAY=$sw NIRI_SOCKET= nohup timeout 290 "$dir/niri/bin/niri" -c "$dir/niri.kdl" \
  > niri.log 2>&1 < /dev/null &
for _ in $(seq 1 40); do
  nd=$(grep -oE 'listening on Wayland socket: wayland-[0-9]+' niri.log | grep -oE 'wayland-[0-9]+$' || true)
  [ -n "$nd" ] && break; sleep 0.5
done
echo "$nd" > display
sleep 3
WAYLAND_DISPLAY=$nd nohup timeout 280 "$dir/wl-clipboard/bin/wl-copy" --foreground "pasted from the clipboard"$'\n' \
  > /dev/null 2>&1 < /dev/null &
"$dir/server/bin/glidecast-server" allow "$ME" test >/dev/null
WAYLAND_DISPLAY=$nd GLIDECAST_CLIPBOARD=0 GLIDECAST_VERBOSE=1 nohup timeout 280 \
  "$dir/server/bin/glidecast-server" --listen "$ADDR:$PORT" > server.log 2>&1 < /dev/null &
sleep 2
"$dir/server/bin/glidecast-server" fingerprint
R
)
typed() {
  remote <<'R'
f=~/.cache/glidecast-test-paste/typed.txt
tr -d '\0' < "$f" | tr '\n' '|'; : > "$f"
R
}
run() { # keys
  GLIDECAST_BENCH_KEYS=$1 GLIDECAST_BENCH_GAP_MS=300 "$CLIENT" --video "$ADDR:$PORT" --fingerprint "$FP" --bench "$(echo "$1" | awk -F, '{ print NF }')" \
    2>&1 | grep -E "glidecast:|bench" | head -5 || true
  sleep 1
}
run f1000076,ff0d # ⌘V, then Enter (for cat to write the line)
got=$(typed)
if [[ $got != *pasted* ]]; then
  echo "test 1 ok: ⌘V with no keys file pasted nothing ('$got': niri's binding doesn't fire for a virtual keyboard)"
else
  echo "test 1: ⌘V with no keys file gave '$got' (niri's binding fired after all?)"
fi
echo 'cmd+v = shift+Insert' > "$cfg/glidecast/keys"
run f1000076
got=$(typed)
if [ "$got" = "pasted from the clipboard|" ]; then
  echo "test 2 ok: ⌘V with cmd+v = shift+Insert pasted"
else
  echo "test 2 FAILED: ⌘V with cmd+v = shift+Insert gave '$got'"
fi
remote <<'R'
grep -E 'input: Key' ~/.cache/glidecast-test-paste/server.log | tail -8
R
