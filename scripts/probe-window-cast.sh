#!/usr/bin/env bash
# Can glidecast-server capture one niri window, even one that isn't on screen, with no
# dialog? niri implements GNOME's org.gnome.Mutter.ScreenCast on the session bus (what
# xdg-desktop-portal-gnome calls behind its dialog); the server, as the user, can call it
# itself: CreateSession, RecordWindow {window-id}, Start, then read the PipeWire stream.
# Here in a throwaway session on the desktop: its own session bus and PipeWire, a niri nested
# in a headless sway, a terminal on workspace 2 (not shown), and gstreamer's pipewiresrc
# taking a few frames of it into a PNG. Nothing reaches the live session.
#
# Found (niri 26.04): the nested niri serves the interface with
# `debug { dbus-interfaces-in-non-session-instances; }`, takes CreateSession and RecordWindow
# for a window on another workspace without any dialog, and fails at Start: "no GBM device
# available": niri casts only on its tty backend (Backend::gbm_device is None for winit and
# headless). So window casts can be tried only against the real session's niri.
set -euo pipefail
DESKTOP=${DESKTOP:-desktop}
ssh "$DESKTOP" bash -s <<'REMOTE'
set -e
dir=~/.cache/glidecast-probe-window-cast; mkdir -p "$dir"; cd "$dir"
rm -f ./*.log shot*.png
for p in sway:nixpkgs#sway niri:nixpkgs#niri foot:nixpkgs#foot pw:nixpkgs#pipewire \
  wp:nixpkgs#wireplumber gst:nixpkgs#gst_all_1.gstreamer gstbase:nixpkgs#gst_all_1.gst-plugins-base \
  gstgood:nixpkgs#gst_all_1.gst-plugins-good glib:nixpkgs#glib.bin; do  # links: glib-bin, gst-bin
  nix build -o "${p%%:*}" "${p#*:}" 2>/dev/null
done
printf 'output HEADLESS-1 resolution 1280x720 bg #202830 solid_color\n' > sway.config
cat > niri.kdl <<C
hotkey-overlay { skip-at-startup; }
prefer-no-csd
// niri serves its D-Bus interfaces (Mutter ScreenCast among them) only as the session's
// compositor, unless told to: a nested one is not.
debug { dbus-interfaces-in-non-session-instances; }
workspace "one"
workspace "two"
window-rule { match title="hidden"; open-on-workspace "two"; }
spawn-at-startup "$dir/foot/bin/foot" "-T" "shown" "sh" "-c" "seq 1 40; exec cat"
spawn-at-startup "$dir/foot/bin/foot" "-T" "hidden" "sh" "-c" "echo OFF-SCREEN WINDOW; seq 100 140; exec cat"
C
cat > inside.sh <<'INSIDE'
set -e
dir=$1; cd "$dir"
export XDG_RUNTIME_DIR=/run/user/$(id -u) XDG_CONFIG_HOME=$dir
export PIPEWIRE_RUNTIME_DIR=$dir/pw-run; mkdir -p "$PIPEWIRE_RUNTIME_DIR"
export PATH=$dir/glib-bin/bin:$dir/pw/bin:$PATH
stop() { pkill -f '[g]lidecast-probe-window-cast/' || true; }
trap stop EXIT
nohup timeout 90 "$dir/pw/bin/pipewire" > pipewire.log 2>&1 < /dev/null &
sleep 1
nohup timeout 90 "$dir/wp/bin/wireplumber" > wireplumber.log 2>&1 < /dev/null &
before=$(ls "$XDG_RUNTIME_DIR" | grep -E '^wayland-[0-9]+$' || true)
gpu=$(ls /dev/dri/renderD* | head -1)
WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDER_DRM_DEVICE=$gpu WAYLAND_DISPLAY= \
  SWAYSOCK=$XDG_RUNTIME_DIR/glidecast-probe-window-cast-sway.sock \
  nohup timeout 90 "$dir/sway/bin/sway" -c "$dir/sway.config" > sway.log 2>&1 < /dev/null &
sleep 3
sw=$(comm -13 <(echo "$before") <(ls "$XDG_RUNTIME_DIR" | grep -E '^wayland-[0-9]+$') | head -1)
WAYLAND_DISPLAY=$sw NIRI_SOCKET= nohup timeout 85 "$dir/niri/bin/niri" -c "$dir/niri.kdl" \
  > niri.log 2>&1 < /dev/null &
for _ in $(seq 1 40); do
  nd=$(grep -oE 'listening on Wayland socket: wayland-[0-9]+' niri.log | grep -oE 'wayland-[0-9]+$' || true)
  [ -n "$nd" ] && break; sleep 0.5
done
export WAYLAND_DISPLAY=$nd
sleep 3
export NIRI_SOCKET=$(ls "$XDG_RUNTIME_DIR"/niri."$WAYLAND_DISPLAY".*.sock | head -1)
"$dir/niri/bin/niri" msg -j windows > windows.json
"$dir/niri/bin/niri" msg -j workspaces > workspaces.json
hid=$(grep -oE '"id":[0-9]+,"title":"hidden"' windows.json | grep -oE '[0-9]+' | head -1)
echo "hidden window: $hid"
M=org.gnome.Mutter.ScreenCast
sess=$(gdbus call --session -d $M -o /org/gnome/Mutter/ScreenCast -m $M.CreateSession '{}' | grep -oE "/[^']+")
echo "session: $sess"
stream=$(gdbus call --session -d $M -o "$sess" -m $M.Session.RecordWindow "{'window-id': <uint64 $hid>, 'cursor-mode': <uint32 0>}" | grep -oE "/[^']+")
echo "stream: $stream"
timeout 8 gdbus monitor --session -d $M -o "$stream" > monitor.log 2>&1 &
sleep 0.5
gdbus call --session -d $M -o "$sess" -m $M.Session.Start
sleep 2
node=$(grep -oE 'PipeWireStreamAdded \(uint32 [0-9]+' monitor.log | grep -oE '[0-9]+$' || true)
echo "pipewire node: ${node:-none}"
gdbus call --session -d $M -o "$stream" -m org.freedesktop.DBus.Properties.GetAll $M.Stream || true
if [ -n "$node" ]; then
  GST_PLUGIN_SYSTEM_PATH_1_0=$dir/pw/lib/gstreamer-1.0:$dir/gstbase/lib/gstreamer-1.0:$dir/gstgood/lib/gstreamer-1.0 \
    timeout 15 "$dir/gst-bin/bin/gst-launch-1.0" -q pipewiresrc path="$node" num-buffers=3 ! videoconvert ! pngenc snapshot=false ! \
    multifilesink location="$dir/shot%d.png" > gst.log 2>&1 || echo "gst failed: $(tail -3 gst.log)"
  ls -la shot*.png 2>/dev/null || echo "no frames"
fi
grep -iE "cast|error" niri.log | tail -5 || true
INSIDE
exec "$(command -v dbus-run-session)" -- bash inside.sh "$dir"
REMOTE
