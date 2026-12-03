# glidecast's server (crates/server): Linux only. ffmpeg's VAAPI encoders find the GPU's
# driver at run time through libva (on NixOS, /run/opengl-driver).
{
  lib,
  rustPlatform,
  pkg-config,
  ffmpeg-headless,
  libgbm,
  zstd,
  libva,
  libxkbcommon,
  pipewire,
  wayland,
}:

rustPlatform.buildRustPackage {
  pname = "glidecast-server";
  version = (lib.importTOML ../Cargo.toml).workspace.package.version;
  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../crates
    ];
  };
  cargoLock.lockFile = ../Cargo.lock;
  # With glidecast-probe, a headless client for testing (scripts/bench.sh).
  cargoBuildFlags = [
    "--package=glidecast-server"
    "--package=glidecast-net"
  ];
  cargoTestFlags = [
    "--package=glidecast-server"
    "--package=glidecast-proto"
    "--package=glidecast-net"
  ];

  nativeBuildInputs = [
    pkg-config
    rustPlatform.bindgenHook # ffmpeg-sys-next, pipewire-sys
  ];
  buildInputs = [
    ffmpeg-headless
    libgbm
    zstd
    libva
    libxkbcommon
    pipewire # single windows: niri's window casts (cast.rs)
    wayland
  ];

  meta = {
    description = "glidecast's server: a Wayland output as GPU-encoded video over QUIC";
    homepage = "https://github.com/unbalancedparentheses/glidecast";
    license = with lib.licenses; [
      mit
      asl20
    ];
    platforms = lib.platforms.linux;
    mainProgram = "glidecast-server";
  };
}
