# Nix packaging and a NixOS module

Status: **plan, nothing implemented**. No `flake.nix`, Nix expression, module or service code is
part of this change. Everything below was checked against kiln 0.2.7 (`391d851`) and the current
[`docs/configuration.md`](../configuration.md) and [`docs/architecture.md`](../architecture.md).

The goal is a flake that builds the same `kiln` binary the release tarballs ship, plus a
`services.kiln` NixOS module that runs it the way [`deploy/kiln.service`](../../deploy/kiln.service)
does: rootless, one dedicated user, `/dev/kvm`, a persistent data directory, and a dashboard only
its tailnet can reach.

## Goals

- Build `kiln` from the tagged source with Nix, offline in the sandbox, on `x86_64-linux` and
  `aarch64-linux`, with a result that is byte-identical across rebuilds.
- Run it as a NixOS service under a dedicated unprivileged user, with a declarative package,
  data directory, configuration and secret handling, and a stop/restart path that drains jobs the
  way the shipped unit does.
- Keep the security model intact: no root, no setuid helper, QEMU still confined by seccomp and
  Landlock, per-VM systemd scopes still available.
- Make the NixOS story discoverable: a short user-facing page, README row, and CI that proves the
  package and the module evaluate and start.
- Stay small. The repository is deliberately a handful of Rust files; add Nix files and docs,
  not a second build system for the dashboard or guest image.

## Non-goals

- Packaging the base image, Ubuntu cloud image, `actions/runner`, Node or the Docker registry
  binary as Nix derivations. kiln bakes and downloads those at runtime by design (see
  [What Nix cannot own](#what-nix-cannot-own)).
- A NixOS module for the guest side, a kiln NixOS *VM* image, or running jobs on NixOS guests.
  Guests stay Ubuntu 24.04.
- nix-darwin or macOS packaging. The Apple Silicon build is experimental and its update flavor
  differs ([docs/apple-silicon.md](../apple-silicon.md)).
- Replacing kiln's self-update with `nix flake update` in this phase. The plan is to disable it
  under Nix and document upgrades as rebuilds.
- Automating `kiln bake` during activation. It needs network, 5 to 10 minutes and a running
  `serve` context; it stays a documented first-run step, optionally with a `systemd` oneshot
  later.
- Changing kiln's runtime behaviour beyond the two enablers in
  [Phase 1](#phase-1--upstream-enablers).

## What the package has to respect

### The binary

- One Rust binary, `kiln`, crate `kiln-ci`, edition 2024, `rust-version = "1.89"`
  ([`Cargo.toml`](../../Cargo.toml)). `Cargo.lock` is committed.
- The dashboard, the service worker and the guest cloud-init recipe (`guest/user-data.yaml`) are
  embedded with `include_str!` (`src/web.rs:463`, `src/vm.rs:2895`); there is no runtime asset
  directory, no `build.rs`, and the build id is a hash of the embedded page, the service worker
  and the version (`src/web.rs:469`). Two builds of the same tree are therefore reproducible
  without a git hash or timestamp, and the guest recipe ships inside the binary, not beside it.
- `[profile.release]` sets `strip = true` and `lto = "thin"`. A Nix build keeps that profile; a
  Nix `strip` on top is harmless.
- Only the Linux build matters here. `confine.rs` is `cfg(target_os = "linux")`; macOS has no
  Landlock (README, [SECURITY.md](../../SECURITY.md#vmm-confinement)).

### The host

These are the runtime contracts the module has to satisfy. They come from code, not docs, so
they are the ones that will break first.

| Requirement | Where it lives | Consequence for NixOS |
|---|---|---|
| `/dev/kvm` readable and writable, user in the `kvm` group | `src/platform.rs:49`, README Requirements | dedicated user with `extraGroups = [ "kvm" ]`; kernel KVM modules loaded |
| Rootless: no root, no setuid helper | README, `deploy/kiln.service` | user unit, or a system unit with `User=kiln` (see [Service model](#service-model)) |
| A working **user** systemd manager for per-VM scopes (`systemd-run --user --scope`, `systemctl --user kill`) | `src/resil.rs:28`, `src/resil.rs:126` | linger for the service user; scopes silently degrade to no scopes if the manager is missing |
| Data directory mode 0700, created at every start | `src/main.rs:766` | state dir under `/var/lib`, owned by the service user |
| Data directory must **not** be under `/usr`, `/lib`, `/lib64`, `/bin`, `/etc`, `/opt`, `/proc`, `/sys` | `src/main.rs:797`, `src/confine.rs:38` | `/var/lib/kiln` is fine; never `/opt/kiln` or a store path |
| Dashboard reachable only through Tailscale, or from the box itself with `<data>/dashboard.key` | `src/web.rs:436` and guard docs | `services.tailscale` recommended, firewall closed by default |
| Job VMs' QEMU may read only a fixed allow-list: `/usr`, `/lib`, `/lib64`, `/bin`, `/etc`, `/opt`, `/proc`, `/sys`, the VM dir, the images dir, the repo cache, `/dev/kvm` and a few character devices | `src/confine.rs:38`, `src/confine.rs:47` | **blocker on NixOS**: QEMU and its libraries live in `/nix/store`, which is not on that list (see [Landlock and `/nix/store`](#landlock-and-nixstore)) |
| Self-update writes `<exe>.new` and `<exe>.prev` next to the running binary | `src/update.rs:437` | impossible from a read-only store path; updates must be disabled or fail with a clear message |
| External programs, by bare name on `PATH` | `src/vm.rs`, `src/mirror.rs`, `src/resil.rs`, `src/update.rs` | service `path` must contain every one of them (table below) |
| Bake downloads Ubuntu's cloud image, kernel and `actions/runner`; `serve` downloads the Docker registry binary on first use | `src/vm.rs:2628`, `src/vm.rs:2756`, `src/mirror.rs:15` | network and writable state at runtime, outside any Nix derivation |
| Telemetry is opt-in and off until chosen | `docs/configuration.md` Privacy | nothing to do; the module may set `DO_NOT_TRACK=1` if asked |

Host programs kiln spawns, and the package that provides each on NixOS:

| Program | Used for | NixOS package |
|---|---|---|
| `qemu-system-x86_64` / `qemu-system-aarch64`, `qemu-img` | job and bake VMs, overlays | `qemu` |
| `xorriso` | cloud-init seed ISO during bake | `xorriso` |
| `curl` | cloud image, runner, Node, registry, update downloads | `curl` |
| `tar`, `gzip` (via tar), `sha256sum`, `base64`, `df`, `du`, `chmod`, `env`, `ps` | downloads, disk gates, doctor, host stats | `coreutils`, `gnutar`, `gzip`, `procps` |
| `sh`, `bash` | egress namespace script, region wrapper, guest test helpers | `bash` |
| `nft`, `rootlesskit`, `slirp4netns`, `setpriv` (util-linux), `newuidmap`/`newgidmap` (shadow) | filtered egress only | `nftables`, `rootlesskit`, `slirp4netns`, `util-linux`, `shadow` |
| `systemd-run`, `systemctl` | per-VM scopes, stop cleanup | systemd (system) |
| `tailscale` | dashboard identity, Serve over HTTPS, doctor | `tailscale` |
| `gh` | last-resort token source in `kiln doctor`/`serve` | optional, `gh` |

`kiln doctor` already reports most of these (`src/vm.rs:3150` onward), so the module's acceptance
test can lean on it instead of duplicating checks.

### What Nix cannot own

Three things are deliberately outside the store, and the module has to make that explicit rather
than pretend otherwise:

1. **The data directory.** Base image, kernel, repo caches, Docker mirror, VM records, logs,
   config, tokens. Mutable state in `/var/lib/kiln`, never a store path.
2. **The bake.** `kiln bake` pulls a pinned Ubuntu 24.04 cloud image and the latest
   `actions/runner`, checks Node against `SHASUMS256.txt`, and freezes the result. It is a
   network operation with its own version pinning, not a build step. This is the line where Nix
   reproducibility stops, and the plan should say so in the user docs instead of implying the
   whole system is reproducible.
3. **The Docker registry binary.** kiln pins registry v3.1.2 by SHA-256 and only downloads it when
   `<data>/bin/registry` is missing (`src/mirror.rs:87`). Pre-seeding a nixpkgs build would put a
   binary kiln did not verify in that path; nixpkgs' build is not byte-identical to the upstream
   release tarball. Leave it to kiln.

If offline operation becomes a requirement later, the smallest upstream change is a configurable
`base_image`/`base_kernel` pair plus a configurable registry binary path, not a guest-image
derivation. That is Phase 5 material.

## Packaging

### Flake layout

```
flake.nix                     inputs: nixpkgs (+ maybe flake-utils); outputs below
nix/package.nix               buildRustPackage for kiln
nix/module.nix                services.kiln
nix/tests/default.nix         module eval and nixosTest checks (see Testing)
flake.lock                    committed
```

Outputs:

| Output | Contents |
|---|---|
| `packages.<system>.kiln` | the binary; `default` aliases it |
| `packages.<system>.default` | same |
| `nixosModules.kiln`, `nixosModules.default` | the module |
| `checks.<system>.*` | build, lint, module eval, VM test |
| `devShells.<system>.default` | Rust toolchain, `nixfmt`, `statix`/`deadnix`, `cargo-deny` if wanted |
| `formatter.<system>` | `nixfmt-rfc-style` |

Keep it in this repository, not a separate flake repo: the binary embeds files from this tree and
the repository already ships `deploy/kiln.service` and `deploy/kiln.plist`. A separate repo would
immediately drift on the embedded dashboard and the guest recipe version.

### Building the package

`rustPlatform.buildRustPackage` with `cargoLock.lockFile = ../Cargo.lock` (or
`useFetchCargoVendor = true` where nixpkgs expects the newer vendor-fetching mode) and
`cargoBuildFlags = [ "--locked" ]`. No `build.rs`, no pkg-config, no protoc, no Node at build
time: `ring` compiles its C with the stdenv compiler, which is already in the build inputs.

```nix
# shape, not final code
rustPlatform.buildRustPackage {
  pname = "kiln";
  inherit version;                     # from Cargo.toml, kept in one place
  src = ./..;
  cargoLock.lockFile = ../Cargo.lock;
  cargoBuildFlags = [ "--locked" ];
  nativeCheckInputs = [ bash coreutils findutils python3 ];
  preCheck = ''
    export HOME=$TMPDIR
  '';
  meta = {
    description = "Self-hosted CI: one fresh rootless KVM VM per GitHub Actions, GitLab or Gitea job";
    homepage = "https://github.com/Bunty9/kiln";
    license = with lib.licenses; [ mit asl20 ];
    mainProgram = "kiln";
    platforms = lib.platforms.linux;
  };
}
```

Decisions to settle in the PR: `pname = "kiln"` (binary and README) while the crate is
`kiln-ci`; `meta.platforms = linux` even though the repo builds macOS, because no Nix packaging is
planned there.

### Reproducibility

- `Cargo.lock` fixes the dependency graph; the fixed-output cargo derivation fixes the bytes. The
  build runs with no network.
- The only inputs embedded in the binary are `Cargo.toml`'s version, `src/dashboard.html`,
  `assets/sw.js` and `guest/user-data.yaml`; the build id is the content hash of the first three,
  so no timestamp or git revision leaks in.
- The release profile is part of the derivation's source, not environment-dependent.
- Acceptance: `nix build .#kiln` twice, compare `nix path-info --derivation` /
  `nix build --rebuild`; the output path must not change. If nixpkgs' `strip` starts rewriting
  anything, `dontStrip = true` keeps the profile's own stripping.
- The musl flavors are irrelevant here. Nix links against the pinned glibc from nixpkgs, so the
  `glibc 2.39` floor in the README does not apply to this build.

### Tests inside the build

`cargo test --locked` runs in `checkPhase` as on the GitHub-hosted `check` workflow. The tests are
self-contained: forge fixtures are mocked, guest tests are gated by `KILN_REQUIRE_GUEST_TESTS`
and skip when `bash` is too old, and the Landlock test skips when the kernel has no Landlock
(`src/confine.rs:244`). Provide `bash`, `coreutils`, `findutils` and `python3` in
`nativeCheckInputs`, set `HOME=$TMPDIR`, and leave `KILN_REQUIRE_LANDLOCK` unset so the sandbox
cannot turn a kernel limitation into a build failure. `cargo fmt --check` and
`cargo clippy --all-targets --locked -- -D warnings` belong in a separate `checks` derivation, not
in `checkPhase`, so a lint failure does not look like a test failure. The dashboard's JavaScript
check needs `nodejs` and is a third check, mirroring `.github/workflows/check.yml`.

## NixOS module

### Service model

kiln is designed as a rootless systemd *user* service: the shipped unit installs under
`~/.config/systemd/user`, uses `loginctl enable-linger`, and QEMU runs as that user with seccomp
and Landlock. The module should keep that model:

```nix
users.users.kiln = {
  isSystemUser = true;
  group = "kiln";
  home = "/var/lib/kiln";
  createHome = true;
  extraGroups = [ "kvm" ];
  linger = true;                       # user manager at boot, `systemctl --user` works
};
systemd.user.services.kiln = { wantedBy = [ "default.target" ]; /* ... */ };
```

Why not a system unit with `User=kiln`:

- `is_root()` in `src/resil.rs:38` decides whether those calls take `--user`. A system unit
  keeps `is_root() == false`, so kiln still calls `systemctl --user` and `systemd-run --user`. Without a running user manager those calls fail: scopes silently fall
  back (no OOM isolation) and `ExecStopPost` cannot reap leftovers. A system unit would have to
  export `XDG_RUNTIME_DIR=/run/user/<uid>` and the user bus address and order after
  `user@<uid>.service`, which is more fragile than using the user unit upstream already ships.
- Running kiln as root makes `is_root()` true and the system manager take over, but it drops the
  rootless premise (README, SECURITY.md) for no gain.

The cost of the user-unit choice is start ordering: a user unit cannot order after
`network-online.target`. The upstream unit already handles it with a 30 s default-route wait in
`ExecStartPre` plus kiln's own network retries, so the module copies those two settings instead of
inventing ordering. Logs go to the user journal: `journalctl --user -u kiln`.

### Options

Proposed surface. Convenience options map to `config.json` fields; anything not covered goes in
`settings`/`extraConfig`.

| Option | Type / default | Maps to | Notes |
|---|---|---|---|
| `enable` | bool / `false` | — | service, user, unit |
| `package` | package / this flake's `kiln` | — | override for testing |
| `user`, `group` | str / `"kiln"` | — | system user, no login shell |
| `stateDir` | path / `"/var/lib/kiln"` | `KILN_DATA` | data directory; must not be under `/usr`, `/lib`, `/bin`, `/etc`, `/opt`, `/proc`, `/sys` |
| `listen` | str / `"0.0.0.0:7878"` | `listen` | upstream's default; the guard still refuses non-tailnet peers, so firewall and bind address are the only reach controls |
| `openFirewall` | bool / `false` | — | opens only `listen`'s TCP port; off by default |
| `settings` | attrs / `{}` | rest of `config.json` | validated by kiln at startup; e.g. `repos`, `max_vms`, `egress`, `bake_node_versions` |
| `configFile` | null or path / `null` | replaces `settings` | for an externally managed `config.json`; mutually exclusive with a non-empty `settings` |
| `environmentFile` | null or path / `null` | `EnvironmentFile` | `KILN_GITHUB_TOKEN`, `KILN_FORGE_<ID>_TOKEN`; sops-nix/agenix friendly |
| `environment` | attrs / `{}` | `Environment` | non-secret knobs only (`RUST_LOG`, `DO_NOT_TRACK`) |
| `extraPackages` | list / `[]` | service `path` | e.g. an extra `gh`, a wrapped `qemu` |
| `bakeTools` | bool / `true` | service `path` | adds `xorriso` and `curl`; only needed for `kiln bake` |
| `filteredEgressDeps` | bool / `true` | service `path` | `rootlesskit`, `slirp4netns`, `nftables`, `util-linux`, `shadow` |
| `hardening` | bool / `true` | unit settings | the conservative subset that is known to work (see Security) |
| `restartIfChanged` | bool / `true` | — | a rebuild restarts the unit and therefore drains/kills jobs, see below |

Fixed unit settings, copied from [`deploy/kiln.service`](../../deploy/kiln.service) because kiln
depends on them: `Restart=on-failure`, `RestartSec=5`, `KillMode=mixed`,
`TimeoutStopSec=600`, `UMask=0077`, `TimeoutStartSec=60`, the default-route `ExecStartPre`, and
`ExecStopPost = systemctl --user kill --signal=SIGKILL 'kiln-vm-*.scope'`. kiln reads
`TimeoutStopSec` at startup and shortens `stop_grace_secs` to fit, so leaving it at 600 keeps the
documented 570 s ceiling.

Not exposed on purpose: `vm_disk_gb` is a bake-time setting, `auto_rebake`/`auto_update` are
network/update policy, and most fields are live-editable from the dashboard. They belong in
`settings` when someone wants them declarative.

`assertions`:

- `stateDir` is absolute and not under the read-only system trees above.
- `settings` and `configFile` are not both set.
- `settings.listen` is not also set: the `listen` option is the single source for the bind
  address (the module renders it into `config.json`), so the firewall and the config cannot
  disagree.

`warnings` (not assertions, because the module can still run):

- `services.tailscale.enable` is false: the dashboard is then reachable only from the box with
  the key, and `kiln doctor` will report the tailnet checks as failures.
- The service user is not in `kvm`: every launch will fail with `/dev/kvm` permission denied.

Also document one manual step the module cannot do: `tailscale set --operator=kiln` (or running
`tailscale serve` as root) so the dashboard's **Serve over HTTPS** toggle works. Without it, kiln's
`tailscale serve` call is refused. Setting it from a systemd `ExecStartPre` would need root and
would change tailscaled's global operator; leave it to the operator and say so.

### Configuration source of truth

kiln saves `config.json` atomically (`.tmp` then rename) from the dashboard, and hand edits are
read only at startup. A symlink to `/etc` or the store therefore cannot work: the first dashboard
save replaces the symlink with a real file, and the next rebuild would silently disagree with it.

Plan: render `config.json` in the data directory before `kiln serve` starts, from `settings` or
`configFile`, on every unit start (a `preStart` script writing `config.json.tmp` then renaming).
Rules:

- A restart or `nixos-rebuild switch` reapplies the declarative file.
- Live dashboard edits still work until then; they are lost on restart. The docs must say that
  plainly.
- `configFile = null` and an empty `settings` means "leave `config.json` alone", i.e. the
  dashboard owns it. That is the escape hatch for people who want the dashboard as the source of
  truth.
- Unknown fields are ignored by kiln and validation errors name the field, so a bad `settings`
  fails at the next service start, not at evaluation time. An activation-time
  `kiln --version`-style config check does not exist; if that is wanted, propose a
  `kiln config check` subcommand upstream rather than parsing JSON in the module.

### Secrets

- Preferred: `environmentFile` with `KILN_GITHUB_TOKEN` and/or `KILN_FORGE_<ID>_TOKEN`, which
  kiln never writes to disk and which win over dashboard-saved tokens on restart
  ([configuration.md](../configuration.md#github-token)).
- The dashboard may instead save `<data>/token`, `<data>/forges/<id>.token`, `<data>/app.pem`,
  `<data>/notify.json` and its own `dashboard.key` into the 0700 data directory. That is state,
  not declarative configuration: never back it up into the store, and do not let a `settings`
  render overwrite it.
- The module cannot express a GitHub App: `app.pem` is created by the App flow and stored 0600 in
  the data dir. Document the dashboard flow instead of inventing an option.
- Never put a token in `environment` (world-readable in the unit file and `/proc`). Do not add a
  `token` option that writes `<data>/token` from the store.

### Data and lifecycle

- `users.users.kiln.home = stateDir`, `homeMode = "0700"`. kiln chmods the data dir 0700 at every
  start anyway (`src/main.rs:766`), but the parent should not be looser.
- The unit must not run with `PrivateTmp=true` or a private `/var/lib`: QEMU needs the data dir
  and the VM scopes need the user manager. Keep the sandboxing conservative (below).
- On `enable = false`, stop the service and leave `stateDir` in place. Deleting it would destroy
  baked images, caches and tokens; if a cleanup option is wanted, make it an explicit
  `stateDirAction` or an operator command, never the default.
- `nixos-rebuild switch` restarts a changed unit. That is upstream's `systemctl --user restart
  kiln`: it drains for `stop_grace_secs` (default 25 s, up to 570) and then kills running jobs.
  The docs must repeat CONTRIBUTING's warning: set `max_vms = 0` (or wait) before switching on a
  busy box, or use the dashboard's **Restart when idle**. Where practical, keep cosmetic option
  changes from changing `ExecStart` so systemd does not restart needlessly.
- Disk: the state directory needs the documented 15 GB free gate, plus the base image (a 40 GB
  sparse virtual disk by default), one 30 GB cache disk per repo and a 20 GB Docker mirror cap.
  Plan for well over the 15 GB gate; the docs should say so, not the module.
- The data directory must not be a symlink chain into `/nix/store`; `confine::exposed`
  canonicalizes before checking, so a store-backed state dir would also break the 0700 model.
- Reaching the dashboard: with `openFirewall = false` and no `tailscale serve`, only the box
  itself can connect (`x-kiln-key`). The docs should offer the three normal routes: `tailscale
  serve` over HTTPS (needs `tailscale set --operator=kiln` once), `openFirewall = true` with the
  tailnet-only guard still refusing outsiders, or
  `networking.firewall.interfaces."tailscale0".allowedTCPPorts = [ 7878 ]` for direct tailnet
  HTTP.

## Security

### Landlock and `/nix/store`

This is the one hard blocker for NixOS and the first upstream change.

`kiln __confine` applies a Landlock ruleset to itself, then `exec`s QEMU. The rules grant read
(including execute) only for `/usr`, `/lib`, `/lib64`, `/bin`, `/etc`, `/opt`
(`src/confine.rs:38`). On NixOS, `qemu-system-x86_64`, its dynamic loader and its firmware/ROM
files live under `/nix/store`, and what `PATH` resolves is either a `/nix/store` path directly
(service `path = [ pkgs.qemu ]`) or a `/run/current-system/sw` symlink into the store. Neither is
readable under the ruleset, so the `exec` fails and every job VM start fails — before QEMU even
runs. On a non-NixOS host the same paths exist as real directories, which is why
this has never come up.

Options, in order of preference:

1. **Add `/nix/store` (read-only, with `Execute`) to the system read list when it exists.** One
   small change in `confine.rs`, no new configuration, and it matches what NixOS expects: the
   store is world-readable by definition, so this does not expose kiln's secrets, which live in
   the data directory. It does let a compromised QEMU read any package in the store, which is the
   normal NixOS trust model.
2. **An env-var extension point** (`KILN_CONFINE_READ=/nix/store:/run/current-system`), set by the
   module. Narrower if only the QEMU closure is passed, but the closure is dozens of paths and a
   module would have to compute them; a blanket store rule is simpler and no less secure in
   practice.
3. Bake the store path in at build time. Rejected: the release tarballs must stay generic, and a
   Nix-specific `cfg` would make the same source produce a different binary.

Whichever is chosen, `kiln doctor`'s `landlock` check must be a hard acceptance test on NixOS, and
`SECURITY.md` should get one sentence: on NixOS the store is readable by confined QEMU.

Also worth checking while this is touched: `/etc/resolv.conf` handling already follows
systemd-resolved into `/run` (`src/confine.rs:128`), which is correct on NixOS; and `PATH` is
passed to QEMU (`VM_ENV`, `src/vm.rs:2256`), so a `PATH` full of `/nix/store/.../bin` entries is
fine once the store rule exists.

### Self-update

`update::apply` stages `<exe>.new` next to the running executable and replaces it, keeping
`<exe>.prev` (`src/update.rs:437`, architecture.md). `/nix/store` is read-only, so the copy fails
with `EROFS`. `auto_update` defaults to false, so nothing happens by itself, but the dashboard's
**Update** button and **Check now** are still visible and the apply step will fail without
explaining why.

Plan: an upstream switch, not a Nix patch. Add `self_update: bool` (default `true`) or
`KILN_NO_SELF_UPDATE=1`, and when it is off: hide/disable **Update** on the dashboard, make
`POST /api/update/apply` return a clear "updates are managed by the package" error, and skip the
startup `update::on_start` bookkeeping. The module sets it off. Until that exists, the module
documents "updates come from `nixos-rebuild`; the Update button will fail" and sets
`auto_update = false` explicitly. `update_repo` stays at its default but is irrelevant while the
switch is off.

The re-exec paths are fine under Nix: **Restart when idle** (`POST /api/restart`) execs
`/proc/self/exe`, which is the store binary and works; it just keeps running the old generation
until the unit restarts. Note that in the docs too.

### Hardening

The upstream unit is deliberately light. Keep only hardening that has been tested with a real
job:

- `UMask=0077`, `NoNewPrivileges` is effectively already required by Landlock, `RestrictSUIDSGID=true`,
  `PrivateDevices=false` (`/dev/kvm` must stay).
- Do **not** set `ProtectSystem=strict`, `ProtectHome`, `PrivateTmp`, `RestrictNamespaces` or
  `MemoryDenyWriteExecute`: QEMU needs `/nix/store`, `/etc`, `/dev/kvm`, user namespaces for
  filtered egress, and rootlesskit's state. Landlock inside kiln is the real boundary; systemd
  sandboxing here mainly risks breaking the namespace setup in ways that fail closed at launch.
- Memory: do not set `MemoryMax` on the kiln unit. Per-VM scopes already cap each VM
  (`src/resil.rs:22`), and a unit cap would kill kiln and every job with it. Do not raise
  `LimitMEMLOCK`; kiln deliberately lowers its own soft limit to 0
  ([configuration.md](../configuration.md#troubleshooting-host-resources)).
- `LimitNOFILE` may need raising for many concurrent VMs; measure before adding it, and make it an
  option rather than a silent default if it turns out to be necessary.
- `systemd-oomd`: scopes are the protection, and they only work if the memory controller is
  delegated to the user manager. Acceptance test checks `systemctl --user list-units
  'kiln-vm-*'` during a job; `kiln doctor`'s `vm cgroups` check is the fallback signal.

## Platforms and architecture

| Platform | Support | Notes |
|---|---|---|
| `x86_64-linux` | primary | matches the reference box and the release's `x86_64-linux` flavor; KVM required |
| `aarch64-linux` | build it, mark experimental | upstream calls arm64 experimental and GitLab/Gitea on arm64 untested (README Known limits) |
| `aarch64-darwin` | out of scope | experimental upstream, no Landlock, different update flavor |
| other | not built | `meta.platforms = linux` only |

- Kernel: Landlock needs 5.13+; recommend 6.12+ for the full ABI 6 protections (signal and
  abstract-socket scopes) that SECURITY.md describes. NixOS defaults are newer than that today,
  but the module docs should name the floor and point at `kiln doctor`'s `landlock` line.
- KVM: `boot.kernelModules = [ "kvm-intel" ]` or `"kvm-amd"` as appropriate; the `kvm` group must
  exist (it does on NixOS).
- Nested KVM inside job VMs works upstream (README Features) when the host module allows it; not
  a packaging concern, but relevant to anyone testing kiln on a VM.
- No cross-compilation in Phase 2. Build aarch64 natively or with a remote builder; a
  cross-compiled `ring`/`qemu`-adjacent stack is not worth the risk for a CI appliance.
- Architecture labels are handled by kiln (`platform.rs`, `src/main.rs:2544`); the module does not
  need to pass anything, and on aarch64 the label becomes `<label>-arm64` automatically.

## Testing and CI

### Build checks (every PR)

- `nix build .#kiln` on `x86_64-linux`; `result/bin/kiln --version` prints `kiln 0.2.7` (or the
  bumped version).
- `nix build --rebuild .#kiln`: same output path.
- `nix flake check`: package build + `cargo test`, fmt, clippy, dashboard script check, module
  evaluation.
- `nixfmt --check` on the new files, `statix`/`deadnix` if adopted.
- `nix build .#kiln` on `aarch64-linux` (native runner or remote builder).

CI shape: add `.github/workflows/nix.yml` running on `ubuntu-latest` with
`cachix/install-nix-action` (or `DeterminateSystems/nix-installer-action`) plus a binary cache
(Cachix or the GitHub Actions cache). This is a deliberate exception to the "run CI on kiln"
convention: the package must be buildable before a kiln on NixOS exists, and `ubuntu-latest` has
no `/dev/kvm`, so it can only do the build half. The kiln-hosted `ci.yml` can gain the package
build later, and the NixOS smoke test stays on the reference box (see below).

### Module checks

1. **Evaluation checks** (cheap, no boot): with `services.kiln.enable = true` and a minimal
   `settings`, `nixos-rebuild dry-build` / `nix eval .#nixosConfigurations.test.config.system.build.toplevel.drvPath`
   succeeds; assertions fire for a bad `stateDir`, both `settings` and `configFile`, and a missing
   group.
2. **`nixosTest`** with `nodes.machine`: boots a NixOS VM with the module, `max_vms = 0` and no
   forge token, and asserts:
   - the user unit is active and `loginctl show-user kiln -p Linger` says `yes`;
   - `<stateDir>` exists, owned `kiln:kiln`, mode 0700;
   - `<stateDir>/config.json` equals the rendered `settings`;
   - `curl` against the unix socket with `<stateDir>/dashboard.key` returns `/api/state` (the
     test can run as `kiln` with `KILN_DATA` set and use `kiln status --json`, which is simpler
     than hand-rolling the socket request);
   - `kiln doctor` reports the expected checks: KVM may be absent under TCG, but `landlock`,
     `qemu sandbox`, `systemd scopes` and the tool paths must be green/expected;
   - `systemctl --user stop kiln` leaves no `kiln-vm-*` scope and no QEMU process.
   The test driver itself needs KVM for nested guests, so this test must be guarded
   (`requireKvm = true` or an `optionalAttrs` check) and skipped where it cannot run.
3. **End-to-end on hardware** (manual, reference box, documented as a checklist): bake, add a
   test repo, run a job, confirm scopes and Landlock, run one filtered-egress job, restart the
   unit with a job running and confirm the drain, then run `nixos-rebuild switch` with a `settings`
   change and confirm it reapplies.

### Acceptance criteria

1. `nix build .#kiln` succeeds offline and `--version` matches `Cargo.toml`.
2. Two builds produce the same store path.
3. Package builds for `x86_64-linux` and `aarch64-linux`.
4. `nix flake check` is green, including `cargo test`, fmt, clippy and the dashboard script.
5. The module evaluates, and each assertion has a test that trips it.
6. A freshly switched NixOS host runs `kiln serve` as user `kiln`, data dir 0700, config rendered.
7. `kiln doctor` is green for `landlock`, `qemu sandbox`, `vm cgroups`, `disk`, `memory`,
   `io_uring`, and for the tool paths; only token/tailnet lines may be red when unconfigured.
8. A real job runs end to end, with `systemctl --user list-units 'kiln-vm-*'` showing a scope
   while it runs and none afterwards.
9. Filtered egress: the probe passes, and the self-test workflow cannot reach the LAN or tailnet.
10. `systemctl stop kiln` with a running job waits `stop_grace_secs`, then leaves no QEMU, no
    scope and no half-written overlay.
11. Disabling the module stops the unit and leaves the state directory untouched.
12. The user docs state the reproducibility boundary (bake and registry downloads are runtime
    network operations) and the update model (rebuild, not self-update).

## Rollout

### Phase 0 — decide

This document. Sign off on: in-repo flake, user unit, declarative `settings`, the two upstream
enablers, and the aarch64 support level.

### Phase 1 — upstream enablers

Separate PRs, no Nix: `/nix/store` (or the env-var list) in the Landlock read policy, with a
doctor and SECURITY.md line; a self-update kill switch; optionally a `kiln config check` command
if the module needs activation-time validation. Each is small, testable on any distro, and
unblocks Phase 3.

### Phase 2 — package

`flake.nix`, `nix/package.nix`, lock file, `checks` for build/fmt/clippy/tests, `devShell`,
`formatter`, `.github/workflows/nix.yml`. Exit: acceptance criteria 1–4.

### Phase 3 — module

`nix/module.nix` with the options above, the render script, user/linger/groups, copied unit
settings, assertions/warnings, `nixosTest`. Exit: criteria 5–7 and 11.

### Phase 4 — docs and CI

`docs/nix.md` (install, bake, tailscale operator, upgrades, state backup, troubleshooting),
README row under Documentation and a short "On NixOS" note in Installing and running, CHANGELOG
`Unreleased` entry once the code lands. Exit: criteria 8–10 and 12 on the reference box.

### Phase 5 — optional

Pre-baked base image support (`base_image` config) for offline hosts; a real end-to-end
`nixosTest` on a KVM-capable runner; submission to nixpkgs once the module has been in a release;
aarch64 promotion out of experimental if upstream gets there.

## Open questions

1. **In-repo flake or separate repository?** Recommend in-repo: the dashboard and guest recipe
   are compiled in, and the release tarballs already live here.
2. **Landlock fix shape:** blanket `/nix/store` when present, or an env-var list? Recommend the
   automatic store rule plus a doctor line; it is one branch in `confine.rs` and no new module
   knowledge. Needs the maintainer's view on widening the read set.
3. **Self-update switch:** config field (`self_update: false`) or environment variable? Recommend
   the config field because the module already renders `config.json`, with the env var as a
   fallback for containers.
4. **User unit vs system unit:** recommend the user unit, as above. If maintainers prefer system
   units for boot ordering, the module must export the user bus and order after
   `user@<uid>.service`, and the scopes need testing.
5. **`settings` vs dashboard ownership:** recommend declarative-with-overwrite-on-restart and a
   `configFile = null` escape hatch; the alternative (module only sets `KILN_DATA` and `listen`,
   dashboard owns everything) is less Nix-like but loses nothing functionally. The maintainer's
   preference decides the docs wording.
6. **Option surface:** are `max_vms`, `vm_cpus`, `cache_gb` and `egress` worth first-class options,
   or is `settings` enough? Recommend `settings` only, plus `listen` because the firewall needs
   it.
7. **Package name:** `kiln` (binary) in this flake, `kiln-ci` only if submitted to nixpkgs where
   the name may matter. Check for an existing `kiln` attribute first.
8. **Runtime downloads:** is the imperative bake acceptable for the first release? Recommend yes,
   with the docs stating the boundary; revisit only if an offline host is a target.
9. **CI provider:** GitHub-hosted for Nix builds (needs no KVM) plus a manual hardware checklist,
   or wait for a NixOS kiln box and run everything on kiln? Recommend the former for Phase 2,
   adding kiln-hosted builds in Phase 4.
10. **Binary cache:** Cachix, the GitHub Actions cache, or nothing? Recommend Cachix only if a
    maintainer owns the cache; otherwise `nix build` is fast enough for one crate.
11. **`services.kiln` name:** check for collisions in nixpkgs; if taken, `services.kiln-ci`.
12. **`max_vms` and host sizing:** should the module warn when `max_vms * vm_mem_mb` exceeds
    physical memory? kiln already gates on `MemAvailable` and its budget; a warning would only
    duplicate it. Recommend no.
13. **State backup guidance:** which files are worth backing up (`config.json`, tokens, App key,
    `jobs.jsonl`, baked image)? Recommend documenting "everything except `vms/`, `cache/` and
    `registry/data/`", not automating it.

## Assumptions

- The plan targets kiln 0.2.7 and the current data directory layout in
  [configuration.md](../configuration.md#data-directory); a version bump that changes those
  paths or env vars must revisit it.
- NixOS unstable or 25.05+ with systemd, `/dev/kvm` and Tailscale available; aarch64 support is
  claimed at the same level as upstream, i.e. experimental.
- The service user is dedicated (`kiln`), not the operator's login, and the state directory is
  local disk, not NFS.
- `kiln bake` remains a manual first-run step performed as the service user
  (`sudo -u kiln KILN_DATA=/var/lib/kiln kiln bake`, or `systemctl --user` plus the CLI once
  tokens exist). The module does not run it.
- The maintainers accept two small upstream enablers (Landlock read paths, self-update switch)
  before the module ships; without them the module can exist but a job VM cannot start on NixOS.
- No secret is ever placed in the Nix store, and `environmentFile` is the only secret path the
  module manages.
