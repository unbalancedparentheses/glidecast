# Home Manager module: glidecast-server as a systemd user service in the graphical session.
#
#   services.glidecast-server = {
#     enable = true;
#     authorizedClients = [ "32f9…" ];  # `glidecast --fingerprint-self` on each client
#   };
#
# The session must export WAYLAND_DISPLAY to the systemd user manager (niri-session does).
# Open UDP `port` to the clients' network only (e.g. the Tailscale interface): clients must
# also hold an authorized certificate, but nothing else should reach it.
self:
{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.services.glidecast-server;
in
{
  options.services.glidecast-server = {
    enable = lib.mkEnableOption "glidecast-server, streaming this Wayland session to glidecast clients";
    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.server;
      defaultText = lib.literalExpression "glidecast.packages.\${system}.server";
    };
    listen = lib.mkOption {
      type = lib.types.str;
      default = "[::]:7420";
      example = "100.79.76.110:7420";
      description = "Address and UDP port to listen on.";
    };
    authorizedClients = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      description = ''
        Fingerprints of the clients let in (`glidecast --fingerprint-self` on each). When set,
        ~/.config/glidecast/authorized_clients is this list, read-only; when empty, the file
        is left alone for `glidecast-server allow`.
      '';
    };
    extraArgs = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [
        "--bitrate"
        "20000"
      ];
      description = "More glidecast-server options (see `glidecast-server --help`).";
    };
  };

  config = lib.mkIf cfg.enable {
    home.packages = [ cfg.package ];
    xdg.configFile."glidecast/authorized_clients" = lib.mkIf (cfg.authorizedClients != [ ]) {
      text = lib.concatMapStrings (fp: fp + "\n") cfg.authorizedClients;
    };
    systemd.user.services.glidecast-server = {
      Unit = {
        Description = "glidecast-server: this Wayland session as video, for glidecast clients";
        PartOf = [ "graphical-session.target" ];
        After = [ "graphical-session.target" ];
      };
      Service = {
        ExecStart = lib.escapeShellArgs (
          [
            (lib.getExe cfg.package)
            "--listen"
            cfg.listen
          ]
          ++ cfg.extraArgs
        );
        # Capture starts only while a client is connected; idle, it costs nothing.
        Restart = "on-failure";
        RestartSec = 3;
      };
      Install.WantedBy = [ "graphical-session.target" ];
    };
  };
}
