self:
{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.services.kiln;
  configFile = (pkgs.formats.json { }).generate "kiln-config.json" (
    cfg.settings // { inherit (cfg) listen; }
  );
in
{
  options.services.kiln = {
    enable = lib.mkEnableOption "kiln, self-hosted CI that runs each job in a fresh KVM VM";

    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.kiln;
      defaultText = lib.literalExpression "kiln.packages.\${system}.kiln";
      description = "The kiln package.";
    };

    user = lib.mkOption {
      type = lib.types.str;
      default = "kiln";
      description = "The user kiln runs as (created). kiln runs as a systemd user service of this user, never as root.";
    };

    group = lib.mkOption {
      type = lib.types.str;
      default = "kiln";
      description = "The group of {option}`services.kiln.user` (created).";
    };

    dataDir = lib.mkOption {
      type = lib.types.str;
      default = "/var/lib/kiln";
      description = ''
        kiln's data directory (`KILN_DATA`) and the home of its user: the base image, repo caches,
        VM records, logs, tokens and `config.json`. It needs well over 15 GB free.
      '';
    };

    listen = lib.mkOption {
      type = lib.types.str;
      default = "0.0.0.0:7878";
      description = ''
        The dashboard's address. kiln answers only tailnet peers and the box itself (with the
        dashboard key), whatever the address.
      '';
    };

    openFirewall = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = "Open the port of {option}`services.kiln.listen` in the firewall.";
    };

    settings = lib.mkOption {
      type = (pkgs.formats.json { }).type;
      default = { };
      example = {
        max_vms = 4;
        repos = [ "acme/demo" ];
        egress = "filtered";
      };
      description = ''
        `config.json` fields (see docs/configuration.md), plus {option}`services.kiln.listen`.
        When set, kiln starts from this file every time: changes saved from the dashboard last
        until the next restart. Leave it empty to let the dashboard own `config.json`.
        Never put a token here (the file is world-readable in the Nix store): use
        {option}`services.kiln.environmentFile` or the dashboard.
      '';
    };

    environmentFile = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "/run/secrets/kiln.env";
      description = ''
        A file of `KEY=value` lines, such as `KILN_GITHUB_TOKEN` or `KILN_FORGE_<ID>_TOKEN`.
        kiln runs as {option}`services.kiln.user`, so that user must be able to read it
        (with sops-nix or agenix: `owner = "kiln"`).
      '';
    };

    extraPackages = lib.mkOption {
      type = lib.types.listOf lib.types.package;
      default = [ ];
      example = lib.literalExpression "[ pkgs.gh ]";
      description = "More programs on kiln's PATH.";
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion =
          lib.hasPrefix "/" cfg.dataDir
          && !lib.any (p: cfg.dataDir == p || lib.hasPrefix "${p}/" cfg.dataDir) [
            "/usr"
            "/lib"
            "/lib64"
            "/bin"
            "/etc"
            "/opt"
            "/proc"
            "/sys"
            "/nix/store"
          ];
        message = "services.kiln.dataDir must be an absolute path outside what job VMs' QEMU may read (/usr, /lib, /lib64, /bin, /etc, /opt, /proc, /sys, /nix/store).";
      }
      {
        assertion = !(cfg.settings ? listen);
        message = "services.kiln: set the dashboard address with services.kiln.listen, not settings.listen.";
      }
      {
        assertion = cfg.environmentFile == null || !lib.hasPrefix "/nix/store" cfg.environmentFile;
        message = "services.kiln.environmentFile must not be in the Nix store: it holds tokens.";
      }
    ];

    warnings = lib.optional (!config.services.tailscale.enable) ''
      services.kiln: services.tailscale is not enabled, so kiln's dashboard is reachable only from the box itself, with the dashboard key.
    '';

    users.users.${cfg.user} = {
      isSystemUser = true;
      group = cfg.group;
      home = cfg.dataDir;
      createHome = true;
      homeMode = "700";
      extraGroups = [ "kvm" ];
      # Starts the user's systemd manager at boot, which runs kiln.service.
      linger = true;
      # rootlesskit maps these for filtered egress; NixOS allocates them for normal users only.
      autoSubUidGidRange = true;
    };
    users.groups.${cfg.group} = { };

    # For the command line: sudo -u kiln KILN_DATA=<dataDir> kiln status
    environment.systemPackages = [ cfg.package ];

    networking.firewall.allowedTCPPorts = lib.optional cfg.openFirewall (
      lib.toInt (lib.last (lib.splitString ":" cfg.listen))
    );

    # A user service, as deploy/kiln.service: QEMU runs as this user, each VM in its own scope
    # (systemd-run --user), and stop and restart drain running jobs.
    systemd.user.services.kiln = {
      description = "kiln self-hosted CI (ephemeral QEMU/KVM runners)";
      wantedBy = [ "default.target" ];
      # Units in /etc/systemd/user are every user's: only kiln's user runs this one.
      unitConfig.ConditionUser = cfg.user;
      # /run/wrappers first: rootlesskit needs the setuid newuidmap and newgidmap, not shadow's.
      path = [
        "/run/wrappers"
        pkgs.qemu_kvm
        pkgs.xorriso
        pkgs.curl
        pkgs.coreutils
        pkgs.gnutar
        pkgs.gzip
        pkgs.bash
        pkgs.procps
        pkgs.util-linux
        pkgs.rootlesskit
        pkgs.slirp4netns
        pkgs.nftables
        pkgs.shadow
        config.systemd.package
      ]
      ++ lib.optional config.services.tailscale.enable config.services.tailscale.package
      ++ cfg.extraPackages;
      environment.KILN_DATA = cfg.dataDir;
      serviceConfig = {
        # Wait up to 30 s for a default route: a user unit cannot order after network-online.target.
        ExecStartPre = [
          "-${pkgs.writeShellScript "kiln-wait-route" ''
            for _ in $(seq 30); do
              while read -r _ dst _; do [ "$dst" = 00000000 ] && exit 0; done < /proc/net/route
              sleep 1
            done
          ''}"
        ]
        # With settings, config.json is the rendered file; without, the dashboard's file with `listen` set.
        ++ [
          "${pkgs.writeShellScript "kiln-config" ''
            c="$KILN_DATA/config.json"
            ${
              if cfg.settings != { } then
                ''install -m 0600 ${configFile} "$c.tmp"''
              else
                ''{ [ -s "$c" ] && cat "$c" || echo '{}'; } | ${lib.getExe pkgs.jq} --arg l ${lib.escapeShellArg cfg.listen} '.listen = $l' > "$c.tmp"''
            }
            mv -f "$c.tmp" "$c"
          ''}"
        ];
        ExecStart = "${lib.getExe cfg.package} serve";
        EnvironmentFile = lib.mkIf (cfg.environmentFile != null) cfg.environmentFile;
        TimeoutStartSec = 60;
        Restart = "on-failure";
        RestartSec = 5;
        # SIGTERM to kiln only: it drains running jobs (stop_grace_secs, at most 570 s), then the
        # rest of the cgroup is killed.
        KillMode = "mixed";
        TimeoutStopSec = 600;
        ExecStopPost = "-${config.systemd.package}/bin/systemctl --user kill --signal=SIGKILL kiln-vm-*.scope";
        UMask = "0077";
      };
    };
  };
}
