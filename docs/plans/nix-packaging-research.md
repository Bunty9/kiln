# Nix packaging research notes

Research and verification behind [`nix-packaging.md`](nix-packaging.md). Every claim below was
checked against primary sources: this repository at `ca0e67f` (kiln `0.2.7`, base `391d851`),
`nixpkgs` unstable at `7687e73ff4391c39d61e37f5628756e47bfb0cdf`
(`nixpkgs-27.05pre1133038.7687e73ff439`, shipping `rustc 1.99.1`, `systemd 262.2`,
`qemu_kvm 11.1.2`, `rootlesskit 2.3.6`, `nixfmt 1.5.0`), Linux kernel Landlock documentation,
`systemd.exec(5)` / `systemd.resource-control(5)` / `systemd-run(1)`, and upstream issue
trackers.

Each section states the answer, the evidence, and a confidence rating. Where the baseline draft
(`docs/plans/nix-packaging.md` prior to revision) was wrong or incomplete, that discrepancy is
called out explicitly.

---

## a. Landlock and `/nix/store`

### Answer

1. **Current allow-list (`src/confine.rs`):**
   - `SYSTEM` (`src/confine.rs:38`): `["/usr", "/lib", "/lib64", "/bin", "/etc", "/opt"]` — granted
     `read = AccessFs::from_read(abi)` (`Execute | ReadFile | ReadDir`, `src/confine.rs:104, 113`).
   - `KERNEL` (`src/confine.rs:40`): `["/proc", "/sys"]` — granted `read_only = read & !AccessFs::Execute`
     (`src/confine.rs:105, 114`).
   - `DEVICES` (`src/confine.rs:43`): `["/dev/kvm", "/dev/null", "/dev/zero", "/dev/full",
     "/dev/urandom", "/dev/random"]` — granted `read | AccessFs::from_write(abi)`
     (`src/confine.rs:115`).
   - Per-VM writable paths (`src/confine.rs:116-117`): `vm_dir` (read-write) plus extra read-only
     (`images`) and read-write (`cache`) paths passed by the caller.
   - `resolv_dir()` (`src/confine.rs:128-132`): canonicalizes `/etc/resolv.conf` and adds its
     parent directory (e.g. `/run/systemd/resolve`) read-only when outside `/etc`.
   - Ruleset uses `ABI::V9` with `CompatLevel::BestEffort`, `no_new_privs(true)`, and
     `Scope::from_all(abi)` (`src/confine.rs:97-121`).
   - `exposed()` (`src/confine.rs:47-50`) canonicalizes `data` and rejects any data dir under
     `SYSTEM` or `KERNEL` (`src/main.rs:797-799`).

2. **Blanket `/nix/store` with `Execute` is the smallest correct change.**
   - On NixOS, QEMU's binary, dynamic loader (`ld-linux-*.so.*`), shared libraries (`glibc`,
     `glib`, `libseccomp`, `libslirp`, etc.), and firmware/ROM blobs (`share/qemu/*.bin`,
     OVMF/UEFI, keymaps) all live in separate `/nix/store/<hash>-<name>` directories.
   - Computing and passing the transitive closure of QEMU at runtime would require dozens of
     store paths (and breaks if the operator overrides QEMU or invokes it via `PATH`). Adding
     `"/nix/store"` to `SYSTEM` matches how other Landlock-confined packages on NixOS handle the
     store.
   - **Symlinks under `/run/current-system/sw/bin` and `PATH`:** Landlock checks
     `LANDLOCK_ACCESS_FS_EXECUTE` and `LANDLOCK_ACCESS_FS_READ_FILE` on the resolved target
     regular file, not on symlink traversal (`readlink`/`stat`/directory lookup are not restricted
     by Landlock). Thus executing `/run/current-system/sw/bin/qemu-system-x86_64` or a wrapper
     script whose target is in `/nix/store` succeeds with only `/nix/store` allowed, with no rule
     needed for `/run/current-system`.
   - **No-op on non-NixOS hosts:** `landlock::path_beneath_rules()` opens each path and silently
     skips `ENOENT` under `CompatLevel::BestEffort`. Adding `"/nix/store"` to `SYSTEM` has zero
     runtime effect on systems without `/nix/store`, and automatically causes `confine::exposed()`
     to refuse a store-backed `KILN_DATA`.
   - **Read-only store mount & Landlock ABI behavior:** NixOS bind-mounts `/nix/store` read-only
     (`ro`). Landlock is strictly additive over DAC and mount flags: granting
     `LANDLOCK_ACCESS_FS_EXECUTE | READ_FILE | READ_DIR` on a read-only mount works as expected
     across all Landlock ABIs (ABI 1+ from Linux 5.13; `ABI::V9` degrades cleanly via
     `CompatLevel::BestEffort`). Note that NixOS enables `CONFIG_SECURITY_LANDLOCK=y` and puts
     `"landlock"` in `security.lsm` by default.
   - **QEMU package note:** `pkgs.qemu_kvm` (`qemu.override { hostCpuOnly = true; }`) keeps
     `seccompSupport = true` on Linux (so `kiln`'s `-sandbox on,...` works), avoids non-host
     architecture emulators, and is cached in `cache.nixos.org`, though it still pulls desktop
     libraries (`gtk3`, `SDL2`, `pipewire`, `spice`). Overriding `nixosTestRunner = true` strips
     those desktop libraries while keeping `seccompSupport = true`, at the cost of a local QEMU
     build. Do **not** use `minimal = true`, which disables `seccompSupport`.

### Evidence

- `src/confine.rs:38-50`, `src/confine.rs:97-132`, `src/main.rs:797-799`.
- `landlock` crate v0.4.7 `src/fs.rs` (<https://landlock.io/rust-landlock/src/landlock/fs.rs.html>):
  `AccessFs::from_read` (`fs.rs:115-135`, includes `Execute | ReadFile | ReadDir`) and
  `path_beneath_rules()` (`fs.rs:722-731`, skips nonexistent paths in best-effort mode).
- Linux kernel Landlock docs (<https://docs.kernel.org/userspace-api/landlock.html>):
  `LANDLOCK_ACCESS_FS_EXECUTE` applies to executing resolved files; `stat`/`chdir`/symlink
  resolution are not restricted ("It is currently not possible to restrict some file-related
  actions..."); bind mounts propagate path hierarchies; Landlock introduced in Linux 5.13 with
  `CONFIG_SECURITY_LANDLOCK=y` and `CONFIG_LSM`.
- nixpkgs `7687e73ff439`:
  - `pkgs/by-name/lo/localsearch/tracker-landlock-nix-store-permission.patch` (adds `"/nix/store"`
    with `LANDLOCK_ACCESS_FS_EXECUTE | LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_READ_DIR`).
  - `pkgs/servers/web-apps/discourse/safe-exec-from-nix-store.patch` (adds `/nix/store` to read
    and execute allow-lists).
  - `pkgs/os-specific/linux/kernel/common-config.nix:815` (`SECURITY_LANDLOCK = yes`) and
    `nixos/modules/security/default.nix:24-27` (`security.lsm = [ "landlock" "yama" ]`).
  - `pkgs/by-name/qe/qemu/package.nix:40-63` (`seccompSupport = isLinux && !minimal`; desktop flags
    gated on `!nixosTestRunner && !minimal`) and `pkgs/top-level/all-packages.nix:7219` (`qemu_kvm`).

### Confidence

**High** for kernel/ABI semantics, `src/confine.rs` behavior, and NixOS precedent. **Medium-High**
for the exact QEMU closure on NixOS (not executed live inside a NixOS VM in this planning pass;
an acceptance test running `kiln doctor` + a real job VM on NixOS will confirm no auxiliary path
such as `/run/opengl-driver` or a wrapper temp file is needed).

---

## b. Rust packaging in nixpkgs

### Answer

1. **`cargoLock` vs `cargoHash` (and removal of `useFetchCargoVendor`):**
   - **Baseline draft contradiction:** The draft mentions `useFetchCargoVendor = true`. That
     attribute was **removed** in nixpkgs after `fetchCargoVendor` became the default in Nixpkgs
     25.05 (`doc/release-notes/rl-2505.section.md:160-167`).
   - For the **in-repo flake**, `cargoLock.lockFile = ../Cargo.lock;` (`importCargoLock`) is the
     right choice: there are no `git+` dependencies in `Cargo.lock`, so it needs no output hashes
     and never goes stale on dependency updates.
   - For a future **nixpkgs submission**, `cargoHash = "sha256-...";` (`fetchCargoVendor`) is
     preferred: it produces a single fixed-output derivation and works automatically with
     `nix-update-script`.
   - `cargoBuildHook` and `cargoCheckHook` pass `--offline` by default; adding
     `cargoBuildFlags = [ "--locked" ]` is harmless extra insurance.

2. **Release profile stripping (`cargoBuildHook`):**
   - **Baseline draft contradiction:** The draft claimed "A Nix build keeps that profile; a Nix
     `strip` on top is harmless." In fact, `cargoBuildHook` explicitly exports
     `CARGO_PROFILE_RELEASE_STRIP=false` (`pkgs/build-support/rust/hooks/cargo-build-hook.sh:10`)
     so Cargo does not strip and stdenv's `strip` performs stripping (allowing `separateDebugInfo`
     and standard stdenv behavior). Because stdenv handles stripping deterministically, `dontStrip`
     is not needed.

3. **`versionCheckHook`:**
   - Standard nixpkgs install-check hook (`doInstallCheck = true; nativeInstallCheckInputs = [
     versionCheckHook ];`). It runs `${placeholder "out"}/bin/$binary --version` under
     `env --ignore-environment` using `meta.mainProgram` (`"kiln"`).
   - `kiln --version` (`src/main.rs:739-741`) prints `kiln <CARGO_PKG_VERSION>` without touching
     the filesystem, environment, or network, so `versionCheckHook` works with zero configuration.

4. **`Cargo.toml` `include` and embedded assets:**
   - `Cargo.toml` sets `include = ["src/**", "assets/**", "guest/**", "deploy/**", "README.md",
     "CHANGELOG.md", "LICENSE-*"]`. This field only controls what `cargo package` puts in a
     crates.io `.crate` tarball (where Cargo also automatically includes `Cargo.lock` for binary
     crates). For a flake (`src = ./..`) or nixpkgs (`fetchFromGitHub`), Nix sees the git tree
     directly and ignores `Cargo.toml`'s `include`.
   - **Baseline draft omission:** The draft only listed `include_str!` for `dashboard.html`,
     `sw.js`, and `guest/user-data.yaml`. In fact, kiln embeds assets via **both** `include_str!`
     and `include_bytes!`:
     - `include_str!("dashboard.html")` (`src/web.rs:463, 467`)
     - `include_str!("../assets/sw.js")` (`src/web.rs:467, 535`)
     - `include_bytes!("../assets/icon.svg")`, `icon-192.png`, `icon-512.png`,
       `icon-maskable-512.png`, `apple-touch-icon.png`, and 12 `burn-{dark,light}-{0,0b,0s,1,1b,1s}.webp`
       sprite sheets (`src/web.rs:549-567`)
     - `include_str!("../guest/user-data.yaml")` (`src/vm.rs:2895`)
   - All of these paths live under `src/`, `assets/`, and `guest/`, so both git/GitHub sources and
     crates.io tarballs include everything the build needs.

5. **`cargo test` in the Nix sandbox:**
   - **Network:** Not required. Mock forge tests bind `127.0.0.1:0` (`src/forge_test_mock.rs:73`,
     `src/forge/gitlab.rs:1348`, `src/web.rs:2250`, `src/notify.rs:2276`), which works over
     loopback inside the Linux Nix build sandbox.
   - **Fixtures:** All test fixtures are under `src/testdata/` (read via
     `env!("CARGO_MANIFEST_DIR")` inside `#[cfg(test)]`).
   - **`/dev/kvm`:** Not required. `src/platform.rs:206-235` (`live_host_readings`) reads
     `/proc/meminfo` and `/proc/loadavg` (present in the Linux sandbox) and only prints
     `hypervisor()` via `eprintln!`; it does not assert `/dev/kvm`.
   - **Landlock and scopes:** `confines_files` (`src/confine.rs:220-249`) skips if Landlock is
     unavailable unless `KILN_REQUIRE_LANDLOCK` is set; `a_process_runs_in_its_own_scope_and_dies_with_it`
     (`src/resil.rs:344`) returns early when `systemd-run` is absent.
   - **Baseline draft omission (`jq`):** Guest script tests in `src/vm.rs:4376, 4429` call
     `need(&["bash", "jq"])`, and `src/update.rs:828` invokes `tar`. The draft's
     `nativeCheckInputs = [ bash coreutils findutils python3 ]` omitted **`jq`**. Adding `jq`
     (plus `gnutar`/`gzip`, already in stdenv) lets all guest tests run rather than skip; setting
     `KILN_REQUIRE_GUEST_TESTS=1` in `preCheck` turns silent skips into caught failures.

### Evidence

- `Cargo.toml` (crate name `kiln-ci`, `[[bin]] name = "kiln"`, `edition = "2024"`,
  `rust-version = "1.89"`, `include = [...]`, `[profile.release] strip = true; lto = "thin"`).
- `Cargo.lock` (zero `git+` dependencies).
- `src/web.rs:463, 467, 535, 549-567`, `src/vm.rs:2895, 4376, 4429`, `src/main.rs:739-741`,
  `src/platform.rs:206-235`, `src/confine.rs:220-249`, `src/resil.rs:344`, `src/update.rs:828`.
- nixpkgs `7687e73ff439`:
  - `doc/release-notes/rl-2505.section.md:160-167` (`fetchCargoVendor` default).
  - `doc/languages-frameworks/rust.section.md:71, 120-137` (`cargoHash` vs `cargoLock`).
  - `pkgs/build-support/rust/build-rust-package/default.nix` (no `useFetchCargoVendor` parameter).
  - `pkgs/build-support/rust/hooks/cargo-build-hook.sh:10` (`CARGO_PROFILE_*_STRIP=false`).
  - `doc/hooks/versionCheckHook.section.md` (`env --ignore-environment`, `--version`).

### Confidence

**High.** All nixpkgs files and crate source files were inspected directly.

---

## c. Reproducibility

### Answer

The crate itself introduces **zero** build-time nondeterminism:

- **No `build.rs`** exists in this repository.
- **`env!()` / `option_env!()`:** Zero `option_env!()` calls anywhere. Every non-test `env!()`
  call is `env!("CARGO_PKG_VERSION")` (`src/main.rs:740`, `src/notify.rs:262`,
  `src/telemetry.rs:23`, `src/forge/net.rs:161`, `src/web.rs:458, 970`, `src/update.rs:21`).
  `env!("CARGO_MANIFEST_DIR")` appears exclusively inside `#[cfg(test)]` modules
  (`src/forge/gitlab.rs:1386`, `src/forge_test_mock.rs:52, 163`, `src/web.rs:1920`,
  `src/vm.rs:6074`) and is never compiled into the release binary.
- **No timestamps, git hashes, hostnames, or generated files** are embedded. `BUILD`
  (`src/web.rs:467-475`) is a deterministic 12-hex-char SHA-256 prefix over
  `[VERSION, dashboard.html, sw.js]`.
- **Conditional compilation (`--cfg`):** Only standard target flags (`target_os`, `target_arch`,
  `test`); no Nix-specific `--cfg` flags are planned.
- **Dependencies and toolchain:** `ring` (the sole C/asm build-script dependency in `Cargo.lock`)
  compiles with nixpkgs' wrapped stdenv C compiler, which fixes `SOURCE_DATE_EPOCH` (`315532800`)
  and normalizes debug paths. `buildRustPackage` enables `cargo-auditable` by default
  (`pkgs/build-support/rust/build-rust-package/default.nix:68, 145-147`), which embeds a
  deterministic compressed dependency list from `Cargo.lock`.
- **What to verify in CI:** Run `nix build --rebuild .#kiln` (the actual byte-for-byte
  reproducibility check in Nix; note that comparing `nix path-info --derivation` only compares the
  input derivation hash, not output byte identity). If any build-directory path leaks into panic
  strings or `ring` objects, pass `CARGO_BUILD_RUSTFLAGS = "--remap-path-prefix=$NIX_BUILD_TOP=/"`.

### Evidence

- Full repository search of `src/` for `env!`, `option_env!`, `cfg`, `SOURCE_DATE_EPOCH`; absence
  of `build.rs`.
- `src/web.rs:458-475`, `src/main.rs:740`, `src/notify.rs:262`, `src/telemetry.rs:23`,
  `src/forge/net.rs:161`, `src/update.rs:21`.
- nixpkgs `7687e73ff439`:
  - `pkgs/build-support/rust/build-rust-package/default.nix:68, 145-147` (`auditable`).
  - `pkgs/build-support/rust/build-rust-crate/build-crate.nix:36, 50, 56` (`--remap-path-prefix`
    reference pattern).

### Confidence

**High** for crate-level determinism; **Medium-High** for bit-for-bit `nix build --rebuild`
equality until actually executed once `nix/package.nix` exists (to confirm `ring`'s C/asm build
and `cargo-auditable` leave no build-top path differences).

---

## d. NixOS module shape for a rootless user service

### Answer

Running kiln as a genuine `systemd.user.services.kiln` is the right model, **provided four NixOS
pitfalls missing from the baseline draft are fixed**:

1. **`ConditionUser = cfg.user;` is mandatory.**
   `systemd.user.services.<name>` installs `/etc/systemd/user/<name>.service` globally for
   **every** user manager on the host (`nixos/modules/system/boot/systemd/user.nix:245-251`).
   Without `unitConfig.ConditionUser = cfg.user;`, any human user logging into the host would also
   start their own `kiln` instance.
2. **Subordinate UID/GID ranges and `/run/wrappers` are mandatory for filtered egress.**
   In NixOS, `autoSubUidGidRange = mkDefault true` is set **only** when `isNormalUser = true`
   (`nixos/modules/config/users-groups.nix:496-498`). A system user (`isSystemUser = true`) gets
   **no** `/etc/subuid` or `/etc/subgid` entry by default, causing `rootlesskit` to fail. The
   module must set `autoSubUidGidRange = true;` (or explicit `subUidRanges` / `subGidRanges`) on
   `users.users.${cfg.user}` when `filteredEgressDeps` is enabled, **and** put `"/run/wrappers"`
   in the unit's `path` **before** `pkgs.shadow`, because `/run/wrappers/bin/newuidmap` and
   `newgidmap` carry `cap_setuid+ep` / `cap_setgid+ep` (`nixos/modules/programs/shadow.nix:284-285`)
   whereas `${pkgs.shadow}/bin/newuidmap` does not.
3. **Do not use `StateDirectory=` in a user unit.**
   Per `systemd.exec(5)` Table 2, `StateDirectory=kiln` in a **user** unit creates
   `$XDG_STATE_HOME/kiln` (`~/.local/state/kiln`), **not** `/var/lib/kiln`. To place the state
   directory at `/var/lib/kiln` with mode `0700`, set:
   - `users.users.${cfg.user}.home = cfg.stateDir; createHome = true; homeMode = "700";`
   - `systemd.tmpfiles.rules = [ "d ${cfg.stateDir} 0700 ${cfg.user} ${cfg.group} -" ];` (enforces
     existence, ownership, and `0700` mode across boots even if `stateDir` pre-existed).
4. **No hardcoded `/bin/sh` or `/usr/bin/systemctl` in unit commands.**
   `deploy/kiln.service` uses `/bin/sh` and `/usr/bin/systemctl`, which do not exist at `/usr/bin`
   on NixOS. Use `pkgs.writeShellScript` (or `${pkgs.runtimeShell}`) and
   `${config.systemd.package}/bin/systemctl`.
5. **Ordering against `user@<uid>.service` and `restartIfChanged`:**
   - With `users.users.${cfg.user}.linger = true` and `wantedBy = [ "default.target" ]`,
     `systemd-logind` starts `user@<uid>.service` at boot, which starts `default.target` and
     therefore `kiln.service`. No explicit `After=user@<uid>.service` is needed or valid inside a
     user unit.
   - `switch-to-configuration-ng` (`pkgs/by-name/sw/switch-to-configuration-ng/src/main.rs:147-170,
     1634, 3060`) manages `/etc/systemd/user` units for active user managers (including lingering
     users) and honors `restartIfChanged = false` (`X-RestartIfChanged=false` emitted by
     `nixos/lib/systemd-lib.nix:795-797`).
6. **Comparison with real NixOS modules and whether a system-unit wrapper is ever needed:**
   - `nixos/modules/virtualisation/docker-rootless.nix` (`systemd.user.services.docker`): sets
     `path = [ "/run/wrappers" ]`, `unitConfig.ConditionUser = "!root"`, `wantedBy = [
     "default.target" ]`, `serviceConfig.Delegate = true`.
   - `nixos/modules/services/network-filesystems/kbfs.nix` (`systemd.user.services.kbfs`): sets
     `path = [ "/run/wrappers" ]`, `unitConfig.ConditionUser = "!@system"`, `wantedBy = [
     "default.target" ]`.
   - `nixos/modules/services/networking/moonshine.nix` (contrasting system-unit wrapper pattern):
     sets `users.users.${cfg.user}.linger = true`, but runs `systemd.services.moonshine` with
     `User = cfg.user` and exports `XDG_RUNTIME_DIR` + `DBUS_SESSION_BUS_ADDRESS` manually in a
     wrapper script.
   - **Is a system-unit wrapper ever needed for kiln?** Only if strict systemd ordering against
     system units (`network-online.target`, `tailscaled.service`) or root-owned `LoadCredential=`
     became mandatory. Even then, kiln's `unit_stop_timeout()` (`src/main.rs:994-998`) hardcodes
     `systemctl --user show -p LoadState -p TimeoutStopUSec kiln`, so a system unit would lose
     `TimeoutStopSec` auto-clamping and break `kiln doctor`'s `kiln.service` check unless upstream
     code were changed. A genuine `systemd.user.services.kiln` is strictly cleaner.

### Evidence

- `src/main.rs:994-998` (`systemctl --user show ... kiln`), `src/resil.rs:28-41, 120-135`,
  `deploy/kiln.service`.
- `systemd.exec(5)` (<https://www.freedesktop.org/software/systemd/man/latest/systemd.exec.html>):
  Table 2 (`StateDirectory=` resolves to `$XDG_STATE_HOME` for user units).
- nixpkgs `7687e73ff439`:
  - `nixos/modules/system/boot/systemd/user.nix:245-251` (writes `/etc/systemd/user/`).
  - `nixos/modules/config/users-groups.nix:226-235, 329-339, 480-498` (`homeMode`, `createHome`,
    `autoSubUidGidRange` only defaulted for `isNormalUser`).
  - `nixos/modules/programs/shadow.nix:284-285` (`security.wrappers.newuidmap` / `newgidmap` with
    `cap_setuid+ep` / `cap_setgid+ep`).
  - `nixos/lib/systemd-lib.nix:795-797` and `pkgs/by-name/sw/switch-to-configuration-ng/src/main.rs:147-170, 1634, 3060`.
  - `nixos/modules/virtualisation/docker-rootless.nix:79-85`,
    `nixos/modules/services/network-filesystems/kbfs.nix:70-74`,
    `nixos/modules/services/networking/moonshine.nix`.

### Confidence

**High.** Directly verified in NixOS module sources, `switch-to-configuration-ng`, and systemd
manpages.

---

## e. cgroup delegation for per-VM scopes

### Answer

**Yes — the plan's "scopes are the protection" claim holds on a default NixOS host without extra
module configuration.**

1. **Unified cgroup v2 hierarchy:** NixOS defaulted to cgroup v2 starting in **NixOS 21.05**. The
   legacy compatibility option — historically named `systemd.enableUnifiedCgroupHierarchy` (there
   is no `systemd.unifiedCgroupSetup` option) — was **removed in NixOS 24.11** when systemd 256
   dropped cgroup v1 support. Every supported NixOS release runs unified cgroup v2.
2. **Default controller delegation to `user@.service`:** Upstream systemd's `user@.service`
   delegates `pids`, `memory`, and `cpu` (`Delegate=pids memory cpu`, added `cpu` in systemd 252;
   `pids` and `memory` were already delegated before that). NixOS ships upstream `user@.service`
   unmodified (`nixos/modules/system/boot/systemd/logind.nix:60`). The `io` and `cpuset`
   controllers are **not** delegated by default, but kiln's `scope_args()` (`src/resil.rs:28-35`)
   only sets `-p MemoryMax=<N>M`.
3. **Result for per-VM scopes:** `systemd-run --user --scope --quiet --collect --unit=kiln-vm-<id>.scope
   -p MemoryMax=...M -- <cmd>` gets real kernel memory-controller enforcement under
   `user-<uid>.slice/user@<uid>.service/app.slice/` with zero extra `Delegate=` overrides in the
   module.
4. **`systemd-oomd` nuance:** `nixos/modules/system/boot/systemd/oomd.nix:20-31` sets
   `systemd.oomd.enable = mkDefault true`, **but** `enableRootSlice`, `enableSystemSlice`, and
   `enableUserSlices` all default to **`false`**. Thus, on a default NixOS host, memory isolation
   comes from the **kernel per-cgroup OOM killer** triggered by `MemoryMax=` on each
   `kiln-vm-*.scope`, not from `systemd-oomd` pressure killing (unless the operator enables
   `systemd.oomd.enableUserSlices = true`).

### Evidence

- `src/resil.rs:22-35` (`scope_mem_max_mb`, `MemoryMax={}M`).
- nixpkgs `7687e73ff439`:
  - `nixos/doc/manual/release-notes/rl-2105.section.md:362` (unified hierarchy default in 21.05).
  - `nixos/doc/manual/release-notes/rl-2411.section.md:309` and
    `nixos/modules/system/boot/systemd.nix:958-962` (`systemd.enableUnifiedCgroupHierarchy`
    removed in 24.11).
  - `nixos/modules/system/boot/systemd/logind.nix:60` (ships upstream `user@.service`).
  - `nixos/modules/system/boot/systemd/oomd.nix:20-31` (`enableUserSlices` defaults to `false`).
- Upstream systemd `units/user@.service.in` (`Delegate=pids memory cpu`, verified on systemd
  262.2; <https://www.freedesktop.org/software/systemd/man/latest/systemd.resource-control.html>).

### Confidence

**High.** Verified against NixOS release notes, NixOS module code, and systemd `user@.service`.

---

## f. Hardening compatibility

### Answer

**Critical finding (contradicts baseline draft):** The draft plan proposed keeping
`NoNewPrivileges` and `RestrictSUIDSGID=true` on `kiln.service`. **Both break filtered egress on
NixOS** when `egress = "filtered"` is used:

- `kiln` runs filtered egress by invoking `rootlesskit --state-dir ... --net=slirp4netns
  --copy-up=/etc` (`src/vm.rs:2369-2392`), both during `egress_probe()` (spawned directly by
  `kiln`, `src/vm.rs:2578`) and during job VM launch (via `systemd-run --user --scope --
  rootlesskit ...`, `src/vm.rs:1037`).
- Unlike `systemd-run` transient `.service` units, `systemd-run --scope` wraps the **caller's own
  forked process** into a scope cgroup and `exec`s `rootlesskit` directly — so `rootlesskit`
  inherits `kiln.service`'s `PR_SET_NO_NEW_PRIVS` flag and seccomp filters.
- `rootlesskit` executes `newuidmap` and `newgidmap` to configure subordinate UID/GID mappings. On
  NixOS those live at `/run/wrappers/bin/newuidmap` (`cap_setuid+ep`) and `newgidmap`
  (`cap_setgid+ep`). With `NoNewPrivileges=true` set on `kiln.service`, the kernel strips file
  capabilities across `execve`, causing `newuidmap` to fail with `EPERM`.
- Contrary to the draft's claim, Landlock does **not** require `NoNewPrivileges` on `kiln.service`:
  kiln only sets `no_new_privs(true)` inside the short-lived `kiln __confine` child
  (`src/confine.rs:112`), *after* `rootlesskit`, `newuidmap`, `nft`, and `setpriv` have finished.
- Worse, `RestrictSUIDSGID=true` is implemented via seccomp (`systemd.exec(5)`). In an
  unprivileged user service, installing any seccomp filter requires `PR_SET_NO_NEW_PRIVS` (the
  kernel enforces this for processes without `CAP_SYS_ADMIN`), so `RestrictSUIDSGID=true`
  **implicitly sets `NoNewPrivs: 1`** and breaks `newuidmap` the same way — and also blocks
  `openat2()` unconditionally (`systemd.exec(5)`).

Directive-by-directive matrix for `systemd.user.services.kiln`:

| Directive | Safe in user unit? | Verdict & reason |
|---|---|---|
| `UMask=0077` | Yes | **Keep (always).** Matches `deploy/kiln.service`; keeps overlays, logs, sockets, and rendered `config.json` private to `kiln`. |
| `NoNewPrivileges=true` | Only if `egress = "open"` | **Forbid when filtered egress is enabled.** Strips `cap_setuid`/`cap_setgid` on `/run/wrappers/bin/newuidmap` & `newgidmap`, breaking `rootlesskit`. Safe only if `filteredEgressDeps = false` (and `egress = "open"`). |
| `RestrictSUIDSGID=true` | Only if `egress = "open"` | **Forbid when filtered egress is enabled.** Seccomp-based: implies `NoNewPrivs=1` in unprivileged user units (breaks `newuidmap`) and blocks `openat2()` unconditionally (`systemd.exec(5)`). |
| `PrivateDevices=true` | No | **Forbid.** Replaces `/dev` with pseudo-devices only, hiding `/dev/kvm`; in user units also implies `PrivateUsers=true`. |
| `ProtectSystem=` (`yes`/`full`/`strict`) | No | **Forbid.** Mount-namespace directive; in user units implicitly enables `PrivateUsers=true` (`systemd.exec(5)`), putting `kiln` in an unprivileged userns where `newuidmap` cannot gain capabilities and mount propagation/KVM paths break. |
| `ProtectHome=` | No | **Forbid.** Same: implies `PrivateUsers=true` in user units (`systemd.exec(5)`). Also irrelevant for a dedicated user whose `HOME` is `/var/lib/kiln`. |
| `PrivateTmp=` | No | **Forbid.** Same: implies `PrivateUsers=true` in user units (`systemd.exec(5)`). |
| `RestrictNamespaces=` | No | **Forbid.** `rootlesskit` requires creating user, mount, and network namespaces (`CLONE_NEWUSER | CLONE_NEWNS | CLONE_NEWNET`); seccomp filter also implies `NoNewPrivs=1` in user units. |
| `MemoryDenyWriteExecute=true` | No | **Forbid.** Seccomp/prctl filter implies `NoNewPrivs=1` in user units, and QEMU/libraries that allocate RWX/JIT/trampoline mappings (or TCG fallback) fail under `MDWE`. |
| `LimitNOFILE=` | Caution | **Do not set by default.** `systemd.exec(5)` explicitly advises *"Do not use"*: raising the soft limit above 1024 breaks `select(2)` in C libraries, while the default hard limit is already `524288`. Expose only if measured as needed. |
| `LimitMEMLOCK=` | Do not raise | **Do not set.** kiln deliberately lowers its own soft `RLIMIT_MEMLOCK` to 0 for QEMU (`docs/configuration.md#troubleshooting-host-resources`). |
| `DeviceAllow=` | Not usable in user units | **Omit.** Relies on cgroup v2 eBPF device filtering (`bpf-devices`), which is only available to system services, not unprivileged per-user managers (`systemd.resource-control(5)`). Device access is controlled by `/dev/kvm` group (`kvm`) and `src/confine.rs:43`. |

**Practical consequence for the module:** Drop the misleading `hardening` boolean (or gate
`NoNewPrivileges=true` + `RestrictSUIDSGID=true` strictly on `!cfg.filteredEgressDeps`, defaulting
off when filtered egress is enabled). Real isolation for job VMs comes from `UMask=0077`,
`kiln __confine` Landlock, QEMU `-sandbox on` seccomp, `rootlesskit` + `nft` egress isolation, and
per-VM `MemoryMax=` scopes.

### Evidence

- `src/vm.rs:1037, 2369-2392, 2578`, `src/confine.rs:112`, `src/resil.rs:28-35`.
- `systemd.exec(5)` (<https://www.freedesktop.org/software/systemd/man/latest/systemd.exec.html>):
  - `NoNewPrivileges=`: blocks setuid/setgid and file capabilities across `execve()`; applies to
    all directly/indirectly forked processes.
  - `RestrictSUIDSGID=`: implemented via seccomp, blocks `openat2()` unconditionally.
  - `ProtectSystem=`, `ProtectHome=`, `PrivateTmp=`, `PrivateDevices=`, `PrivateMounts=`: all
    note *"for services running in per-user instances of the service manager in which case
    `PrivateUsers=` is implicitly enabled"*.
  - `LimitNOFILE=`: table entry explicitly says *"Do not use. Be careful when raising the soft
    limit above 1024... Nowadays, the hard limit defaults to 524288"*.
  - `UMask=`: defaults to `0022` (inherited from user manager); `0077` overrides per unit.
- `systemd.resource-control(5)`
  (<https://www.freedesktop.org/software/systemd/man/latest/systemd.resource-control.html>):
  eBPF/device cgroup controls apply to system services, not unprivileged user managers.
- `systemd-run(1)` (`--scope` runs the command in the caller's process context inside a transient
  scope rather than spawning it from the service manager).
- `rootlesskit` issue #551 (<https://github.com/rootless-containers/rootlesskit/issues/551>) and
  `nixos/modules/programs/shadow.nix:284-285` (`newuidmap`/`newgidmap` file capabilities).

### Confidence

**High** for systemd directive semantics and the `NoNewPrivileges` / `newuidmap` conflict.
**Medium-High** for `RestrictSUIDSGID` implying `NoNewPrivs=1` specifically on NixOS's systemd
262.2 user manager (confirmed by kernel seccomp semantics and lab report
<https://hecate.neurozone.fr/2026/11/21/systemd-capabilities-user-nonewprivileges-ambient-lab/>,
not yet run live on a NixOS VM).

---

## g. Secrets and configuration rendering

### Answer

1. **What secrets and runtime files kiln reads (`src/` audit):**
   - **GitHub PAT:** Environment variables `KILN_GITHUB_TOKEN`, `GITHUB_TOKEN`, `GH_TOKEN`
     (`TOKEN_ENV` at `src/main.rs:695-727`, env wins over file), else `<data>/token` (mode 0600,
     `src/main.rs:677-680`), else `gh auth token` (`src/main.rs:703-715`).
   - **GitHub App:** `<data>/app.json` and `<data>/app.pem` (mode 0600, `src/app_auth.rs:240-277`).
   - **GitLab / Gitea tokens:** `KILN_FORGE_<ID>_TOKEN` when forge `credential = "env"`
     (`src/forge/mod.rs:522-525`), or `<data>/forges/<id>.token` (mode 0600) when
     `credential = "file"` (`src/forge/mod.rs:527-542`).
   - **Dashboard key:** `<data>/dashboard.key` (mode 0600, generated from `/dev/urandom` at first
     start if absent, `src/web.rs:383-405`).
   - **Notifications (webhook URLs/secrets):** `<data>/notify.json` (mode 0600, `src/notify.rs:446`).
   - **Tailscale:** kiln stores **no** Tailscale keys or state. It shells out to `tailscale`
     (`status --json`, `whois --json`, `serve status --json`, `serve --https=... unix:<data>/serve.sock`,
     `ip -4`, `netcheck`, `ping`; `src/web.rs:328, 365, 692, 1249-1250, 1312-1365`, `src/vm.rs:1567`)
     and binds `<data>/serve.sock` (mode 0600, `src/web.rs:176-193`).

2. **`environmentFile` vs `sops-nix` / `agenix` in a user unit:**
   - `EnvironmentFile=` works cleanly in `systemd.user.services.kiln` with both `sops-nix` and
     `agenix`, **with one crucial user-unit requirement**: the decrypted secret file **must be
     readable by `cfg.user`** (e.g. `sops.secrets."kiln/env" = { owner = "kiln"; mode = "0400"; };`
     or `age.secrets.kiln-env = { owner = "kiln"; mode = "0400"; };`). Unlike a system unit
     (where PID 1 reads `EnvironmentFile=` as root before dropping privileges), `systemd --user`
     runs as `cfg.user` and cannot open a `root:root 0400` file.
   - Type `environmentFile` as `types.nullOr types.str` (or `types.externalPath` / absolute path
     string, **never** `types.path`), because Nix copies `types.path` literals into the
     world-readable `/nix/store`.

3. **`LoadCredential=` in a user unit:**
   - `systemd.exec(5)` supports `LoadCredential=` and `LoadCredentialEncrypted=` in per-user
     service managers (exporting `$CREDENTIALS_DIRECTORY`, searching `$XDG_CONFIG_HOME/credstore/`,
     `$XDG_RUNTIME_DIR/credstore/`, `$HOME/.local/lib/credstore/`).
   - However, it gives **no advantage** here: (a) in a user unit the credential file must still be
     readable by `cfg.user` (not root-only `0400`) unless passed down from PID 1 via a
     `user@<uid>.service` drop-in, and (b) kiln does not read `$CREDENTIALS_DIRECTORY`, so a
     wrapper script would still have to export env vars from the credential files. `EnvironmentFile=`
     with `owner = cfg.user` is simpler and idiomatic.

4. **Rendering `config.json` (0600, owned by `cfg.user`, no secrets in store):**
   - **Why not `systemd.tmpfiles.rules`:** `L+` creates a symlink into `/nix/store`, which kiln's
     atomic dashboard save (`.tmp` + rename) immediately breaks; `C` only copies when the
     destination does not exist, so subsequent config changes would never apply.
   - **Why not `system.activationScripts`:** Runs as root (requiring careful `chown` and
     symlink-attack caution on a user-owned dir) and does not re-sync if the unit is restarted
     without a full `nixos-rebuild switch`.
   - **Recommended: `ExecStartPre`** running as `cfg.user` (under `UMask=0077`):
     render non-secret `settings` (merged with `listen`) at eval time via
     `(pkgs.formats.json { }).generate "kiln-config.json" ...` (or read `configFile`, typed as
     `types.nullOr types.str` so an external runtime path is never copied into the store), then
     in `ExecStartPre`:
     ```sh
     install -m 0600 "$src" "$KILN_DATA/config.json.tmp"
     mv -f "$KILN_DATA/config.json.tmp" "$KILN_DATA/config.json"
     ```
     This is atomic, guarantees owner `cfg.user` and mode `0600`, re-applies on every service
     start, and never touches sibling secret files (`token`, `app.pem`, `dashboard.key`,
     `notify.json`, `forges/*.token`).
   - **Guaranteeing no secret reaches `/nix/store`:**
     - `config.json` in kiln holds **no** secrets by design (tokens, App PEM, dashboard key, and
       webhook secrets live in env vars or separate `0600` files).
     - Both `environmentFile` and `configFile` use `types.nullOr types.str` (with an assertion
       that `environmentFile` is not under `/nix/store`), preventing accidental store interpolation
       of a Nix path literal (`./secrets.env`).
     - Document clearly that `environment` and `settings` are written to `/nix/store` and must
       never contain secrets.

### Evidence

- `src/main.rs:677-727`, `src/app_auth.rs:240-277`, `src/forge/mod.rs:522-542`,
  `src/web.rs:176-193, 328, 365, 383-405, 692, 1249-1250, 1312-1365`, `src/notify.rs:446`,
  `src/vm.rs:1567`.
- `systemd.exec(5)` (<https://www.freedesktop.org/software/systemd/man/latest/systemd.exec.html>):
  `LoadCredential=` / `LoadCredentialEncrypted=` section (credential files must be readable by the
  service manager; user manager runs as the user).
- `sops-nix` README (<https://github.com/Mic92/sops-nix>): `sops.secrets.<name>.owner` / `mode`
  pattern for non-root services.

### Confidence

**High.** All kiln secret-loading paths and systemd credential rules were read directly.

---

## h. `nixosTest` feasibility

### Answer

1. **Can a `nixosTest` node get `/dev/kvm`?**
   - `nixosTest` (`nixos/lib/testing/run.nix:58-63`) sets `requiredFeatures.kvm = true` by default
     on Linux when `nodes != {}`, and QEMU launches the test VM with `-machine accel=kvm:tcg -cpu max`
     (`nixos/lib/qemu-common.nix:41-48`).
   - That KVM feature accelerates the **outer test VM** itself. Whether the **guest node inside
     the test** gets a nested `/dev/kvm` depends on whether the host kernel has nested
     virtualization enabled (`kvm_intel.nested=1` / `kvm_amd.nested=1`); `-cpu max` passes
     `vmx`/`svm` through when the host supports it, and `boot.kernelModules` / udev autoloads the
     guest KVM module. Under TCG fallback (when host `/dev/kvm` is absent and
     `requiredFeatures.kvm` is overridden), the test node definitely has **no** `/dev/kvm`.

2. **What happens to `kiln doctor` without `/dev/kvm` (contradicts baseline draft):**
   - `platform::hypervisor()` (`src/platform.rs:49-58`) opens `/dev/kvm` read-write. Without it,
     it returns `(false, "/dev/kvm: No such file or directory ...")`.
   - `kiln doctor` (`src/vm.rs:3221-3222`, `src/main.rs:789-791`) prints every check and **exits 1**
     if *any* check fails. It does **not** degrade to TCG; job VMs also hardcode `accel=kvm`
     (`src/platform.rs:18`, `src/vm.rs:2284`).
   - Also note two other `kiln doctor` checks in a small test VM (`src/vm.rs:3217-3392`):
     - `disk` requires **>= 15 GB free** in `stateDir` (a default `nixosTest` VM disk is much
       smaller unless `virtualisation.diskSize` is raised, e.g. `20480`).
     - `image`, `token`, `tailscale up`, and `tailscale serve` are expected red in an offline,
       unbaked, unconfigured VM.
     - Note the check name for per-VM scopes is **`vm cgroups`** (the baseline draft's `nixosTest`
       bullet mistakenly wrote `systemd scopes`).

3. **What a `nixosTest` smoke test can honestly assert (without nested KVM or network):**
   With `max_vms = 0`, no forge token, and a second normal user `alice` configured on the node:
   - `loginctl show-user kiln -p Linger` is `Linger=yes`; `user@<uid>.service` and `kiln.service`
     are active under user `kiln`, and `kiln.service` is **not** started for `alice` (proving
     `ConditionUser` works).
   - `<stateDir>` exists, owned `kiln:kiln`, mode `0700`.
   - `<stateDir>/config.json` exists, mode `0600`, owned `kiln:kiln`, and matches the rendered
     `settings` + `listen`.
   - `kiln status --json` (run as `kiln` with `KILN_DATA=<stateDir>`) returns valid JSON over
     `<stateDir>/serve.sock` (`src/cli.rs:50, 142, 343`).
   - Inspecting `kiln doctor` output line-by-line (ignoring exit code 1 caused by missing
     `image`/`token`/`tailscale`/`kvm`): `qemu-system-x86_64` (or `aarch64`), `qemu-img`,
     `xorriso`, `curl`, `qemu sandbox`, `landlock`, `vm cgroups`, `kiln.service`, and `filtered
     egress` (if `subUidRanges` + `/run/wrappers` are configured — proving `newuidmap` and
     `rootlesskit` work under the unit's actual service configuration!) are all green.
   - `systemctl --user stop kiln` stops cleanly and leaves no `kiln-vm-*` scope or stray QEMU.

4. **GitHub-hosted Actions feasibility (contradicts baseline draft):**
   - The baseline draft claimed "`ubuntu-latest` has no `/dev/kvm`". In fact, x86_64
     GitHub-hosted `ubuntu-latest` / `ubuntu-24.04` runners **do** expose `/dev/kvm` (since April
     2024, confirmed still active in 2026), requiring a udev rule (`MODE="0666"`) so the Nix build
     daemon's unprivileged builder users can open `/dev/kvm`. However, this capability is not an
     officially SLA-backed GitHub feature and is **absent on `ubuntu-24.04-arm`**
     (`actions/runner-images#14062`).
   - Even with host `/dev/kvm`, the smoke `nixosTest` above does **not** require *nested* KVM
     inside the test VM (only KVM for the outer test VM itself). Still, because Nix builders on
     arbitrary machines (or ARM runners) may lack `/dev/kvm`, the VM test should live in a
     separate check attribute (or be guarded) rather than blocking `nix build` on KVM-less hosts.

### Evidence

- `src/platform.rs:18, 49-58`, `src/vm.rs:2284, 3217-3392`, `src/main.rs:789-791`,
  `src/cli.rs:1-2, 50, 142, 343`.
- nixpkgs `7687e73ff439`:
  - `nixos/lib/testing/run.nix:58-63` (`requiredFeatures.kvm = true`).
  - `nixos/lib/qemu-common.nix:41-48` (`-machine accel=kvm:tcg -cpu max`).
  - `nixos/modules/virtualisation/qemu-vm.nix:307-315, 789-796`.
- GitHub-hosted runner `/dev/kvm`: `actions/runner-images` (`actions/runner-images#14062` closed
  Aug 2026 confirming no KVM on `ubuntu-24.04-arm`; community CI usage confirming `/dev/kvm` on
  x86_64 `ubuntu-24.04` with `MODE="0666"` udev rule, e.g. `iii-hq/iii#1569`, `randax/talos-box#74`).

### Confidence

**High** for `nixosTest` internals and `kiln doctor` behavior. **Medium** for GitHub-hosted
`ubuntu-latest` `/dev/kvm` reliability over time (community/issue-confirmed, not an official
GitHub SLA).

---

## i. nixpkgs submission constraints

### Answer

1. **Attribute collision confirmed (resolves Open Question 7):**
   - `pkgs.kiln` **already exists** in nixpkgs at `pkgs/by-name/ki/kiln/package.nix` (`kiln-0.4.1`,
     "Simple static site generator for Gemini", <https://git.sr.ht/~adnano/kiln>,
     `mainProgram = "kiln"`).
   - `pkgs.kiln-ci` is **free** and matches `Cargo.toml`'s crate name.
   - Inside this repository's own flake, exporting `packages.<system>.kiln` (and `default`) is
     unambiguous; a nixpkgs PR must use `pkgs/by-name/ki/kiln-ci/package.nix`.

2. **NixOS module name (resolves Open Question 11):**
   - Neither `services.kiln` nor `services.kiln-ci` exists in `nixos/modules/`.
   - No collision exists today, though nixpkgs reviewers generally prefer the service option name
     to match the package attribute (`services.kiln-ci` if packaged as `pkgs.kiln-ci`). Note
     that the underlying user unit name inside the module must remain `kiln.service` unless
     `src/main.rs:995` is generalized.

3. **nixpkgs packaging norms and what changes when upstreaming from the in-repo flake:**
   - **In-repo flake:** Acceptable and common upstream; nixpkgs does not import upstream flakes
     directly and maintains its own expressions under `pkgs/by-name/` and `nixos/modules/`.
   - **Package structure:** `pkgs/by-name/ki/kiln-ci/package.nix` using `finalAttrs:` pattern,
     `fetchFromGitHub` (with `tag = "v${finalAttrs.version}"` and `hash`), `cargoHash` (single
     FOD instead of `cargoLock.lockFile`), `doInstallCheck = true`,
     `nativeInstallCheckInputs = [ versionCheckHook ]`, and
     `passthru.updateScript = nix-update-script { };`.
   - **`meta` expectations:** `description` (capitalized, no leading article, no trailing period,
     must not repeat the package name), `homepage`, `changelog` (GitHub release/CHANGELOG URL),
     `license = with lib.licenses; [ mit asl20 ];`, `maintainers` (at least one listed maintainer
     from `maintainers/maintainer-list.nix`), `mainProgram = "kiln"`,
     `platforms = lib.platforms.linux`.
   - **Two stale nixpkgs names in the baseline draft:**
     - `pkgs.nixfmt-rfc-style` now prints a deprecation warning (`nixfmt-rfc-style is now the same
       as pkgs.nixfmt which should be used instead`); use `pkgs.nixfmt`.
     - `pkgs.docker-distribution` **throws an evaluation error** (`pkgs/top-level/aliases.nix:764`:
       renamed to `pkgs.distribution`, currently `3.1.2`). Not used by the plan anyway, but the
       note in "What Nix cannot own" / Phase 5 should cite `pkgs.distribution` if referenced.

### Evidence

- nixpkgs `7687e73ff439`:
  - `pkgs/by-name/ki/kiln/package.nix` (`kiln-0.4.1`, Gemini SSG).
  - Absence of `pkgs/by-name/ki/kiln-ci/` and absence of `kiln` under `nixos/modules/`.
  - `pkgs/by-name/README.md`, `pkgs/README.md`, `doc/hooks/versionCheckHook.section.md`,
    `doc/release-notes/rl-2511.section.md:344` (`nix-update-script`).
  - `pkgs/top-level/aliases.nix:764` (`docker-distribution` throws; `pkgs/by-name/di/distribution/package.nix` is `3.1.2`).
  - `nix eval nixpkgs#nixfmt-rfc-style.version` warning (`1.5.0`, use `pkgs.nixfmt`).

### Confidence

**High.** Verified directly via `nix eval` and reading nixpkgs at `7687e73ff439`.

---

## j. Self-update kill switch

### Answer

1. **`src/update.rs:437` verified:**
   Exact. `src/update.rs:437-440` computes `let exe = current_exe()?; let staged = sibling(&exe,
   ".new");` and copies the downloaded binary beside the running executable (`tokio::fs::copy`),
   then stages `<exe>.prev` and atomically renames (`src/update.rs:457-461`). On `/nix/store`,
   this fails with `EROFS`.

2. **Full surface that must be disabled (broader than the baseline draft listed):**
   Disabling only `POST /api/update/apply` and `update::on_start` leaves background GitHub release
   polling, `auto_update`, the Overview update banner, and clickable Update/Check controls active.
   The complete kill-switch surface is:
   1. **Startup boot counter & rollback:** `update::on_start(&data)` (`src/main.rs:757`,
      `src/update.rs:556-591`) — would attempt `roll_back` (renaming `<exe>.prev` onto `<exe>`) if
      a stale `pending.json` existed. Skip when disabled.
   2. **Background update supervisor:** `update::supervise(app.clone())` (`src/main.rs:840`,
      `src/update.rs:604-631`) — sleeps 60 s, clears `pending.json`, polls GitHub releases every
      6 hours, and calls `start()` when `cfg.auto_update` is true. Skip when disabled.
   3. **HTTP API endpoints (`src/web.rs:141-144, 1184-1215`):**
      - `GET /api/update` (`update::json`, `src/update.rs:140-161`): return a flag such as
        `"managed": true` (or `"self_update": false`) so the UI renders a static "updates managed
        by package manager" note instead of controls.
      - `POST /api/update/check`, `POST /api/update/apply`, `POST /api/update/cancel`: return a
        clear 4xx (`409` or `400`) message explaining that self-update is disabled.
   4. **`/api/state` summary & Overview banner:** `update::compact(&app)` (`src/web.rs:974`,
      `src/update.rs:164-170`) feeds the Overview "kiln X.Y.Z is available" banner
      (`src/dashboard.html:1257-1260`). Return `null` / empty when disabled.
   5. **Dashboard Settings › Updates UI:** `src/dashboard.html:2228-2237` (`Auto update` switch,
      `Release repo` input) and `updHTML()` (`src/dashboard.html:2449-2462`: `Check now`,
      `Update to`, `Cancel update` buttons). Replace with a read-only "managed externally" state.
   6. **Config validation / `auto_update`:** `Config.auto_update` (`src/main.rs:91, 142`) and
      `POST /api/config` should refuse or force `auto_update = false` when the kill switch is
      active.
   7. **Re-exec path remains intact:** `POST /api/restart` (`src/web.rs:145, 1224-1231` ->
      `update::restart` at `src/update.rs:192-236` -> `restart_into` at `515-533` -> `reexec` at
      `547-552`) calls `std::env::current_exe()`, strips any `" (deleted)"` suffix, and `exec`s
      the store binary. It does not write to `/nix/store` and stays working (re-running the
      current generation until systemd restarts the unit).

### Evidence

- `src/update.rs:140-170, 192-236, 260-315, 385-466, 515-591, 604-631`.
- `src/main.rs:91, 142, 757, 840`.
- `src/web.rs:141-145, 974, 1184-1231`.
- `src/dashboard.html:1257-1260, 2228-2237, 2449-2462`.

### Confidence

**High.** Every code path in `src/update.rs`, `src/main.rs`, `src/web.rs`, and `src/dashboard.html`
was inspected directly.
