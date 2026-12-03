#!/usr/bin/env bash
# niri's view dragged through the server (feature::STRIP), against a throwaway niri nested
# in a throwaway headless sway on the desktop (nothing reaches the live session): the probe
# drags by fixed amounts, holding each, and a screenshot of the nested niri after each says
# how far the picture really moved (columns of distinct text, matched against the first).
#
#   scripts/test-strip.sh [TOTALS]     default 200,400,600,300,-200,-500 (desktop pixels)
#   MOVE=1 scripts/test-strip.sh       instead, drags going on: out to 600 and back to -300
#                                      in steps of STEP (8) px every 8 ms, three times; every
#                                      frame tagged during them is dumped by the server
#                                      (GLIDECAST_STRIP_DUMP: 8 rows across the middle) and
#                                      matched against the screenshot from before, and its tag
#                                      (measured, shift.rs) and the timing's guess are checked
#                                      against what it really shows
set -euo pipefail
MOVE=${MOVE:-}
STEP=${STEP:-8}
TOTALS=${1:-200,400,600,300,-200,-500}
DESKTOP=${DESKTOP:-desktop}
rsync -a --delete --exclude target --exclude result --exclude .git \
  "$(git rev-parse --show-toplevel)/" "$DESKTOP:.cache/glidecast-bench-src/"
ssh "$DESKTOP" TOTALS="$TOTALS" MOVE="$MOVE" STEP="$STEP" bash -s <<'REMOTE'
set -e
dir=~/.cache/glidecast-test-strip; mkdir -p "$dir"; cd "$dir"
stop() {
  pkill -f '[g]lidecast-test-strip/server/bin/glidecast' || true
  pkill -f '[g]lidecast-test-strip/niri.kdl' || true
  pkill -f '[g]lidecast-test-strip/sway.config' || true
}
trap stop EXIT
FLAKE=path:$HOME/.cache/glidecast-bench-src
export XDG_RUNTIME_DIR=/run/user/$(id -u) XDG_CONFIG_HOME=$dir
nix build -o server "$FLAKE#server" 2>/dev/null
for p in sway niri foot grim python3; do nix build -o $p nixpkgs#$p 2>/dev/null; done
nix build -o numpy nixpkgs#python3Packages.numpy 2>/dev/null
cat > sway.config <<C
output HEADLESS-1 resolution 1920x1080@144Hz bg #202830 solid_color
default_border none
C
text() { echo "seq -f '$1 %03g the quick brown fox jumps over the lazy dog' 1 60; exec cat"; }
{
  echo 'hotkey-overlay { skip-at-startup; }'
  echo 'prefer-no-csd'
  echo 'input { mod-key "Super"; mod-key-nested "Super"; }'
  echo 'layout { gaps 12; default-column-width { proportion 0.5; }; }'
  for w in one two three four five; do
    echo "spawn-at-startup \"$dir/foot/bin/foot\" \"-o\" \"font=monospace:size=$((9 + ${#w}))\" \"sh\" \"-c\" \"$(text $w)\""
  done
} > niri.kdl
gpu=$(ls /dev/dri/renderD* | head -1)
appeared() {
  for _ in $(seq 1 40); do
    d=$(comm -13 <(echo "$before") <(ls "$XDG_RUNTIME_DIR" | grep -E '^wayland-[0-9]+$') | head -1)
    [ -n "$d" ] && { echo "$d"; return; }
    sleep 0.5
  done
  echo "no new Wayland display" >&2; exit 1
}
before=$(ls "$XDG_RUNTIME_DIR" | grep -E '^wayland-[0-9]+$' || true)
WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDER_DRM_DEVICE=$gpu WAYLAND_DISPLAY= \
  SWAYSOCK=$XDG_RUNTIME_DIR/glidecast-test-strip-sway.sock \
  nohup timeout 300 "$dir/sway/bin/sway" -c "$dir/sway.config" > sway.log 2>&1 < /dev/null &
sw=$(appeared)
rm -f niri.log
WAYLAND_DISPLAY=$sw NIRI_SOCKET= nohup timeout 290 "$dir/niri/bin/niri" -c "$dir/niri.kdl" \
  > niri.log 2>&1 < /dev/null &
for _ in $(seq 1 40); do
  nd=$(grep -oE 'listening on Wayland socket: wayland-[0-9]+' niri.log | grep -oE 'wayland-[0-9]+$' || true)
  [ -n "$nd" ] && break
  sleep 0.5
done
sleep 3
export NIRI_SOCKET=$(ls "$XDG_RUNTIME_DIR"/niri."$nd".*.sock | head -1)
"$dir/niri/bin/niri" msg action focus-column 3 >/dev/null
sleep 1
probe() { "$dir/server/bin/glidecast-probe" "$@"; }
"$dir/server/bin/glidecast-server" allow "$(probe --fingerprint-self)" probe >/dev/null
fp=$("$dir/server/bin/glidecast-server" fingerprint)
# Super held on the outer sway's keyboard (a real one to the nested niri: its Mod).
WAYLAND_DISPLAY=$sw nohup timeout 120 "$dir/server/bin/glidecast-server" --listen 127.0.0.1:7431 \
  > outer.log 2>&1 < /dev/null &
rm -rf dump; mkdir -p dump
WAYLAND_DISPLAY=$nd GLIDECAST_VERBOSE=1 GLIDECAST_STRIP_DUMP=$dir/dump nohup timeout 120 "$dir/server/bin/glidecast-server" \
  --listen 127.0.0.1:7430 > server.log 2>&1 < /dev/null &
sleep 2
GLIDECAST_PROBE_KEYSEQ=ffeb+ GLIDECAST_FINGERPRINT=$fp timeout 100 "$dir/server/bin/glidecast-probe" 127.0.0.1:7431 90 \
  > hold.out 2> hold.log &
sleep 2
WAYLAND_DISPLAY=$nd "$dir/grim/bin/grim" -t ppm shot-ref.ppm
if [ -n "$MOVE" ]; then
  # Three drags, each let go and the view put back before the next.
  for k in 1 2 3; do
    t=$( { seq "$STEP" "$STEP" 600; seq 600 "-$STEP" -300; seq -300 "$STEP" 0; } | paste -sd, -)
    rm -rf dump; mkdir dump
    GLIDECAST_PROBE_STRIP=$t GLIDECAST_PROBE_STRIP_MS=8 GLIDECAST_FINGERPRINT=$fp \
      timeout 60 "$dir/server/bin/glidecast-probe" 127.0.0.1:7430 8 > probe.out 2> probe.log
    sleep 1.5
    "$dir/niri/bin/niri" msg action focus-column 3 >/dev/null
    sleep 1
    WAYLAND_DISPLAY=$nd "$dir/grim/bin/grim" -t ppm shot-after.ppm
    PYTHONPATH=$(echo "$dir"/numpy/lib/python3*/site-packages) "$dir/python3/bin/python3" - <<'PY'
import os, numpy as np
def ppm(p):
    b = open(p, 'rb').read(); parts = b.split(maxsplit=4)
    w, h = int(parts[1]), int(parts[2])
    return np.frombuffer(parts[4], np.uint8)[:w*h*3].reshape(h, w, 3).astype(np.int16)
ref = ppm('shot-ref.ppm'); h, w = ref.shape[:2]
# The server's rows h/2-4.. of its capture; the nested niri's picture is upside down there.
y0 = h // 2 - 4
band_ref = ref[h - 1 - (y0 + 7):h - y0][::-1]
def truth(band):
    best = None
    for dx in range(-900, 901):
        if dx >= 0: a, b = band[:, dx:], band_ref[:, :w - dx]
        else: a, b = band[:, :dx], band_ref[:, -dx:]
        e = np.abs(a - b).mean()
        if best is None or e < best[0]: best = (e, dx)
    return best
rows = []
for line in open('dump/tags'):
    f, tag, timing, how = line.split(maxsplit=3)
    raw = np.frombuffer(open(f'dump/frame-{f}.raw', 'rb').read(), np.uint8).reshape(8, w, 4)
    band = raw[:, :, [2, 1, 0]].astype(np.int16)
    e, dx = truth(band)
    if e > 8: continue   # the clock's line or what the drag revealed: no clear truth
    rows.append((int(f), dx, float(tag), float(timing), how.strip()))
def stats(errs):
    a = np.sort(np.abs(np.array(errs)))
    return f"p50 {np.percentile(a, 50):.0f} p95 {np.percentile(a, 95):.0f} max {a.max():.0f} px, exact {np.mean(a <= 1) * 100:.0f}%"
mt = [r[2] - r[1] for r in rows]; tt = [r[3] - r[1] for r in rows]
moving = [r for r in rows if not r[4].startswith('Ended')]
print(f"drag: {len(rows)} frames checked ({len(moving)} while dragging)")
print(f"  tag (measured): {stats(mt)}")
print(f"  timing's guess: {stats(tt)}")
print(f"  while dragging, measured: {stats([r[2] - r[1] for r in moving])}; timing: {stats([r[3] - r[1] for r in moving])}")
print("  " + ", ".join(f"{r[1]}/{r[2]:.0f}/{r[3]:.0f}" for r in rows[::max(1, len(rows) // 12)]) + "  (truth/tag/timing)")
PY
    cp shot-after.ppm shot-ref.ppm
  done
  grep -E 'panic|error' server.log | tail -3 || true
  exit 0
fi
n=$(echo "$TOTALS" | tr ',' '\n' | wc -l)
GLIDECAST_PROBE_STRIP=$TOTALS GLIDECAST_PROBE_STRIP_MS=1000 GLIDECAST_FINGERPRINT=$fp \
  timeout 60 "$dir/server/bin/glidecast-probe" 127.0.0.1:7430 $((n + 4)) > probe.out 2> probe.log &
# Each total is held for a second: a screenshot in the middle of each.
for _ in $(seq 1 200); do grep -q "probe: strip" probe.log 2>/dev/null && break; sleep 0.05; done
sleep 0.5
i=0
for t in $(echo "$TOTALS" | tr ',' ' '); do
  i=$((i + 1))
  WAYLAND_DISPLAY=$nd "$dir/grim/bin/grim" -t ppm "shot-$i.ppm"
  echo "$t" > "shot-$i.total"
  sleep 1
done
sleep 1.5
WAYLAND_DISPLAY=$nd "$dir/grim/bin/grim" -t ppm shot-end.ppm
PYTHONPATH=$(echo "$dir"/numpy/lib/python3*/site-packages) "$dir/python3/bin/python3" - "$n" <<'PY'
import sys, numpy as np
def ppm(p):
    b = open(p, 'rb').read(); parts = b.split(maxsplit=4)
    w, h = int(parts[1]), int(parts[2])
    return np.frombuffer(parts[4], np.uint8)[:w*h*3].reshape(h, w, 3).astype(np.int16)[200:880].mean(axis=2)
def shift(ref, img):
    best = None
    for dx in range(-1400, 1401):
        if dx >= 0: a, b = img[:, dx:], ref[:, :ref.shape[1]-dx]
        else: a, b = img[:, :dx], ref[:, -dx:]
        if a.shape[1] < 300: continue
        e = np.abs(a - b).mean()
        if best is None or e < best[0]: best = (e, dx)
    return best[1]
ref = ppm('shot-ref.ppm')
for i in range(1, int(sys.argv[1]) + 1):
    t = float(open(f'shot-{i}.total').read())
    m = shift(ref, ppm(f'shot-{i}.ppm'))
    print(f'held at {t:6.0f}: the picture moved {m:5d} ({"ok" if abs(m - t) <= 2 else "OFF by %+d" % (m - t)})')
print(f'let go: settled at {shift(ref, ppm("shot-end.ppm"))}')
PY
grep -E 'panic|error' server.log | tail -3 || true
REMOTE
