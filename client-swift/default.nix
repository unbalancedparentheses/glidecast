# deskview (main.swift has the what): Swift, AppKit + Metal, zlib for VNC's ZRLE. Plain
# swiftc, no SwiftPM: four files, no dependencies. The Mac only.
{ lib, stdenv, swift, zlib }:

stdenv.mkDerivation {
  pname = "deskview";
  version = "0.1.0";
  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.fileFilter (f: f.hasExt "swift" || f.hasExt "h") ./.;
  };
  nativeBuildInputs = [ swift ];
  # swiftc's C importer doesn't see the stdenv's include flags: zlib's paths are given here.
  buildPhase = ''
    runHook preBuild
    swiftc -O RFB.swift Niri.swift DeskView.swift main.swift -import-objc-header bridge.h \
      -Xcc -I${zlib.dev}/include -L${zlib}/lib -lz -o deskview
    runHook postBuild
  '';
  installPhase = ''
    runHook preInstall
    install -Dm755 deskview $out/bin/deskview
    runHook postInstall
  '';
  meta = {
    platforms = lib.platforms.darwin;
    mainProgram = "deskview";
  };
}
