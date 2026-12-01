# Nix packaging and a NixOS module

Status: **researched plan, nothing implemented**. No `flake.nix`, Nix expression, module or
service code is part of this change. Everything below was checked against kiln 0.2.7 (`391d851` /
`ca0e67f`), [`docs/configuration.md`](../configuration.md),
[`docs/architecture.md`](../architecture.md), and the primary-source verification in
[`nix-packaging-research.md`](nix-packaging-research.md) (against `nixpkgs` unstable at
`7687e73ff4391c39d61e37f5628756e47bfb0cdf`).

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
- Keep the security model intact: no root, no setuid kiln binary, QEMU still confined by seccomp
  and Landlock, per-VM systemd scopes still enforcing `MemoryMax=`, and filtered egress working
  under rootlesskit.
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
  ([`Cargo.toml`](../../Cargo.toml)). `Cargo.lock` is committed and contains no `git+`
  dependencies.
- All web assets and the guest cloud-init recipe are compiled into the binary: `dashboard.html`,
  `assets/sw.js`, and `guest/user-data.yaml` via `include_str!` (`src/web.rs:463, 467, 535`,
  `src/vm.rs:2895`), plus the PWA icons and 12 `.webp` animation sprite sheets under `assets/` via
  `include_bytes!` (`src/web.rs:549-567`). There is no runtime asset directory and no `build.rs`.
  The build id is a SHA-256 prefix of the version, `dashboard.html` and `sw.js`
  (`src/web.rs:467-475`). Two builds of the same tree are therefore deterministic without a git
  hash or timestamp, and the guest recipe ships inside the binary, not beside it.
- `[profile.release]` sets `strip = true` and `lto = "thin"`. Note that nixpkgs'
  `cargoBuildHook` explicitly exports `CARGO_PROFILE_RELEASE_STRIP=false` so stdenv's `strip`
  handles stripping uniformly (research b); `lto = "thin"` stays intact.
- Only the Linux build matters here. `confine.rs` is `cfg(target_os = "linux")`; macOS has no
  Landlock (README, [SECURITY.md](../../SECURITY.md#vmm-confinement)).

### The host

These are the runtime contracts the module has to satisfy. They come from code, not docs, so
they are the ones that will break first.

| Requirement | Where it lives | Consequence for NixOS |
|---|---|---|
| `/dev/kvm` readable and writable, user in the `kvm` group | `src/platform.rs:49`, README Requirements | dedicated user with `extraGroups = [ "kvm" ]`; kernel KVM modules loaded |
| Rootless: no root, no setuid kiln binary | README, `deploy/kiln.service` | genuine systemd user unit `kiln.service` with `ConditionUser` (see [Service model](#service-model)) |
| A working **user** systemd manager for per-VM scopes (`systemd-run --user --scope`, `systemctl --user kill`) and `TimeoutStopSec` discovery (`systemctl --user show ... kiln`) | `src/resil.rs:28`, `src/resil.rs:120, 126`, `src/main.rs:994-998` | `linger = true` for the service user; unit named `kiln.service`; NixOS delegates `pids memory cpu` to `user@.service` by default (research e) |
| Subordinate UID/GID ranges and setcap `newuidmap`/`newgidmap` for filtered egress | `src/vm.rs:2369-2392`, `src/vm.rs:2578` | `autoSubUidGidRange = true` (or explicit `subUidRanges`/`subGidRanges`) on the system user, `"/run/wrappers"` in service `path` ahead of `shadow`, and **no** `NoNewPrivileges`/`RestrictSUIDSGID` when filtered egress is enabled (research d, f) |
| Data directory mode 0700, created at every start | `src/main.rs:766` | state dir under `/var/lib`, owned by the service user via `home`/`homeMode` + `systemd.tmpfiles.rules` (not `StateDirectory=`, which resolves to `$XDG_STATE_HOME` in user units) |
| Data directory must **not** be under `/usr`, `/lib`, `/lib64`, `/bin`, `/etc`, `/opt`, `/proc`, `/sys` (or `/nix/store` once added) | `src/main.rs:797`, `src/confine.rs:38, 47` | `/var/lib/kiln` is fine; never `/opt/kiln` or a store path |
| Dashboard reachable only through Tailscale, or from the box itself with `<data>/dashboard.key` | `src/web.rs:436` and guard docs | `services.tailscale` recommended, firewall closed by default |
| Job VMs' QEMU may read only a fixed allow-list: `/usr`, `/lib`, `/lib64`, `/bin`, `/etc`, `/opt`, `/proc`, `/sys`, the VM dir, the images dir, the repo cache, `/dev/kvm` and a few character devices | `src/confine.rs:38, 40, 43, 47` | **blocker on NixOS**: QEMU and its libraries/firmware live in `/nix/store`, which is not on that list (see [Landlock and `/nix/store`](#landlock-and-nixstore)) |
| Self-update writes `<exe>.new` and `<exe>.prev` next to the running binary | `src/update.rs:437-461` | impossible from a read-only store path; self-update must be disabled cleanly across startup, supervisor, API and UI (see [Self-update](#self-update)) |
| External programs, by bare name on `PATH` | `src/vm.rs`, `src/mirror.rs`, `src/resil.rs`, `src/update.rs` | service `path` must contain every one of them (table below) |
| Bake downloads Ubuntu's cloud image, `actions/runner` and Node; `serve` downloads the Docker registry binary on first use | `src/vm.rs:2628`, `src/vm.rs:2741, 2756`, `src/mirror.rs:15` | network and writable state at runtime, outside any Nix derivation |
| Telemetry is opt-in and off until chosen | `docs/configuration.md` Privacy | nothing to do; the module may set `DO_NOT_TRACK=1` if asked |

Host programs kiln spawns, and the package that provides each on NixOS:

| Program | Used for | NixOS package / path |
|---|---|---|
| `qemu-system-x86_64` / `qemu-system-aarch64`, `qemu-img` | job and bake VMs, overlays | `qemu_kvm` (host-arch only, keeps `seccompSupport = true`; see research a on desktop deps vs `nixosTestRunner` override; never `minimal = true`) |
| `xorriso` | cloud-init seed ISO during bake | `xorriso` |
| `curl` | cloud image, runner, Node, registry, update downloads | `curl` |
| `tar`, `gzip` (via tar), `sha256sum`, `base64`, `df`, `du`, `chmod`, `env`, `ps` | downloads, disk gates, doctor, host stats | `coreutils`, `gnutar`, `gzip`, `procps` |
| `sh`, `bash` | egress namespace script, region wrapper, guest test helpers | `bash` |
| `newuidmap`, `newgidmap` | user-namespace ID mapping for filtered egress | `"/run/wrappers"` (**before** `shadow`, so setcap `/run/wrappers/bin/newuidmap` wins) |
| `nft`, `rootlesskit`, `slirp4netns`, `setpriv` (util-linux) | filtered egress only | `nftables`, `rootlesskit`, `slirp4netns`, `util-linux` |
| `systemd-run`, `systemctl` | per-VM scopes, stop cleanup, `TimeoutStopSec` | `config.systemd.package` (never hardcoded `/usr/bin/systemctl`) |
| `tailscale` | dashboard identity, Serve over HTTPS, doctor | `tailscale` |
| `gh` | last-resort token source in `kiln doctor`/`serve` | optional, `gh` |

`kiln doctor` already reports most of these (`src/vm.rs:3217` onward), so the module's acceptance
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
   `<data>/bin/registry` is missing (`src/mirror.rs:87`). Pre-seeding nixpkgs' `pkgs.distribution`
   (note: `pkgs.docker-distribution` was removed and throws in nixpkgs; research i) would put a
   binary kiln did not verify in that path, and nixpkgs' build is not byte-identical to the
   upstream release tarball. Leave it to kiln.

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
| `checks.<system>.*` | build, lint, module eval, VM test (separate/guarded if KVM-bound) |
| `devShells.<system>.default` | Rust toolchain, `nixfmt`, `statix`/`deadnix`, `cargo-deny` if wanted |
| `formatter.<system>` | `pkgs.nixfmt` (`nixfmt-rfc-style` is deprecated; research i) |

Keep it in this repository, not a separate flake repo: the binary embeds files from this tree and
the repository already ships `deploy/kiln.service` and `deploy/kiln.plist`. A separate repo would
immediately drift on the embedded dashboard and the guest recipe version.

### Building the package

`rustPlatform.buildRustPackage` with `cargoLock.lockFile = ../Cargo.lock` (`importCargoLock`,
best for an in-repo flake because `Cargo.lock` has no `git+` deps and no vendor hash needs
updating on lockfile bumps; do **not** pass `useFetchCargoVendor`, which was removed after
`fetchCargoVendor` became the default in Nixpkgs 25.05 — research b). Add `versionCheckHook` in
`nativeInstallCheckInputs` with `doInstallCheck = true` to prove the installed binary prints the
expected version in a clean environment (`env --ignore-environment`). No `build.rs`, no
`pkg-config`, no `protoc`, no Node at build time: `ring` compiles its C/asm with the stdenv
compiler already in build inputs.

```nix
# shape, not final code
rustPlatform.buildRustPackage (finalAttrs: {
  pname = "kiln";
  inherit version;                     # from Cargo.toml, kept in one place
  src = ./..;
  cargoLock.lockFile = ../Cargo.lock;
  cargoBuildFlags = [ "--locked" ];
  nativeCheckInputs = [ bash coreutils findutils jq python3 ];
  preCheck = ''
    export HOME=$TMPDIR
    export KILN_REQUIRE_GUEST_TESTS=1
  '';
  doInstallCheck = true;
  nativeInstallCheckInputs = [ versionCheckHook ];
  meta = {
    description = "Self-hosted CI: one fresh rootless KVM VM per GitHub Actions, GitLab or Gitea job";
    homepage = "https://github.com/Bunty9/kiln";
    changelog = "https://github.com/Bunty9/kiln/blob/v${finalAttrs.version}/CHANGELOG.md";
    license = with lib.licenses; [ mit asl20 ];
    mainProgram = "kiln";
    platforms = lib.platforms.linux;
  };
})
```

Naming (research i): keep `pname = "kiln"` in this repository's flake. For a future nixpkgs
submission, the attribute **must** be `pkgs/by-name/ki/kiln-ci/package.nix` (`pname = "kiln-ci"`,
`mainProgram = "kiln"`) because `pkgs.kiln` is already taken by the Gemini static site generator,
and the expression switches from `cargoLock.lockFile` + local `src` to `fetchFromGitHub` +
`cargoHash` + `passthru.updateScript = nix-update-script { };` + `meta.maintainers`.
`meta.platforms = lib.platforms.linux` even though the repo builds macOS, because no Nix
packaging is planned there.

### Reproducibility

- `Cargo.lock` fixes the dependency graph; the fixed-output cargo derivation fixes the bytes. The
  build runs with no network.
- Audit of `src/` (research c) confirms zero `build.rs`, zero `option_env!()`, zero timestamps or
  git hashes, and only `env!("CARGO_PKG_VERSION")` in non-test code (`env!("CARGO_MANIFEST_DIR")`
  appears only inside `#[cfg(test)]`). The embedded assets are `src/dashboard.html`,
  `assets/sw.js`, `guest/user-data.yaml`, and the icons/sprites under `assets/`; `BUILD` is the
  SHA-256 prefix of version + `dashboard.html` + `sw.js`.
- `cargoBuildHook` disables Cargo's own strip (`CARGO_PROFILE_RELEASE_STRIP=false`) so stdenv's
  deterministic `strip` handles it; `cargo-auditable` is enabled by default in `buildRustPackage`
  and deterministic for a fixed `Cargo.lock`.
- Acceptance: `nix build --rebuild .#kiln` (the real byte-for-byte check; `nix path-info
  --derivation` only compares inputs). If any build-top path leaks through `ring` or panic
  strings, pass `CARGO_BUILD_RUSTFLAGS = "--remap-path-prefix=$NIX_BUILD_TOP=/"`.
- The musl flavors are irrelevant here. Nix links against the pinned glibc from nixpkgs, so the
  `glibc 2.39` floor in the README does not apply to this build.

### Tests inside the build

`cargo test` runs in `checkPhase` (with `--offline` from `cargoCheckHook`) just as on the
GitHub-hosted `check` workflow. The tests are self-contained (research b): forge fixtures under
`src/testdata/` are mocked over `127.0.0.1`, `/dev/kvm` is not required (`src/platform.rs:233`
only logs it), the scope test (`src/resil.rs:344`) skips cleanly without `systemd-run`, and the
Landlock test (`src/confine.rs:244`) skips unless `KILN_REQUIRE_LANDLOCK` is set. Provide
`bash`, `coreutils`, `findutils`, `jq` (required by `src/vm.rs:4376, 4429`) and `python3` in
`nativeCheckInputs`, set `HOME=$TMPDIR` and `KILN_REQUIRE_GUEST_TESTS=1` so guest tests actually
execute instead of silently skipping, and leave `KILN_REQUIRE_LANDLOCK` unset so a builder
kernel without Landlock cannot fail the build. `cargo fmt --check` and
`cargo clippy --all-targets --locked -- -D warnings` belong in a separate `checks` derivation, not
in `checkPhase`, so a lint failure does not look like a test failure. The dashboard's JavaScript
check needs `nodejs` and is a third check, mirroring `.github/workflows/check.yml`.

## NixOS module

### Service model

kiln is designed as a rootless systemd *user* service: the shipped unit installs under
`~/.config/systemd/user`, uses `loginctl enable-linger`, and QEMU runs as that user with seccomp
and Landlock. The module keeps that model, with three NixOS-specific requirements that real
rootless NixOS modules (`docker-rootless.nix`, `kbfs.nix`) rely on (research d):

```nix
# shape, not final code
users.users.${cfg.user} = {
  isSystemUser = true;
  group = cfg.group;
  home = cfg.stateDir;
  createHome = true;
  homeMode = "700";
  extraGroups = [ "kvm" ];
  linger = true;                         # starts user@<uid>.service at boot
  autoSubUidGidRange = cfg.filteredEgressDeps;  # system users get no /etc/subuid by default
};

systemd.tmpfiles.rules = [
  "d ${cfg.stateDir} 0700 ${cfg.user} ${cfg.group} -"
];

systemd.user.services.kiln = {
  wantedBy = [ "default.target" ];
  unitConfig.ConditionUser = cfg.user;   # CRITICAL: /etc/systemd/user/ is global to all users
  path = lib.optionals cfg.filteredEgressDeps [ "/run/wrappers" ] ++ [ /* ... */ ];
  /* ... */
};
```

Why these details matter:

- **`ConditionUser = cfg.user;` is mandatory:** `systemd.user.services.kiln` installs
  `/etc/systemd/user/kiln.service` for *every* user on the host. Without `ConditionUser`, every
  human login would also start its own `kiln` instance.
- **`autoSubUidGidRange = true` and `"/run/wrappers"`:** NixOS only auto-allocates `/etc/subuid`
  and `/etc/subgid` for `isNormalUser = true`, not system users. And `rootlesskit` needs
  `/run/wrappers/bin/newuidmap` (`cap_setuid+ep`) ahead of `${pkgs.shadow}/bin/newuidmap`.
- **No `StateDirectory=`:** In a user unit, `StateDirectory=kiln` creates `$XDG_STATE_HOME/kiln`,
  not `/var/lib/kiln` (`systemd.exec(5)` Table 2). `createHome`/`homeMode` plus
  `systemd.tmpfiles.rules` places and enforces mode `0700` on `cfg.stateDir`.
- **No `/bin/sh` or `/usr/bin/systemctl`:** Translate `deploy/kiln.service`'s `ExecStartPre` and
  `ExecStopPost` to `pkgs.writeShellScript` and `${config.systemd.package}/bin/systemctl`.
- **Why not a system unit with `User=kiln`:**
  - `is_root()` in `src/resil.rs:38` decides whether scope calls take `--user`. A system unit
    keeps `is_root() == false`, so kiln still calls `systemctl --user` and `systemd-run --user`.
    A system wrapper (as in `moonshine.nix`) has to manually export `XDG_RUNTIME_DIR` and
    `DBUS_SESSION_BUS_ADDRESS` and order after `user@<uid>.service`.
  - Worse, `unit_stop_timeout()` (`src/main.rs:994-998`) hardcodes `systemctl --user show -p
    LoadState -p TimeoutStopUSec kiln`, so a system unit (or any renamed unit) breaks
    `TimeoutStopSec` clamping and `kiln doctor`'s `kiln.service` check.
  - Running kiln as root drops the rootless premise (README, SECURITY.md) for no gain.

The cost of the user-unit choice is start ordering: a user unit cannot order after
`network-online.target`. The upstream unit already handles it with a 30 s default-route wait in
`ExecStartPre` plus kiln's own network retries, so the module copies that wait instead of
inventing ordering. `switch-to-configuration-ng` manages `/etc/systemd/user` units for lingering
users and honors `restartIfChanged = false` (`X-RestartIfChanged=false`; research d). Logs go to
the user journal: `journalctl --user -M kiln@ -u kiln` (or as user `kiln`: `journalctl --user -u
kiln`).

### Options

Proposed surface. Convenience options map to `config.json` fields; anything not covered goes in
`settings`.

| Option | Type / default | Maps to | Notes |
|---|---|---|---|
| `enable` | bool / `false` | — | service, user, tmpfiles, unit |
| `package` | package / this flake's `kiln` | — | override for testing |
| `user`, `group` | str / `"kiln"` | — | system user, no login shell |
| `stateDir` | str / `"/var/lib/kiln"` | `KILN_DATA` | runtime directory path (never a store path); must not be under `/usr`, `/lib`, `/lib64`, `/bin`, `/etc`, `/opt`, `/proc`, `/sys`, `/nix/store` |
| `listen` | str / `"0.0.0.0:7878"` | `listen` | upstream's default; the guard still refuses non-tailnet peers, so firewall and bind address are the only reach controls |
| `openFirewall` | bool / `false` | — | opens only `listen`'s TCP port; off by default |
| `settings` | freeform JSON attrs / `{}` | rest of `config.json` | non-secret config only; validated by kiln at startup (e.g. `repos`, `max_vms`, `egress`, `bake_node_versions`) |
| `configFile` | null or str / `null` | replaces `settings` | runtime path string (not `types.path`) for an externally managed `config.json`; mutually exclusive with non-empty `settings` |
| `environmentFile` | null or str / `null` | `EnvironmentFile` | runtime path string (not `types.path`, never in `/nix/store`) for `KILN_GITHUB_TOKEN` / `KILN_FORGE_<ID>_TOKEN`; must be readable by `cfg.user` (e.g. `sops-nix`/`agenix` with `owner = cfg.user`) |
| `environment` | attrs / `{}` | `Environment` | non-secret knobs only (`RUST_LOG`, `DO_NOT_TRACK`) |
| `extraPackages` | list / `[]` | service `path` | e.g. `pkgs.gh`, a custom `qemu` |
| `bakeTools` | bool / `true` | service `path` | adds `xorriso` and `curl`; only needed for `kiln bake` |
| `filteredEgressDeps` | bool / `true` | service `path` + `autoSubUidGidRange` | adds `"/run/wrappers"`, `rootlesskit`, `slirp4netns`, `nftables`, `util-linux`, `shadow`, and allocates subuid/subgid ranges |
| `restartIfChanged` | bool / `true` | unit `restartIfChanged` | `switch-to-configuration-ng` restarts changed user units, which drains/kills running jobs; set `false` to require manual restart |

Note on `hardening`: the earlier draft proposed a `hardening = true` option setting
`NoNewPrivileges` and `RestrictSUIDSGID=true`. Research (f) shows both break `rootlesskit` +
`/run/wrappers/bin/newuidmap` when filtered egress is used. `UMask=0077` is always set; omit the
misleading boolean, or only apply `NoNewPrivileges=true` when `filteredEgressDeps = false`.

Fixed unit settings, ported from [`deploy/kiln.service`](../../deploy/kiln.service) because kiln
depends on them: `Restart=on-failure`, `RestartSec=5`, `KillMode=mixed`,
`TimeoutStopSec=600`, `UMask=0077`, `TimeoutStartSec=60`, the 30 s default-route `ExecStartPre`
(using `pkgs.writeShellScript`), and `ExecStopPost=-${config.systemd.package}/bin/systemctl --user
kill --signal=SIGKILL 'kiln-vm-*.scope'`. kiln reads `TimeoutStopSec` at startup
(`src/main.rs:994-998`) and shortens `stop_grace_secs` to fit, so leaving it at 600 keeps the
documented 570 s ceiling.

Not exposed on purpose: `vm_disk_gb` is a bake-time setting, `auto_rebake`/`auto_update` are
network/update policy, and most fields are live-editable from the dashboard. They belong in
`settings` when someone wants them declarative.

`assertions`:

- `stateDir` is an absolute path string and not under `/usr`, `/lib`, `/lib64`, `/bin`, `/etc`,
  `/opt`, `/proc`, `/sys`, or `/nix/store`.
- `settings` and `configFile` are not both set.
- `settings.listen` is not also set: the `listen` option is the single source for the bind
  address (the module merges it into `config.json`), so the firewall and the config cannot
  disagree.
- `environmentFile` (when non-null) is an absolute path string not under `/nix/store`.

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
read only at startup. A symlink (`systemd.tmpfiles` `L+`) to `/etc` or the store therefore cannot
work: the first dashboard save replaces the symlink with a real file, and the next rebuild would
silently disagree with it. `tmpfiles` `C` only copies when the file is absent, and an activation
script runs as root and does not re-sync on plain service restarts (research g).

Plan: render non-secret `settings` (merged with `listen`) via
`(pkgs.formats.json { }).generate "kiln-config.json" ...` (or read `configFile`), and copy it
atomically in an `ExecStartPre` script running as `cfg.user` (under `UMask=0077`):
`install -m 0600 "$src" "$KILN_DATA/config.json.tmp" && mv -f "$KILN_DATA/config.json.tmp"
"$KILN_DATA/config.json"`. Rules:

- A restart or `nixos-rebuild switch` reapplies the declarative file with owner `cfg.user` and
  mode `0600`, without touching sibling secret files (`token`, `app.pem`, `dashboard.key`,
  `notify.json`, `forges/*.token`).
- Live dashboard edits still work until then; they are lost on restart. The docs must say that
  plainly.
- `configFile = null` and an empty `settings` means "leave `config.json` alone", i.e. the
  dashboard owns it. That is the escape hatch for people who want the dashboard as the source of
  truth.
- Unknown fields are ignored by kiln and validation errors name the field, so a bad `settings`
  fails at the next service start, not at evaluation time. An activation-time config check does
  not exist; if that is wanted, propose a `kiln config check` subcommand upstream rather than
  parsing JSON in the module.

### Secrets

- Preferred: `environmentFile` (typed `types.nullOr types.str`, never `types.path`) with
  `KILN_GITHUB_TOKEN` and/or `KILN_FORGE_<ID>_TOKEN`, which kiln never writes to disk and which
  win over dashboard-saved tokens on restart (`src/main.rs:695-727`, `src/forge/mod.rs:522-525`,
  [configuration.md](../configuration.md#github-token)).
- **User-unit ownership requirement (research g):** because `systemd --user` runs as `cfg.user`
  (not root), `EnvironmentFile=` must be readable by `cfg.user` — e.g.
  `sops.secrets."kiln/env" = { owner = "kiln"; mode = "0400"; };` or
  `age.secrets.kiln-env = { owner = "kiln"; mode = "0400"; };`. A `root:root 0400` secret file
  fails to load in a user unit.
- **`LoadCredential=` is not used:** in a user unit it still requires the credential file to be
  readable by `cfg.user` (unless plumbed from PID 1 via `user@<uid>.service`), and kiln does not
  read `$CREDENTIALS_DIRECTORY` (research g).
- The dashboard may instead save `<data>/token`, `<data>/forges/<id>.token`, `<data>/app.json` +
  `<data>/app.pem` (`src/app_auth.rs:240-277`), `<data>/notify.json` (`src/notify.rs:446`) and its
  own `<data>/dashboard.key` (`src/web.rs:383-405`) into the 0700 data directory. Tailscale state
  belongs to `tailscaled`, not kiln. None of these live in `config.json`, so rendering `settings`
  never writes secrets to `/nix/store` or overwrites secret files.
- The module cannot express a GitHub App: `app.pem` is created by the App flow and stored 0600 in
  the data dir. Document the dashboard flow instead of inventing an option.
- Never put a token in `environment` or `settings` (both are world-readable in `/nix/store`, the
  unit file, and `/proc`). Do not add a `token` option that writes `<data>/token` from the store.

### Data and lifecycle

- `users.users.kiln.home = cfg.stateDir`, `createHome = true`, `homeMode = "700"`, reinforced by
  `systemd.tmpfiles.rules = [ "d ${cfg.stateDir} 0700 ${cfg.user} ${cfg.group} -" ]`. kiln also
  chmods the data dir 0700 at every start (`src/main.rs:766`).
- The unit must not run with `PrivateTmp=true` or mount-namespace isolation (`ProtectSystem=`,
  `ProtectHome=`, `PrivateDevices=`): see [Hardening](#hardening).
- On `enable = false`, stop the service and leave `stateDir` in place. Deleting it would destroy
  baked images, caches and tokens; if a cleanup option is wanted, make it an explicit
  `stateDirAction` or an operator command, never the default.
- `nixos-rebuild switch` restarts a changed user unit (unless `restartIfChanged = false`). That
  is equivalent to `systemctl --user restart kiln`: it drains for `stop_grace_secs` (default 25 s,
  up to 570) and then kills running jobs. The docs must repeat CONTRIBUTING's warning: set
  `max_vms = 0` (or wait) before switching on a busy box, set `restartIfChanged = false`, or use
  the dashboard's **Restart when idle**. Where practical, keep cosmetic option changes from
  changing `ExecStart` so systemd does not restart needlessly.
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

`kiln __confine` applies a Landlock ruleset (`ABI::V9`, `CompatLevel::BestEffort`) to itself, then
`exec`s QEMU. The rules grant `AccessFs::from_read(abi)` (`Execute | ReadFile | ReadDir`) only
for `SYSTEM = ["/usr", "/lib", "/lib64", "/bin", "/etc", "/opt"]` (`src/confine.rs:38, 104, 113`).
On NixOS, `qemu-system-*`, its dynamic loader, its shared libraries, and its firmware/ROM blobs
all live in separate `/nix/store/<hash>-<name>` directories. Because `/nix/store` is not allowed,
`exec` fails before QEMU even starts.

Options, in order of preference (research a):

1. **Add `"/nix/store"` to `SYSTEM` in `src/confine.rs:38`.** Recommended.
   - `landlock::path_beneath_rules()` silently skips nonexistent paths under
     `CompatLevel::BestEffort`, so adding `"/nix/store"` is a no-op on non-NixOS hosts.
   - Landlock enforces `LANDLOCK_ACCESS_FS_EXECUTE` and `READ_FILE` on the resolved regular file,
     not on symlink traversal, so invoking QEMU via `/run/current-system/sw/bin` or a store `PATH`
     entry requires **only** `/nix/store` (no `/run/current-system` rule).
   - Adding `"/nix/store"` to `SYSTEM` automatically causes `confine::exposed()`
     (`src/confine.rs:47-50`) to refuse a store-backed `KILN_DATA`.
   - Matches NixOS precedent in nixpkgs (`localsearch` and `discourse` Landlock patches allow
     `/nix/store` with read+execute; NixOS binds `/nix/store` read-only and enables
     `CONFIG_SECURITY_LANDLOCK=y` + `security.lsm = [ "landlock" "yama" ]` by default).
   - The store is world-readable by definition, so this does not expose kiln's secrets (which
     live in `0700` `KILN_DATA`). It does let a compromised QEMU read other store paths, which is
     the standard NixOS trust model.
2. **An env-var extension point** (`KILN_CONFINE_READ`), set by the module. Narrower only if the
   module computes QEMU's entire runtime closure (dozens of store paths, fragile across overrides).
3. Bake the store path in at build time. Rejected: release tarballs must stay generic, and a
   Nix-specific `cfg` would make the same source produce a different binary.

Whichever is chosen, `kiln doctor`'s `landlock` check must be a hard acceptance test on NixOS, and
`SECURITY.md` should get one sentence: on NixOS `/nix/store` is readable by confined QEMU.

Also verified: `/etc/resolv.conf` handling already follows systemd-resolved into `/run`
(`src/confine.rs:128-132`), which works on NixOS; and `PATH` is passed to QEMU (`VM_ENV`,
`src/vm.rs:2256`), so a `PATH` full of `/nix/store/.../bin` entries works once `/nix/store` is
allowed.

### Self-update

`update::apply` stages `<exe>.new` next to the running executable and replaces it, keeping
`<exe>.prev` (`src/update.rs:437-461`, architecture.md). `/nix/store` is read-only, so the copy
fails with `EROFS`. `auto_update` defaults to false, so nothing applies by itself, but background
release polling (`update::supervise`), the Overview update banner, and the dashboard's **Check
now** / **Update** controls remain active.

Plan: an upstream switch, not a Nix patch. Add `self_update: bool` (default `true`) or
`KILN_NO_SELF_UPDATE=1`, and when disabled cover the **entire** update surface (research j):

1. Skip `update::on_start(&data)` (`src/main.rs:757`, `src/update.rs:556-591`), so stale
   `pending.json` cannot attempt rollback onto `/nix/store`.
2. Skip `update::supervise(app.clone())` (`src/main.rs:840`, `src/update.rs:604-631`), stopping
   the 6-hour GitHub release check and any `auto_update` trigger.
3. Have `GET /api/update` (`src/web.rs:141, 1184`, `src/update.rs:140-161`) report `"managed":
   true` (or `"self_update": false`), and make `POST /api/update/check`, `/apply`, and `/cancel`
   (`src/web.rs:142-144, 1188-1215`) return a clear 4xx ("updates are managed by the package").
4. Return empty/null from `update::compact(&app)` (`src/web.rs:974`, `src/update.rs:164-170`) so
   the Overview banner (`src/dashboard.html:1257-1260`) never appears.
5. Render a read-only "managed externally" state in Settings › Updates
   (`src/dashboard.html:2228-2237, 2449-2462`) and reject/force `auto_update = false` in config
   handling (`src/main.rs:91, 142`).

The module sets this switch off. Until it exists upstream, the module sets `auto_update = false`
and documents "updates come from `nixos-rebuild`; the Update button will fail".

The re-exec path stays intact under Nix: **Restart when idle** (`POST /api/restart`,
`src/update.rs:192-236, 515-552`) execs `/proc/self/exe`, which is the store binary and works; it
just keeps running the old generation until systemd restarts the unit. Note that in the docs too.

### Hardening

The upstream unit is deliberately light, and research (f) shows that standard systemd service
hardening directives behave differently in unprivileged **user** units and conflict with filtered
egress:

- **Keep:** `UMask=0077` (always). Matches `deploy/kiln.service` and protects overlays, logs,
  sockets, and rendered `config.json`.
- **Do NOT set `NoNewPrivileges=true` or `RestrictSUIDSGID=true` when filtered egress is
  enabled.** `rootlesskit` (`src/vm.rs:2369-2392, 2578`) invokes `/run/wrappers/bin/newuidmap`
  (`cap_setuid+ep`) and `newgidmap` (`cap_setgid+ep`), and `systemd-run --user --scope` runs in
  kiln's forked process context so children inherit `PR_SET_NO_NEW_PRIVS`. `NoNewPrivileges=true`
  strips those file capabilities and breaks `egress = "filtered"` with `EPERM`.
  `RestrictSUIDSGID=true` is seccomp-based, which in an unprivileged user unit implicitly sets
  `NoNewPrivs=1` (same breakage) and blocks `openat2()` unconditionally (`systemd.exec(5)`).
  Contrary to the earlier draft, Landlock does *not* require `NoNewPrivileges` on `kiln.service`:
  kiln sets `no_new_privs(true)` only inside `kiln __confine` (`src/confine.rs:112`), *after*
  `rootlesskit` and `newuidmap` have finished. (`NoNewPrivileges=true` is only safe if the
  operator explicitly disables `filteredEgressDeps` and runs `egress = "open"`.)
- **Do NOT set `ProtectSystem=`, `ProtectHome=`, `PrivateTmp=`, or `PrivateDevices=`:** in a
  per-user service manager, all mount-namespace directives implicitly enable `PrivateUsers=true`
  (`systemd.exec(5)`), placing kiln inside an unprivileged user namespace where `newuidmap` fails
  and `/dev/kvm` / mount handling break (`PrivateDevices=true` also hides `/dev/kvm` directly).
- **Do NOT set `RestrictNamespaces=` or `MemoryDenyWriteExecute=`:** `rootlesskit` creates user,
  mount, and network namespaces; both directives use seccomp/prctl (implying `NoNewPrivs=1` in
  user units), and `MDWE` breaks QEMU/library RWX mappings.
- **Omit `DeviceAllow=`:** cgroup v2 eBPF device filtering (`bpf-devices`) is not supported for
  per-user service managers (`systemd.resource-control(5)`). Device access is gated by the `kvm`
  group and Landlock (`src/confine.rs:43`).
- **Memory and limits:** do not set `MemoryMax` on the kiln unit (per-VM scopes already cap each
  VM at `mem_mb + 1536` MB, `src/resil.rs:22-35`, and a unit cap would kill kiln and every job).
  Do not raise `LimitMEMLOCK` (kiln lowers its own soft limit to 0,
  [configuration.md](../configuration.md#troubleshooting-host-resources)). Do not set
  `LimitNOFILE` by default (`systemd.exec(5)` warns against raising the soft limit above 1024 due
  to `select(2)`, while the hard limit already defaults to `524288`).
- **Per-VM scopes and `systemd-oomd` (research e):** NixOS defaulted to unified cgroup v2 in
  21.05 (and removed `systemd.enableUnifiedCgroupHierarchy` in 24.11), and upstream
  `user@.service` delegates `pids memory cpu` by default. Per-VM `MemoryMax=` scopes therefore
  work out of the box on NixOS with no extra `Delegate=` config. Note that
  `systemd.oomd.enableUserSlices` defaults to `false` on NixOS (`oomd.nix:20-31`), so the
  **kernel per-cgroup OOM killer** enforcing `MemoryMax=` is what isolates a runaway VM.
  Acceptance test checks `systemctl --user list-units 'kiln-vm-*'` during a job and `kiln
  doctor`'s `vm cgroups` line.

## Platforms and architecture

| Platform | Support | Notes |
|---|---|---|
| `x86_64-linux` | primary | matches the reference box and the release's `x86_64-linux` flavor; KVM required |
| `aarch64-linux` | build it, mark experimental | upstream calls arm64 experimental and GitLab/Gitea on arm64 untested (README Known limits) |
| `aarch64-darwin` | out of scope | experimental upstream, no Landlock, different update flavor |
| other | not built | `meta.platforms = lib.platforms.linux` only |

- Kernel: Landlock needs 5.13+; recommend 6.12+ for the full ABI 6 protections (signal and
  abstract-socket scopes) that SECURITY.md describes. NixOS defaults enable
  `CONFIG_SECURITY_LANDLOCK=y` and `security.lsm = [ "landlock" "yama" ]` on modern kernels, but
  the module docs should name the floor and point at `kiln doctor`'s `landlock` line.
- KVM: `boot.kernelModules = [ "kvm-intel" ]` or `"kvm-amd"` as appropriate; the `kvm` group must
  exist (it does on NixOS).
- Nested KVM inside job VMs works upstream (README Features) when the host module allows it; not
  a packaging concern, but relevant to anyone testing kiln on a VM.
- No cross-compilation in Phase 2. Build aarch64 natively or with a remote builder; a
  cross-compiled `ring`/QEMU-adjacent stack is not worth the risk for a CI appliance.
- Architecture labels are handled by kiln (`src/platform.rs:9`, `src/main.rs:156-173`); the module
  does not need to pass anything, and on aarch64 the label becomes `<label>-arm64` automatically.

## Testing and CI

### Build checks (every PR)

- `nix build .#kiln` on `x86_64-linux`; `versionCheckHook` (and `result/bin/kiln --version`)
  confirms `kiln 0.2.7` (or the bumped version).
- `nix build --rebuild .#kiln`: byte-identical rebuild check.
- `nix flake check`: package build + `cargo test` (with `KILN_REQUIRE_GUEST_TESTS=1`), fmt,
  clippy, dashboard script check, module evaluation.
- `nixfmt --check` on the new files, `statix`/`deadnix` if adopted.
- `nix build .#kiln` on `aarch64-linux` (native runner or remote builder).

CI shape: add `.github/workflows/nix.yml` running on `ubuntu-latest` with
`cachix/install-nix-action` (or `DeterminateSystems/nix-installer-action`) plus a binary cache
(Cachix or the GitHub Actions cache). This is a deliberate exception to the "run CI on kiln"
convention: the package must be buildable before a kiln on NixOS exists. Note (research h) that
x86_64 `ubuntu-latest` runners *do* currently expose `/dev/kvm` (requiring a `MODE="0666"` udev
rule for Nix builders), so the smoke `nixosTest` can optionally run there, though KVM on
GitHub-hosted runners is not an SLA-backed feature and is absent on `ubuntu-24.04-arm`. Keep the
VM test in a separate check attribute so KVM-less builders can still run build and eval checks,
and run the full job/nested-KVM checklist on the hardware reference box.

### Module checks

1. **Evaluation checks** (cheap, no boot): with `services.kiln.enable = true` and a minimal
   `settings`, `nix eval .#nixosConfigurations.test.config.system.build.toplevel.drvPath`
   succeeds; assertions fire for a bad `stateDir`, both `settings` and `configFile`,
   `settings.listen` set alongside `listen`, and an `environmentFile` under `/nix/store`.
2. **`nixosTest`** with `nodes.machine` (`max_vms = 0`, no forge token, plus a second normal user
   `alice` and `virtualisation.diskSize = 20480` if asserting `disk` green): boots a NixOS VM
   with the module and asserts:
   - `loginctl show-user kiln -p Linger` says `Linger=yes`, `kiln.service` is active under user
     `kiln`, and `kiln.service` is **not** started for `alice` (proving `ConditionUser`);
   - `<stateDir>` exists, owned `kiln:kiln`, mode `0700`;
   - `<stateDir>/config.json` exists, mode `0600`, owned `kiln:kiln`, and equals the rendered
     `settings` + `listen`;
   - `kiln status --json` (run as `kiln` with `KILN_DATA=<stateDir>`) succeeds over
     `<stateDir>/serve.sock` (`src/cli.rs:50, 142`);
   - inspecting `kiln doctor` output line-by-line (note: `kiln doctor` exits 1 whenever *any*
     check fails, and `kvm` fails without nested `/dev/kvm` — there is no TCG fallback; `image`,
     `token`, and `tailscale` are also expected red without network/config; research h):
     `qemu-system-*`, `qemu-img`, `xorriso`, `curl`, `qemu sandbox`, `landlock`, `vm cgroups`,
     `kiln.service`, and `filtered egress` (proving `subUidRanges` + `/run/wrappers/bin/newuidmap`
     work under the unit!) must all be green;
   - `systemctl --user stop kiln` stops cleanly and leaves no `kiln-vm-*` scope and no QEMU
     process.
   Guard the VM test (separate check attribute / `optionalAttrs`) because `nixosTest` defaults to
   `requiredFeatures.kvm = true` on Linux (`nixos/lib/testing/run.nix:58-63`).
3. **End-to-end on hardware** (manual, reference box, documented as a checklist): bake, add a
   test repo, run a job, confirm scopes and Landlock, run one filtered-egress job, restart the
   unit with a job running and confirm the drain, then run `nixos-rebuild switch` with a `settings`
   change and confirm it reapplies.

### Acceptance criteria

1. `nix build .#kiln` succeeds offline and `versionCheckHook` confirms `--version` matches
   `Cargo.toml`.
2. `nix build --rebuild .#kiln` produces byte-identical output.
3. Package builds for `x86_64-linux` and `aarch64-linux`.
4. `nix flake check` is green, including `cargo test` (with `KILN_REQUIRE_GUEST_TESTS=1`), fmt,
   clippy and the dashboard script.
5. The module evaluates, and each assertion has a test that trips it.
6. A freshly switched NixOS host runs `kiln serve` as user `kiln` (and not for other users), data
   dir `0700`, `config.json` `0600` rendered.
7. `kiln doctor` is green for `kvm` (on KVM hardware), `landlock`, `qemu sandbox`, `vm cgroups`,
   `filtered egress`, `kiln.service`, `disk`, `memory`, `io_uring`, and for the tool paths; only
   `image`/token/tailnet lines may be red when unconfigured.
8. A real job runs end to end, with `systemctl --user list-units 'kiln-vm-*'` showing a scope
   while it runs and none afterwards.
9. Filtered egress: the probe passes, and the self-test workflow cannot reach the LAN or tailnet.
10. `systemctl --user stop kiln` with a running job waits `stop_grace_secs`, then leaves no QEMU,
    no scope and no half-written overlay.
11. Disabling the module stops the unit and leaves the state directory untouched.
12. The user docs state the reproducibility boundary (bake and registry downloads are runtime
    network operations), the user-unit secret ownership rule (`owner = "kiln"`), and the update
    model (rebuild, not self-update).

## Rollout

### Phase 0 — decide

This document plus [`nix-packaging-research.md`](nix-packaging-research.md). Sign off on the
remaining maintainer-preference items in [Open questions](#open-questions) and the two upstream
enablers.

### Phase 1 — upstream enablers

Separate PRs, no Nix: `"/nix/store"` in `src/confine.rs` `SYSTEM`, with a doctor check and
`SECURITY.md` line; a self-update kill switch covering startup, supervisor, API, Overview banner,
and Settings UI; optionally a `kiln config check` command if the module needs activation-time
validation. Each is small, testable on any distro, and unblocks Phase 3.

### Phase 2 — package

`flake.nix`, `nix/package.nix`, lock file, `checks` for build/fmt/clippy/tests, `devShell`,
`formatter`, `.github/workflows/nix.yml`. Exit: acceptance criteria 1–4.

### Phase 3 — module

`nix/module.nix` with the options above, `ConditionUser`, `autoSubUidGidRange`, `"/run/wrappers"`,
tmpfiles + `ExecStartPre` config render, ported unit settings, assertions/warnings, `nixosTest`.
Exit: criteria 5–7 and 11.

### Phase 4 — docs and CI

`docs/nix.md` (install, bake, tailscale operator, `sops-nix`/`agenix` `owner = "kiln"`, upgrades,
state backup, troubleshooting), README row under Documentation and a short "On NixOS" note in
Installing and running, CHANGELOG `Unreleased` entry once the code lands. Exit: criteria 8–10 and
12 on the reference box.

### Phase 5 — optional

Pre-baked base image support (`base_image` config) for offline hosts; a real end-to-end
`nixosTest` on a nested-KVM-capable runner; submission to nixpkgs (`pkgs/by-name/ki/kiln-ci/package.nix`
with `cargoHash` + `nix-update-script`, plus NixOS module) once the module has been in a release;
aarch64 promotion out of experimental if upstream gets there.

## Open questions

1. **In-repo flake or separate repository?** **Resolved: in-repo** (research b, i). The binary
   embeds `src/dashboard.html`, `assets/*`, and `guest/user-data.yaml` directly; a separate repo
   would drift immediately, and upstream in-repo flakes are normal even when a separate nixpkgs
   package is added later.
2. **Landlock fix shape:** **Open (maintainer sign-off on widening read set; narrowed by
   evidence)** (research a). Adding `"/nix/store"` to `SYSTEM` is the smallest correct change:
   `path_beneath_rules()` skips it on non-NixOS hosts, symlinks under `/run/current-system/sw`
   need no extra rule, `confine::exposed()` automatically rejects store-backed `KILN_DATA`, and it
   matches nixpkgs Landlock patches (`localsearch`, `discourse`).
3. **Self-update switch:** **Open (maintainer preference)** — config field (`self_update: false`)
   vs environment variable (`KILN_NO_SELF_UPDATE=1`). Recommend the config field because the
   module already renders `config.json`, with the env var as a fallback for containers. Whichever
   is chosen, research j defines the full surface that must be disabled (startup rollback,
   `supervise`, API routes, Overview banner, Settings UI, `auto_update`).
4. **User unit vs system unit:** **Resolved: genuine systemd user unit (`systemd.user.services.kiln`)**
   (research d, e). `src/main.rs:994-998` hardcodes `systemctl --user show ... kiln`,
   `user@.service` delegates `pids memory cpu` by default on NixOS, `switch-to-configuration-ng`
   manages `/etc/systemd/user` units including `restartIfChanged`, and `ConditionUser = cfg.user`
   prevents other users from starting kiln. A system-unit wrapper adds fragility and breaks
   `unit_stop_timeout()`.
5. **`settings` vs dashboard ownership:** **Open (maintainer preference)** on whether declarative
   `settings` overwriting `config.json` on restart is the right default (with `configFile = null`
   + `settings = {}` as the dashboard-owned escape hatch). The rendering mechanism itself is
   settled: `ExecStartPre` as `cfg.user` with `install -m 0600` + atomic `mv`, and `types.nullOr
   types.str` for `configFile` (research g).
6. **Option surface:** **Open (maintainer preference)** — are `max_vms`, `vm_cpus`, `cache_gb`
   and `egress` worth first-class options, or is `settings` enough? Recommend `settings` only,
   plus `listen` because the firewall needs it.
7. **Package name:** **Resolved** (research i). Use `packages.<system>.kiln` (and `default`) in
   this flake, and **`pkgs.kiln-ci`** (with `meta.mainProgram = "kiln"`) if submitted to nixpkgs,
   because `pkgs.kiln` is already taken by the Gemini static site generator
   (`pkgs/by-name/ki/kiln/package.nix`).
8. **Runtime downloads:** **Open (maintainer preference)** — is the imperative bake acceptable
   for the first release? Recommend yes, with the docs stating the boundary; revisit only if an
   offline host is a target.
9. **CI provider:** **Open (maintainer preference; updated by evidence)** (research h). x86_64
   GitHub-hosted `ubuntu-latest` runners *do* expose `/dev/kvm` (unofficially, with a `MODE="0666"`
   udev rule; absent on `ubuntu-24.04-arm`), so GitHub Actions can run both package builds and the
   non-nested smoke `nixosTest`. Recommend GitHub-hosted for Phase 2–3 (with the VM test guarded)
   plus a manual hardware checklist, adding kiln-hosted builds in Phase 4.
10. **Binary cache:** **Open (maintainer preference)** — Cachix, the GitHub Actions cache, or
    nothing? Recommend Cachix only if a maintainer owns the cache; otherwise `nix build` is fast
    enough for one crate.
11. **`services.kiln` name:** **Resolved (no collision today)** (research d, i). Neither
    `services.kiln` nor `services.kiln-ci` exists in `nixos/modules/`. Use `services.kiln` in the
    in-repo flake; if submitted to nixpkgs alongside `pkgs.kiln-ci`, reviewers may ask for
    `services.kiln-ci` to match the package attribute (while keeping the internal user unit named
    `kiln.service`).
12. **`max_vms` and host sizing:** **Resolved: no module warning** (research e). kiln already
    gates launches on `MemAvailable` and its memory budget, and default NixOS cgroup v2 delegation
    enforces per-VM `MemoryMax=` scopes.
13. **State backup guidance:** **Open (maintainer preference)** on exact wording; research g
    confirms the complete state/secret inventory (`config.json`, `token`, `forges/*.token`,
    `app.json`, `app.pem`, `dashboard.key`, `notify.json`, `jobs.jsonl`, `images/`). Recommend
    documenting "back up everything except `vms/`, `cache/` and `registry/data/`", not automating
    it.

## Assumptions

- The plan targets kiln 0.2.7 and the current data directory layout in
  [configuration.md](../configuration.md#data-directory); a version bump that changes those
  paths or env vars must revisit it.
- NixOS unstable or 25.05+ with systemd, unified cgroup v2 (mandatory since 24.11), `/dev/kvm`
  and Tailscale available; aarch64 support is claimed at the same level as upstream, i.e.
  experimental.
- The service user is dedicated (`kiln`), not the operator's login, and the state directory is
  local disk, not NFS.
- `kiln bake` remains a manual first-run step performed as the service user
  (`sudo -u kiln KILN_DATA=/var/lib/kiln kiln bake`, or `systemctl --user` plus the CLI once
  tokens exist). The module does not run it.
- The maintainers accept two small upstream enablers (Landlock read paths, self-update switch)
  before the module ships; without them the module can exist but a job VM cannot start on NixOS.
- No secret is ever placed in the Nix store, and `environmentFile` (owned by `cfg.user`, typed as
  a runtime path string) is the only secret path the module manages.
