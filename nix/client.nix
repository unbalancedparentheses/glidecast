# glidecast's client: one Rust binary (crates/client), linked against ffmpeg for video. On
# Linux, winit and wgpu open the windowing and GPU libraries at run time (dlopen), so they go
# on the binary's rpath.
{
  lib,
  stdenv,
  rustPlatform,
  pkg-config,
  ffmpeg-headless,
  zstd,
  libGL,
  libxkbcommon,
  vulkan-loader,
  wayland,
  xorg,
  # The commit built, for `glidecast --version` and the window title (the source has no .git).
  rev ? null,
}:

let
  runtimeLibs = lib.optionals stdenv.hostPlatform.isLinux [
    libGL
    libxkbcommon
    vulkan-loader
    wayland
    xorg.libX11
    xorg.libXcursor
    xorg.libXi
    xorg.libXrandr
  ];
in
rustPlatform.buildRustPackage {
  pname = "glidecast";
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
  env = lib.optionalAttrs (rev != null) { GLIDECAST_REV = rev; };

  # Video decoding: ffmpeg (VideoToolbox on macOS, VAAPI on Linux), bound by bindgen.
  nativeBuildInputs = [
    pkg-config
    rustPlatform.bindgenHook
  ];
  # zstd: lossless tiles (nixpkgs' Rust builds link the system library).
  buildInputs = [
    ffmpeg-headless
    zstd
  ];
  # glidecast-net's tests do a QUIC handshake over loopback.
  __darwinAllowLocalNetworking = true;
  cargoBuildFlags = [ "--package=glidecast-client" ];
  # The server is its own package (nix/server.nix), with its own libraries.
  cargoTestFlags = [
    "--workspace"
    "--exclude=glidecast-server"
  ];

  postFixup = lib.optionalString stdenv.hostPlatform.isLinux ''
    patchelf --add-rpath ${lib.makeLibraryPath runtimeLibs} $out/bin/glidecast
  '';

  meta = {
    description = "glidecast's client: the desktop in a window, fitted and zoomable";
    homepage = "https://github.com/unbalancedparentheses/glidecast";
    license = with lib.licenses; [
      mit
      asl20
    ];
    platforms = lib.platforms.darwin ++ lib.platforms.linux;
    mainProgram = "glidecast";
  };
}
