# kiln: notes for coding agents

kiln is self-hosted CI: one Rust binary (`kiln-ci` crate, binary `kiln`) that runs each GitHub Actions, GitLab or Gitea job in a fresh rootless QEMU/KVM VM. Read [CONTRIBUTING.md](CONTRIBUTING.md) for the layout and [docs/architecture.md](docs/architecture.md) for how it fits together.

## Checks

Run before every change; CI runs the same:

```sh
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
TMPDIR=<a disk directory without ".cache" in its path> cargo test --locked
node src/dashboard.check.js src/dashboard.html
```

- `TMPDIR`: one test preallocates 1.3 GiB (a small tmpfs `/tmp` fails it), and `guest_run_gitea` fails if a path contains `.cache`.
- Nix: `nix build .#kiln` (runs `cargo test` in the sandbox; tests that need `/bin/bash` or `/usr/bin` are skipped there, see `nix/package.nix`) and `nix build .#checks.x86_64-linux.module` (a NixOS VM test, needs KVM).
- The dashboard is `src/dashboard.html`, one file with no build step; anything user data reaches goes through `esc()`.

## Rules

- **Kernel gates only in a VM.** Anything that exercises fanotify, Landlock or seccomp beyond the unit tests runs inside a QEMU/KVM guest, never on the host or in a Docker container: a container shares the host kernel, and a fanotify mark there can freeze the whole machine.
- **A `kiln serve` start stops every `kiln-vm-*.scope` of its user**, the live service's VMs included. Do not start a second kiln on a box that runs jobs; restart the service only when no VM runs.
- **Public repository.** No hostnames, tailnet names, IP addresses, customer or personal names, or home-directory paths in code, docs, commits, issues or pull requests. Use placeholders: `acme/demo`, `box.example.ts.net`, `100.64.0.7`.
- **No AI or tool attribution** (`Co-Authored-By` trailers for tools, "Generated with", and the like) in commits, pull requests or release notes.
- A user-visible change updates `CHANGELOG.md` under `Unreleased` and the docs that describe it (`docs/configuration.md` for settings, `SECURITY.md` for security behaviour, `docs/cli.md`, `docs/nix.md`) in the same pull request.
- Changing the guest recipe (`guest/user-data.yaml`) usually needs `RECIPE` bumped in `src/vm.rs`, and kiln then launches nothing on an older image until it is rebaked: say so in the changelog.
- Logic with a branch, a parser or a security decision gets a small unit test next to it. Prefer the smallest change that fixes the cause.

## Releases

Bump `version` in `Cargo.toml`, move `Unreleased` into a `## [x.y.z] - date` section with a one-paragraph summary (the release workflow uses the section as the release notes), merge, then tag `vx.y.z` on main. The workflow builds, signs and publishes the Linux tarballs and the crate. Running kilns see the release in Settings › Updates and install it after verifying its signature.
