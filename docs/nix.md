# Nix and NixOS

The repository is a flake. It builds the same `kiln` binary as the release tarballs and has a NixOS module, `services.kiln`, that runs it the way [`deploy/kiln.service`](../deploy/kiln.service) does: as a systemd user service of a dedicated unprivileged user, with `/dev/kvm`, a private data directory and each job VM in its own scope.

| Output | |
|---|---|
| `packages.<system>.kiln`, `.default` | the binary (`x86_64-linux`, `aarch64-linux`) |
| `nixosModules.kiln`, `.default` | `services.kiln` |
| `checks.<system>.package` | the build, with `cargo test` |
| `checks.<system>.module` | a NixOS VM test of the module (needs KVM) |

## The package

```sh
nix run github:Bunty9/kiln -- --version
nix profile install github:Bunty9/kiln
```

Pin a release with `github:Bunty9/kiln/v0.2.8`. A kiln running from the Nix store never updates itself: Settings › Updates says so and **Check now** and **Update** are gone. Update it by updating the flake input and rebuilding.

## The NixOS module

```nix
# flake.nix
{
  inputs.kiln.url = "github:Bunty9/kiln";
  inputs.kiln.inputs.nixpkgs.follows = "nixpkgs";

  outputs = { nixpkgs, kiln, ... }: {
    nixosConfigurations.box = nixpkgs.lib.nixosSystem {
      modules = [
        kiln.nixosModules.default
        {
          services.kiln = {
            enable = true;
            environmentFile = "/run/secrets/kiln.env"; # KILN_GITHUB_TOKEN=...
            settings = {
              repos = [ "acme/demo" ];
              max_vms = 4;
            };
          };
          services.tailscale.enable = true;
        }
      ];
    };
  };
}
```

| Option | Default | |
|---|---|---|
| `enable` | `false` | |
| `package` | this flake's `kiln` | |
| `user`, `group` | `"kiln"` | created; the user is in `kvm`, lingers (its systemd manager starts at boot) and has subordinate uid and gid ranges for filtered egress |
| `dataDir` | `"/var/lib/kiln"` | `KILN_DATA` and the user's home, mode 0700. It needs well over 15 GB free: the base image, a cache disk per repo, the Docker mirror. It cannot be under a path job VMs' QEMU may read (`/usr`, `/etc`, `/opt`, `/nix/store` and the like) |
| `listen` | `"0.0.0.0:7878"` | the dashboard's address, written into `config.json` at every start (a change saved from the dashboard lasts until the next restart) |
| `openFirewall` | `false` | open `listen`'s port |
| `settings` | `{}` | `config.json` fields ([configuration.md](configuration.md)) |
| `environmentFile` | `null` | `KILN_GITHUB_TOKEN`, `KILN_FORGE_<ID>_TOKEN` |
| `extraPackages` | `[]` | more programs on kiln's PATH, such as `pkgs.gh` |

QEMU, `qemu-img`, `xorriso`, `curl`, rootlesskit, slirp4netns, nftables, systemd and, when `services.tailscale` is on, `tailscale` are on the service's PATH.

**`settings` or the dashboard.** With `settings` set, every start of the service writes them (with `listen`) to `<dataDir>/config.json`, mode 0600. Changes saved from the dashboard work until the next restart or `nixos-rebuild switch`, then the module's settings are back. Leave `settings` empty and the dashboard owns `config.json`, except `listen`. Fields you leave out keep kiln's defaults.

**Secrets.** Never put a token in `settings`: it ends up in the world-readable Nix store. Use `environmentFile`, which the `kiln` user must be able to read, because kiln runs as that user, not root: with sops-nix, `sops.secrets."kiln.env".owner = "kiln";`, with agenix, `age.secrets.kiln-env.owner = "kiln";`. Tokens, a GitHub App and notification destinations saved from the dashboard live in the data directory as on any install.

## First run

1. `nixos-rebuild switch`. kiln starts; until there is an image, the Overview says "Base image not baked".
2. Bake the image, from the dashboard (**Bake image**) or as the `kiln` user:

   ```sh
   sudo -u kiln KILN_DATA=/var/lib/kiln kiln bake
   ```

   The bake downloads Ubuntu's cloud image, the Actions runner and Node at run time, as on any install. That is where Nix's reproducibility ends: the image is not a Nix derivation, and kiln also downloads the Docker registry binary for its mirror on first use.
3. Open the dashboard. kiln answers only its tailnet and the box itself. On the box: `curl -H "x-kiln-key: $(sudo cat /var/lib/kiln/dashboard.key)" http://127.0.0.1:7878/api/state`. For **Serve over HTTPS**, let the `kiln` user run `tailscale serve` once: `sudo tailscale set --operator=kiln`.

The command line works as the `kiln` user with its data directory:

```sh
sudo -u kiln KILN_DATA=/var/lib/kiln kiln status
sudo -u kiln KILN_DATA=/var/lib/kiln kiln jobs
```

For diagnostics use Settings › Diagnostics (or `GET /api/doctor`): it runs in the service, with the service's PATH. `kiln doctor` from a shell looks for QEMU and the other tools on that shell's PATH, which on NixOS does not have them.

Logs: `sudo journalctl _SYSTEMD_USER_UNIT=kiln.service`.

## Restarts and upgrades

`nixos-rebuild switch` restarts kiln when its unit changed (a new package or new settings). A restart drains like `systemctl --user restart kiln`: no new VMs, running jobs get `stop_grace_secs` (default 25, at most 570) and are then killed. On a busy box, set `max_vms` to 0 and wait, use **Restart when idle** after switching, or keep switches from restarting kiln:

```nix
systemd.user.services.kiln.restartIfChanged = false;
```

**Restart when idle** re-executes the binary that is running, so it does not pick up a new generation; a restart of the unit does.

Turning the module off stops kiln and leaves the data directory. Back it up without `vms/`, `cache/` and `registry/data/`, which kiln rebuilds.

## How it differs from other installs

- **Landlock.** Job VMs' QEMU may read `/nix/store`, where NixOS keeps QEMU, its libraries and firmware ([SECURITY.md](../SECURITY.md#vmm-confinement)). The store is world-readable; kiln's secrets stay in the 0700 data directory.
- **No hardening directives on the unit.** `NoNewPrivileges`, `RestrictSUIDSGID`, `ProtectSystem`, `PrivateTmp`, `PrivateDevices` and the like either drop the setuid `newuidmap` that filtered egress needs or, in a user service, put kiln in a user namespace where `/dev/kvm` and rootlesskit fail. The unit keeps the shipped one's settings: `UMask=0077`, `KillMode=mixed`, `TimeoutStopSec=600`.
- **No macOS.** nix-darwin is not packaged.

## Testing the module

```sh
nix build .#kiln
nix build .#checks.x86_64-linux.module -L
```

The VM test starts the module with `max_vms = 0` and checks that the service runs as `kiln` (and not for another lingering user), that the data directory and `config.json` are private, that the command line reaches the service, that self-update is off, and that `kiln doctor` finds QEMU with its seccomp sandbox, Landlock and per-VM scopes. It cannot run a job: that needs a baked image and network.
