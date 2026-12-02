#!/usr/bin/env bash
# The server's uinput keyboard (crates/server/src/uinput.rs), for real, in a throwaway Linux:
# a privileged Docker container (its VM's /dev/uinput; nothing reads that VM's input devices)
# makes the device, types Shift+A on it and reads the kernel's events back. NEVER on the
# desktop: a uinput keyboard there types into the live session.
#
#   scripts/test-uinput.sh     (Docker with a Linux VM: OrbStack, Docker Desktop, colima)
set -euo pipefail
case "$(uname -s)" in
  Darwin) ;;
  *) [ "${GLIDECAST_UINPUT_TEST:-}" = throwaway ] || {
       echo "not on a Mac: set GLIDECAST_UINPUT_TEST=throwaway only on a machine nobody uses" >&2
       exit 1
     } ;;
esac
docker run --rm --privileged -v gc-nix-store:/nix -v "$(git rev-parse --show-toplevel)":/src \
  -w /src -e GLIDECAST_UINPUT_TEST=throwaway nixos/nix sh -c \
  'nix --extra-experimental-features "nix-command flakes" develop -c cargo test -p glidecast-server --target-dir /tmp/t uinput -- --include-ignored 2>&1 | grep -E "^test |test result|panicked|^error"'
