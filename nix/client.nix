# glidecast's client: one Rust binary (crates/client), linked against ffmpeg for video. On
# Linux, winit and wgpu open the windowing and GPU libraries at run time (dlopen), so they go
# on the binary's rpath. On macOS also Glidecast.app ($out/Applications), the same binary
# in a bundle (nix/app: Info.plist, the icon from icon.svg), signed ad hoc; a stable
# signature, for permissions that survive upgrades, is the installer's (README).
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
  librsvg,
  python3Minimal,
  rcodesign,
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
  ]
  ++ lib.optionals stdenv.hostPlatform.isDarwin [
    librsvg
    python3Minimal
    rcodesign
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

  postFixup =
    lib.optionalString stdenv.hostPlatform.isLinux ''
      patchelf --add-rpath ${lib.makeLibraryPath runtimeLibs} $out/bin/glidecast
    ''
    # After fixup's stripping: the bundle's signature covers the binary as it ends up.
    + lib.optionalString stdenv.hostPlatform.isDarwin ''
      app=$out/Applications/Glidecast.app
      mkdir -p $app/Contents/MacOS $app/Contents/Resources
      cp $out/bin/glidecast $app/Contents/MacOS/glidecast
      substitute ${./app/Info.plist} $app/Contents/Info.plist --subst-var version
      icons=$(mktemp -d)
      for px in 16 32 64 128 256 512 1024; do
        rsvg-convert -w $px -h $px ${./app/icon.svg} -o $icons/icon_$px.png
      done
      python3 ${./app/icns.py} $app/Contents/Resources/Glidecast.icns $icons
      rcodesign sign $app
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
