# NixOS module: search timer and download service, plus the TUI set up for them.
{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.services.mediathek;
  toml = pkgs.formats.toml { };
  system = cfg.mode == "system";
  stateDir = "/var/lib/mediathek";
  configFile = toml.generate "mediathek.toml" cfg.settings;

  # The TUI must use the same config, and with it the same database.
  tui = pkgs.symlinkJoin {
    name = "mediathek-configured";
    paths = [ cfg.package ];
    nativeBuildInputs = [ pkgs.makeWrapper ];
    postBuild = "wrapProgram $out/bin/mediathek --set-default MEDIATHEK_CONFIG ${configFile}";
    meta.mainProgram = "mediathek";
  };

  systemOptions = {
    User = "mediathek";
    Group = "mediathek";
    # Database, logs and videos belong to the group as well
    UMask = "0007";
    ProtectSystem = "strict";
    ProtectHome = "read-only";
    ReadWritePaths = [ stateDir ] ++ cfg.downloadDirs;
    PrivateTmp = true;
    PrivateDevices = true;
    NoNewPrivileges = true;
    CapabilityBoundingSet = "";
    ProtectKernelTunables = true;
    ProtectKernelModules = true;
    ProtectControlGroups = true;
    RestrictSUIDSGID = true;
    RestrictAddressFamilies = [
      "AF_INET"
      "AF_INET6"
      "AF_UNIX"
      "AF_NETLINK"
    ];
  };

  unit = {
    # Notification commands run via sh and need the usual tools
    path = [
      pkgs.bash
      pkgs.coreutils
      pkgs.curl
    ];
    # User units start for everybody otherwise, including root
    unitConfig = lib.mkIf (!system) { ConditionUser = map (u: "|${u}") cfg.users; };
  };

  units = {
    services.mediathek-download = lib.mkMerge [
      unit
      {
        description = "Mediathek downloads";
        wantedBy = [ (if system then "multi-user.target" else "default.target") ];
        after = lib.mkIf system [ "network-online.target" ];
        wants = lib.mkIf system [ "network-online.target" ];
        serviceConfig = lib.mkMerge [
          {
            ExecStart = "${lib.getExe tui} download";
            Restart = "on-failure";
            RestartSec = 30;
          }
          (lib.mkIf system systemOptions)
        ];
      }
    ];
    services.mediathek-search = lib.mkMerge [
      unit
      {
        description = "Mediathek subscriptions";
        after = lib.mkIf system [ "network-online.target" ];
        wants = lib.mkIf system [ "network-online.target" ];
        serviceConfig = lib.mkMerge [
          {
            Type = "oneshot";
            ExecStart = "${lib.getExe tui} search";
          }
          (lib.mkIf system systemOptions)
        ];
      }
    ];
    timers.mediathek-search = {
      description = "Mediathek subscriptions";
      wantedBy = [ "timers.target" ];
      timerConfig = {
        OnCalendar = cfg.searchInterval;
        # Do not ask the search server at the full hour like everybody else
        RandomizedDelaySec = "10min";
        Persistent = true;
      };
    };
  };
in
{
  options.services.mediathek = {
    enable = lib.mkEnableOption "the mediathek search and download services";

    mode = lib.mkOption {
      type = lib.types.enum [
        "system"
        "user"
      ];
      default = "system";
      description = ''
        `system`: one queue for the machine, with its own user, starting at boot.
        `user`: every user in {option}`users` has their own queue; it runs while they are
        logged in, or always with `users.users.<name>.linger = true`.
      '';
    };

    package = lib.mkOption {
      type = lib.types.package;
      default = pkgs.callPackage ./package.nix { };
      defaultText = lib.literalExpression "pkgs.callPackage ./package.nix { }";
      description = "The package to use.";
    };

    users = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [ "alice" ];
      description = "Users of the TUI. In system mode they become members of the group `mediathek`.";
    };

    downloadDirs = lib.mkOption {
      type = lib.types.listOf lib.types.path;
      default = [ ];
      example = [ "/srv/videos" ];
      description = ''
        Directories for the videos; the first one is the default target. In system mode the service
        can only write there. They must exist and be writable for the group `mediathek`.
      '';
    };

    searchInterval = lib.mkOption {
      type = lib.types.str;
      default = "hourly";
      example = "*-*-* 06,18:00";
      description = "When to run the subscriptions, see {manpage}`systemd.time(7)`.";
    };

    settings = lib.mkOption {
      type = toml.type;
      default = { };
      example = {
        download.parallel = 2;
        network.limit_mbit = 50;
      };
      description = "Contents of `config.toml`, see `config.example.toml`.";
    };
  };

  config = lib.mkIf cfg.enable (
    lib.mkMerge [
      {
        assertions = [
          {
            assertion = system || cfg.users != [ ];
            message = "services.mediathek.users must not be empty in user mode.";
          }
        ];
        environment.systemPackages = [ tui ];
        services.mediathek.settings = {
          download.mode = lib.mkDefault "service";
          paths = lib.mkMerge [
            (lib.mkIf system { state = stateDir; })
            (lib.mkIf (cfg.downloadDirs != [ ]) { target = lib.mkDefault (toString (lib.head cfg.downloadDirs)); })
          ];
        };
      }
      (lib.mkIf system {
        systemd = units // {
          # setgid: files created by the TUI belong to the group, too
          tmpfiles.rules = [ "d ${stateDir} 2770 mediathek mediathek -" ];
        };
        users.groups.mediathek.members = cfg.users;
        users.users.mediathek = {
          isSystemUser = true;
          group = "mediathek";
        };
      })
      (lib.mkIf (!system) { systemd.user = units; })
    ]
  );
}
