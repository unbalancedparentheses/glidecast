{
  description = "glidecast: a map of your desktop, not a monitor cable";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "aarch64-darwin"
        "x86_64-darwin"
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAll = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      # `nix build` / `nix run`: the client (macOS and Linux).
      # `nix build .#server` (Linux): the server.
      packages = forAll (
        pkgs:
        rec {
          client = pkgs.callPackage ./nix/client.nix {
            rev = self.shortRev or self.dirtyShortRev or null;
          };
          default = client;
        }
        // nixpkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          server = pkgs.callPackage ./nix/server.nix { };
        }
      );

      # Home Manager: `services.glidecast-server` (nix/hm-module.nix).
      homeManagerModules.default = import ./nix/hm-module.nix self;

      # `nix develop`: the Rust toolchain, and on Linux the libraries a `cargo run` opens.
      devShells = forAll (pkgs: {
        default = pkgs.mkShell {
          packages = with pkgs; [
            cargo
            rustc
            clippy
            rustfmt
            rust-analyzer
            pkg-config
            ffmpeg-headless.dev
            # ffmpeg-sys-next runs bindgen: libclang, and the C library's headers.
            rustPlatform.bindgenHook
          ]
          ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [
            libgbm
            libva
            libxkbcommon
            pipewire
            wayland
          ];
          LD_LIBRARY_PATH = pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux (
            pkgs.lib.makeLibraryPath (
              with pkgs;
              [
                libGL
                libxkbcommon
                vulkan-loader
                wayland
                xorg.libX11
                xorg.libXcursor
                xorg.libXi
                xorg.libXrandr
              ]
            )
          );
        };
      });
    };
}
