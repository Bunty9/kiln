# kiln

[![check](https://github.com/Bunty9/kiln/actions/workflows/check.yml/badge.svg)](https://github.com/Bunty9/kiln/actions/workflows/check.yml)

![kiln dashboard: a GitHub Actions job is queued, a VM boots in its slot, live step logs stream, and the VM is deleted when the job finishes](docs/media/demo.gif)

Self-hosted CI on hardware you already own: one fresh, rootless QEMU/KVM virtual machine per GitHub Actions, GitLab CI or Gitea Actions job.

kiln is a single Rust binary with an embedded dashboard. It polls GitHub, GitLab or Gitea for queued jobs, boots a throwaway Ubuntu 24.04 VM for each one, lets a single-use runner take the job, and deletes the VM afterwards. No root, no Kubernetes, no cloud account, no runner fleet to babysit.

**Who it's for:** solo developers, small teams and homelabs with an always-on Linux box and repos on GitHub, GitLab or Gitea. It runs on one host with no failover; while the box is down, jobs wait in the forge's queue.

**What you need:**

- **Linux with KVM** (`/dev/kvm`, user in the `kvm` group), x86_64 or arm64 (arm64 and Apple Silicon are experimental). Jobs run in Ubuntu 24.04 guests of the host's architecture: no macOS or Windows jobs.
- **Tailscale.** The dashboard answers only your tailnet (and the box itself, with a key). kiln polls your forge, so no inbound port or public IP is needed.
- **GitHub Actions, GitLab CI or Gitea Actions.** kiln serves GitHub repos through a GitHub App or a token, and GitLab projects (gitlab.com or self-managed) through a bot account's token; see [GitLab](#gitlab), and Gitea repos (1.25 or newer) through a service account's token; see [Gitea](#gitea). Forgejo is not supported.

Full list: [Requirements](#requirements).

## Quick start

On the CI box, install the latest release:

```sh
flavor=x86_64-linux          # pick one from the table below
v=$(curl -s https://api.github.com/repos/Bunty9/kiln/releases/latest | grep -oP '"tag_name": "v\K[^"]+')
f=kiln-$v-$flavor.tar.gz url=https://github.com/Bunty9/kiln/releases/latest/download
cd "$(mktemp -d)"
curl -fLO "$url/$f" -fLO "$url/$f.sha256"
sha256sum -c "$f.sha256"
tar -xzf "$f"
install -Dm755 "kiln-$v-$flavor/kiln" ~/.local/bin/kiln
install -Dm644 "kiln-$v-$flavor/deploy/kiln.service" ~/.config/systemd/user/kiln.service
kiln --version
```

<details>
<summary>Optional: check the Ed25519 release signature (the same key kiln uses for its own updates)</summary>

```sh
curl -fLO "$url/$f.sig"
printf '\x30\x2a\x30\x05\x06\x03\x2b\x65\x70\x03\x21\x00' > pub.der
printf '%s' zOK6AdHJZXwFqAOUApNnaU7r5PZSCjkpAjLRu2w16ZM= | base64 -d >> pub.der
openssl pkeyutl -verify -pubin -keyform DER -inkey pub.der -rawin -in "$f" -sigfile "$f.sig"
```

</details>

| Platform | `flavor` | Notes |
|---|---|---|
| Linux x86_64 | `x86_64-linux` | needs glibc 2.39 or newer (Ubuntu 24.04, Debian 13 or later) |
| Linux x86_64 | `x86_64-linux-musl` | fully static, runs on any x86_64 Linux |
| Linux arm64 | `aarch64-linux` | needs glibc 2.39 or newer |
| Linux arm64 | `aarch64-linux-musl` | fully static, runs on any arm64 Linux |
| macOS, Apple Silicon | `aarch64-macos` | experimental, and paused after 0.2.7 (releases have no macOS build for now); follow [docs/apple-silicon.md](docs/apple-silicon.md) (launchd service, `shasum -a 256 -c` instead of `sha256sum -c`) |

Every tarball is signed with the same Ed25519 key. The macOS binary carries the linker's ad-hoc code signature, which Apple Silicon requires, but it is not notarized by Apple; a download through curl is not quarantined, so it runs without a Gatekeeper prompt. Intel Macs have no release build. You can also install [from crates.io or source](#other-ways-to-install).

Then bake the image, start the service and open `http://<box>:7878` from a device on your tailnet. A first-run stepper walks through the token, a repo and a first job.

```sh
kiln doctor        # checks KVM, tools, disk, memory, token, mirror, Tailscale
kiln bake          # one time: Ubuntu 24.04 cloud image + runner, takes 5 to 10 minutes
systemctl --user daemon-reload && systemctl --user enable --now kiln
loginctl enable-linger $USER    # keep running while logged out
```

Point a workflow at it:

```yaml
jobs:
  test:
    runs-on: [self-hosted, kiln]
```

On GitLab a job asks for `tags: [kiln]`, on Gitea for `runs-on: [kiln]`; see [GitLab](#gitlab) and [Gitea](#gitea).

## GitLab

kiln serves GitLab projects on gitlab.com and on self-managed GitLab (16.0 or newer is accepted, 17 or newer recommended; the runner in the image is GitLab Runner 19.4.1, pinned, and the whole path was tested end to end against GitLab CE 19.4.1). The job's code runs exactly as on GitHub: one fresh VM per job, deleted afterwards.

- **What works:** plain jobs, `image:`, `services:` (Docker runs inside the VM) and artifacts. A job asks for kiln with `tags: [kiln]` (or `kiln-4cpu` and the other sizes); untagged jobs and other tags are left to your other runners.
- **Cache:** the repo cache disk (Docker layers, package and toolchain caches) works as on GitHub and follows the same trust rule: only a successful `push` pipeline on the default branch (or a protected branch listed in `cache_branches`) saves it, merge request, tag and child pipelines never do, and tag pipelines run without the cache.
- **Setup:** a dedicated bot user as Maintainer on only the served projects, with a token that has `create_runner`, `manage_runner` and `read_api`. A Maintainer's `read_api` token can read the project's CI/CD variables, so read the [token power](SECURITY.md#gitlab) note first. Steps and every setting: [docs/configuration.md](docs/configuration.md#gitlab).
- **Safety:** merge requests from forks, multi-project downstream pipelines and anything kiln cannot classify are refused before any job code runs; see [SECURITY.md](SECURITY.md#gitlab).

Not yet covered: `docker:dind`, gitlab.com's own tier and rate-limit behaviour, and arm64 hosts.

## Gitea

kiln serves Gitea repos on your own server: **1.25 or newer** (1.26.3 or newer recommended; end-to-end tested against Gitea 28.1.0 with `gitea-runner` 5.0.0, pinned in the image). One fresh VM per job, deleted afterwards.

- **What works:** plain jobs, JavaScript actions such as `actions/checkout`, job-level `container:` and `services:` (Docker runs inside the VM), tags (run cold), rerun (1.26+) and cancel (28+) from the dashboard. A job asks for kiln with `runs-on: [kiln]` (or `kiln-4cpu` and the other sizes) in `.gitea/workflows` or `.github/workflows`.
- **Cache:** the repo cache disk works as on GitHub with the same trust rule. Gitea's `actions/cache` does **not** persist between jobs (the runner's cache server lives on the VM's disk); rely on the cache disk.
- **Setup:** a dedicated service account that is the repo's **Owner** (Gitea gives the runner registration token only to an Owner), with a token that has `write:repository` and `read:user`. That account can change or delete the repo, so read the [account power](SECURITY.md#gitea) note first. Steps: [docs/configuration.md](docs/configuration.md#gitea).
- **Safety:** every Gitea job waits behind a root exec gate in the VM until kiln's host verdict; fork pull requests, `pull_request_target` from a fork and every `workflow_run` are refused before any job code runs; see [SECURITY.md](SECURITY.md#fork-pull-requests).

## Why

- **A clean machine for every job.** Each job gets its own VM with a private copy-on-write disk. Nothing survives the job, so no state leaks between runs and there is no cleanup to forget.
- **Your hardware, no metered minutes.** An always-on Linux box replaces hosted runner minutes, and kiln costs nothing to run per job.
- **Fast start.** Direct kernel boot takes a fresh VM to a listening runner in seconds, and an opt-in warm pool of pre-booted VMs shortens job start-up further. See [Performance](#performance) for measured numbers.
- **Hosted-runner feel.** Real Docker, `services:`, `sudo apt install`, nested KVM and the usual `setup-*` actions work, because it is a real VM and not a container.
- **Warm caches that pull requests cannot poison.** A per-repo cache disk keeps Docker layers and package caches between jobs, and (opt-in, GitHub repos on Linux) `actions/cache` itself is served from the box. Any job reads them; only a successful push to the default branch writes them.

## Performance

| Metric (kiln v0.2.4, Ryzen 7 3700X, 32 GB, NVMe, 4 vCPU job VM) | kiln | GitHub `ubuntu-latest` |
|---|---|---|
| kiln's CI job (fmt, clippy, test, cargo-deny), warm cache | 57 s median (p95 60, n=11) | 157 s median (p95 168, n=11) |
| Same job, empty Rust cache | 193 s median (p95 200, n=11) | — |
| VM created → runner listening (kiln's VM records) | 10 s median (p95 15, min 9, max 36, n=100) | — |
| Job queued → started, VM booted for the job (cold) | 23 s median (p95 47, min 17, max 50, n=13) | 2 s median (p95 3, n=15) |
| Job queued → started, warm pool (1 pre-booted VM) | 4 s median (p95 10, min 3, max 15, n=11) | — |
| `docker build` (examples/docker-build), first build in job | 2.5 s median (n=10) | 2.4 s median (n=10) |
| Same build repeated | 0.83 s | 0.20 s |
| 100 MiB HTTPS download | 44 Mbit/s | 269 Mbit/s |

Most of the CI speedup comes from the persistent cache disk (tools and build artifacts survive between jobs); with an empty cache kiln is slower than a hosted runner. Network throughput is limited by user-mode networking and the box's uplink.

Measured on the reference box, a Ryzen 7 that also runs kiln's own CI. Method, hardware details and raw numbers: [docs/benchmarks.md](docs/benchmarks.md).

## Why not X?

- **`actions/runner` directly on the box.** The simplest setup and just as fast, but every job shares one long-lived machine: files, processes, Docker images and credentials persist, and a pull request that runs there can leave something behind. Fine for one trusted repo. kiln gives each job a fresh VM and a single-use runner instead.
- **[Actions Runner Controller](https://github.com/actions/actions-runner-controller) (ARC).** GitHub's open-source Kubernetes operator for autoscaling runners. The better choice if you already run Kubernetes and want runners spread across a cluster. kiln needs no Kubernetes and runs each job in a full VM rather than a pod.
- **[actuated](https://actuated.com/).** A Firecracker microVM per job on your own servers, managed by a closed-source hosted control plane with a paid per-server subscription. The better choice if you want a supported commercial product, Arm builds or a fleet of servers. kiln is open source and free, has no external control plane, and uses full QEMU VMs.
- **[RunsOn](https://runs-on.com/).** Ephemeral runners in your own AWS account, deployed as one CloudFormation stack, source-available under a commercial license (free for non-commercial use). The better choice if your compute lives in AWS and you want to scale out. kiln needs no cloud account and runs on hardware you already have.
- **[Ubicloud](https://www.ubicloud.com/).** An open-source (AGPL) cloud that sells managed GitHub runners, x64 and arm64, billed per minute. The better choice if you want cheaper hosted runners and no machine to look after. With kiln, code and secrets stay on your own box.
- **GitHub-hosted runners.** A fresh VM per job with zero maintenance, plus macOS, Windows and arm64, billed per minute on private repos. The better choice if you have no always-on box, need those platforms, or need more capacity than one host. kiln gives the same fresh-VM model on your own hardware, with persistent per-repo caches, an `actions/cache` served from your own box that a pull request can't poison, and no per-minute bill.

## Features

- One VM per job, QEMU/KVM with direct kernel boot, on a qcow2 overlay of a frozen base image. Deleting the overlay erases the job.
- Rootless: needs only `/dev/kvm` and QEMU. Runs as a systemd user service. On Linux each VM's QEMU runs under seccomp and, where the kernel supports it, Landlock; on macOS it has neither (see [SECURITY.md](SECURITY.md#vmm-confinement)).
- Single-use runner credentials (a JIT runner on GitHub, a per-job credential on GitLab and Gitea), so no job VM holds a reusable registration token.
- VM sizes chosen by label: `kiln`, `kiln-2cpu`, `kiln-4cpu`, `kiln-8cpu`, `kiln-16cpu`.
- Demand-based scheduling by queued-job count, with memory, vCPU and disk gates and per-repo failure backoff.
- Per-repo persistent cache disk (Docker layers, npm, cargo, pip, Go, Gradle, Maven) with a trust rule: any job reads it, only a successful push to the default branch (or a configured cache branch such as `dev`) writes it. Tag and release builds run without it.
- Optional local Actions cache (`gha_cache`, Linux, GitHub repos): `actions/cache`, the `setup-*` caches and rust-cache are served from the host instead of GitHub with no workflow change, and only trusted pushes can write them. See [docs/configuration.md](docs/configuration.md#actions-cache).
- Built-in Docker Hub pull-through mirror, so fresh VMs do not hit Docker Hub rate limits.
- Optional filtered egress: job VMs reach the internet and the mirror only, not your LAN or tailnet.
- Debug hold: a failed job's VM stays up for SSH for a while.
- Optional warm pool of pre-booted idle VMs per repo.
- GitHub, GitLab and Gitea in one kiln, each with its own token, projects and trust rules.
- Embedded dashboard: setup stepper, live console and step logs, job timelines, repo and workflow views, settings, diagnostics.
- Installable as an app (PWA) over Tailscale HTTPS, with its own window, icon and shortcuts. See [Install as an app](docs/configuration.md#install-as-an-app).
- A command line for scripts and agents: `kiln status`, `jobs`, `logs`, `wait <run-id|sha>` (exit codes tell a failed run from a cancelled one or a lost VM) and `rerun`. See [docs/cli.md](docs/cli.md).
- Auto-rebake of the base image when the GitHub runner version or image age goes stale, or the baked Node versions change.
- Fork pull requests refused by kiln itself, before any of their code runs.
- Signed self-updates that roll back if the new version fails to start.
- Baked Node versions of your choice (`bake_node_versions`) for offline `setup-node`.
- **Alerts anywhere.** Job failures, chosen workflows, box health and security changes go to Slack, Discord, ntfy or any HTTPS endpoint (generic endpoints get Standard Webhooks signatures).

## Requirements

- Linux (x86_64, or arm64 and experimental) with read/write access to `/dev/kvm` (the user must be in the `kvm` group).
- `qemu-system-x86_64` (`qemu-system-aarch64` on arm64), `qemu-img`, `xorriso`, `curl` and `tailscale` on `PATH` (`kiln doctor` checks them).
- The box on a Tailscale tailnet. The dashboard answers only tailnet devices of the box's owner (or users in `allowed_users`), and the box itself with a dashboard key.
- About 15 GB of free disk at a minimum (kiln refuses to launch VMs below that), plus room for the base image, caches and the Docker mirror.
- For GitHub, a GitHub App (created from the dashboard) or a token that can manage runners on your repos (see [Setup](#setup)). For GitLab or Gitea, a bot or service account and its token ([GitLab](#gitlab), [Gitea](#gitea)).
- The glibc release binaries (`x86_64-linux`, `aarch64-linux`) need glibc 2.39 or newer (Ubuntu 24.04, Debian 13 or later); the `-musl` builds do not. To build from source you need Rust 1.89 or newer.
- For filtered egress only: `sudo apt install rootlesskit slirp4netns nftables uidmap util-linux`.
- Experimental, not yet tested on a real Mac: an Apple Silicon Mac running arm64 job VMs with Hypervisor.framework. See [docs/apple-silicon.md](docs/apple-silicon.md).

## Installing and running

### Other ways to install

From crates.io: the crate is `kiln-ci` (`kiln` is taken there); the binary is still `kiln`. `--root ~/.local` puts it where the service unit expects it.

```sh
cargo install kiln-ci --locked --root ~/.local
v=$(kiln --version | awk '{print $2}')
curl -fsSL "https://raw.githubusercontent.com/Bunty9/kiln/v$v/deploy/kiln.service" \
  | install -Dm644 /dev/stdin ~/.config/systemd/user/kiln.service
```

From source:

```sh
git clone https://github.com/Bunty9/kiln && cd kiln
cargo build --release
install -Dm755 target/release/kiln ~/.local/bin/kiln
install -Dm644 deploy/kiln.service ~/.config/systemd/user/kiln.service
```

Then bake and start the service as in [Quick start](#quick-start).

On NixOS, the repository is a flake with a package and a `services.kiln` module: see [docs/nix.md](docs/nix.md).

### The service

The unit ([`deploy/kiln.service`](deploy/kiln.service)) runs `~/.local/bin/kiln serve` with `Restart=on-failure` and `KillMode=mixed`. On stop, kiln stops launching, gives running jobs up to `stop_grace_secs` (default 25) to finish, then kills its VMs and deregisters runners that never got a job; leftovers are swept at the next start. You can also bake from the dashboard instead of the CLI.

### The dashboard

Open `http://<box>:7878` from your own devices on the tailnet (or as a user listed in `allowed_users`). On first run a stepper walks through the token, the base image, a repo and a first job. To get HTTPS (needed for browser notifications), turn on Serve in Settings › Network, which publishes the dashboard at `https://<box>.<tailnet>.ts.net:8443`. The tailnet must have HTTPS certificates enabled (Tailscale admin console › DNS › HTTPS Certificates); without them kiln refuses and says so.

### Setup

This is the GitHub setup; for GitLab and Gitea see [GitLab](#gitlab) and [Gitea](#gitea), or add the forge under Settings › Forges.

1. **GitHub token.** kiln looks for `KILN_GITHUB_TOKEN`, then `GITHUB_TOKEN`, then the token saved from the dashboard, then `gh auth token`. A classic PAT needs the `repo` scope (plus `workflow` for the hello PR). A fine-grained token needs *Administration: write* and *Actions: read/write* on each repo (add *Contents* and *Workflows: write* only if you want kiln to open the hello PR). Saving a token checks that it authenticates and reports each repo's runners-API result. Details in [docs/configuration.md](docs/configuration.md#github-token).
2. **Repos.** Add them on the Repos tab as `owner/name`.
3. **Workflows.** Opt a workflow in with `runs-on` (below). The Repos tab can open a PR that adds a small `kiln-hello.yml` workflow for you.

## Using kiln in workflows

Jobs opt in with `runs-on: [self-hosted, kiln]` (GitHub; GitLab and Gitea use the same labels as `tags:` and `runs-on:`). The label picks the VM size. Plain `kiln` gets the default size (`vm_cpus` / `vm_mem_mb`, 4 vCPU and 8 GB unless changed). Add exactly one size label to choose another:

| `runs-on` | vCPU | RAM |
|---|---|---|
| `[self-hosted, kiln]` | `vm_cpus` (4) | `vm_mem_mb` (8 GB) |
| `[self-hosted, kiln-2cpu]` | 2 | 4 GB |
| `[self-hosted, kiln-4cpu]` | 4 | 8 GB |
| `[self-hosted, kiln-8cpu]` | 8 | 16 GB |
| `[self-hosted, kiln-16cpu]` | 16 | 24 GB |

`kiln` is the configurable `label`. Non-default sizes get RAM of min(N x 2 GB, 24 GB); disk is baked into the image (`vm_disk_gb`). A job must name exactly one kiln label: `[kiln, kiln-8cpu]` or `[kiln, gpu]` is not ours and is never picked up. A size larger than the host's thread count is not served either (the job simply waits). A VM registers `kiln-Ncpu`, plus plain `kiln` only when N is the default size, so a big VM never steals a default job.

kiln's own CI ([`.github/workflows/ci.yml`](.github/workflows/ci.yml)) runs this way. For stack compatibility (Node, Python, Go, Rust, Java, Docker, Playwright and more), pricing and migration tips, see [docs/stacks.md](docs/stacks.md).

## Updates

kiln updates itself from signed GitHub releases: Settings › Updates shows when a new version is out, with its release notes. **Update** downloads the release, checks its Ed25519 signature against the key built into kiln, lets running jobs finish (no new VMs start meanwhile), swaps the binary and restarts in place. If the new version fails to start twice, kiln restores the previous one. Set `auto_update` to install new releases on its own when the box is idle. Each release ships a glibc build and a fully static musl build for x86_64 and arm64 Linux (an Apple Silicon build up to 0.2.7, paused for now); kiln updates to the same kind and CPU it is. A kiln installed with Nix does not update itself: rebuild instead. Details: [docs/configuration.md](docs/configuration.md#updates).

## Dashboard tour

A first-run stepper takes over until kiln is set up. After that there are four pages:

- **Overview:** health banners only when something needs you (token, image, backoff, rate limit, memory, mirror), one "chamber" per VM slot with live timers, jobs today, failures, median job time and an estimate of minutes saved against GitHub-hosted prices. The Host card splits CPU and memory by job VM and opens into live charts of the last hour.
- **Jobs:** every job VM, filterable. The detail page shows a queue, boot, wait and job timeline, the exit reason, and three log sources: live **console**, live **steps** (the runner's `_diag/pages`, mirrored over a second serial port) and the forge's own log (GitHub, GitLab or Gitea) once the job finishes. ANSI colour, follow, wrap, copy, download, and a Kill button.
- **Repos:** connected repos on every forge, whether jobs actually route to kiln, workflows (with dispatch), recent runs (rerun or cancel), jobs and steps.
- **Settings:** capacity (and pause), timeouts, access, forges (GitHub token or App, GitLab and Gitea tokens and projects), image (rebake, Docker mirror, auto-rebake), cache, debugging, network (egress mode, Tailscale peers, ping, netcheck, HTTPS serve), notifications, diagnostics (the same checks as `kiln doctor`) and updates.

The tab title and favicon show running jobs and unseen failures. Opt-in browser notifications for failed jobs need HTTPS.

## Security model

A job is root inside its own VM, and the dashboard holds your forge tokens, so kiln is built around two boundaries.

- **The dashboard** answers only tailnet peers whose Tailscale identity is the owner of the box (or is listed in `allowed_users`), and the box itself with a secret dashboard key. It checks the `Host` header and requires a custom `x-kiln` header on writes. Job VMs reach the host through QEMU's NAT and look like local traffic, which is why local access needs the key.
- **The VM** is the isolation unit. By default (`egress: "open"`) a job has full outbound network, including your LAN and tailnet, which is fine for your own repos. With `egress: "filtered"` each VM runs in a rootless network namespace with an nftables filter that allows only the public internet, DNS and the Docker mirror (plus the one `ip:port` of a private GitLab or Gitea server, when you set its `network` to `internal`). **Switch to filtered before running untrusted pull requests, such as ones from forks.**

The repo cache is a trusted writer with throwaway readers, so a PR can read the cache but never poison it. Pull requests from forks are refused before any of their code runs: by the runner's job-started hook on GitHub, and by the host's verdict gate on GitLab and Gitea. Releases are signed with an Ed25519 key that never meets the build job, and kiln installs only releases signed with it. See [SECURITY.md](SECURITY.md) for the full threat model, the defenses, the known residual risks and how to report a problem. kiln sends nothing to its maintainers unless you opt in to anonymous usage statistics or crash reports (the dashboard asks once; Settings › Privacy shows exactly what is sent).

## Configuration

Settings live in `~/.local/share/kiln/config.json` (override the directory with `KILN_DATA`) and are edited from the dashboard. Everything applies without a restart except `listen` (the Overview then offers **Restart when idle**, which lets running jobs finish first) and `vm_disk_gb` (takes effect at the next bake). The ones you will most likely touch:

| Field | Default | Meaning |
|---|---|---|
| `repos` | `[]` | `owner/name` repos to serve |
| `label` | `"kiln"` | label jobs use in `runs-on` |
| `max_vms` | `2` | VMs at once (0 pauses launching) |
| `vm_cpus` / `vm_mem_mb` | `4` / `8192` | the default VM size |
| `egress` | `"open"` | `"open"` or `"filtered"` |
| `cache` / `cache_gb` | `true` / `30` | per-repo cache disk |
| `docker_mirror` | `true` | Docker Hub pull-through cache |
| `warm` | `{}` | pre-booted idle VMs per repo |
| `debug_hold_mins` | `0` | keep failed jobs for SSH |
| `auto_update` | `false` | install new signed releases when idle |
| `usage_stats` / `crash_reports` | unset (off) | opt-in anonymous reports, asked once on the dashboard |

The full reference (every field, range, live-versus-restart behaviour, environment variables, the data directory layout and CLI commands) is in [docs/configuration.md](docs/configuration.md).

## Known limits

- **Runner updates.** kiln pins the runner version when it bakes. GitHub stops sending jobs to runners much more than a month out of date, so kiln rebakes by itself (`auto_rebake`) once the image is stale.
- **Network throughput.** User-mode networking (slirp) tops out well below line rate and is CPU-heavy on large `docker pull`s. A future option is `passt` (still rootless) or a one-time root setup of tap devices.
- **Not yet tested.** GitLab and Gitea jobs ran on x86_64 only (arm64 hosts are untested for both); `docker:dind`, gitlab.com's tier and rate limits, Forgejo and Intel Macs are untested or unsupported.
- **Runners are per repo.** With a GitHub App, kiln serves every repo the App is installed on, but it registers runners per repo (GitLab: per project); org-level runner groups are not implemented.
- **Single host, Ubuntu 24.04 guests of the host's architecture** (x86_64; arm64, including Apple Silicon, is experimental). Scheduling is a per-repo count; there are no priorities or fair-share.
- **Filtered egress is opt-in.** It is implemented but not yet the default; DNS is not filtered.

## Documentation

| Document | Contents |
|---|---|
| [docs/stacks.md](docs/stacks.md) | Language and tool compatibility, pricing, migration tips |
| [docs/architecture.md](docs/architecture.md) | How kiln works: lifecycle, scheduling, cache, egress, API |
| [docs/nix.md](docs/nix.md) | The Nix package and the NixOS module |
| [docs/apple-silicon.md](docs/apple-silicon.md) | Running kiln on an Apple Silicon Mac (experimental, untested) |
| [docs/configuration.md](docs/configuration.md) | Every setting, environment variable, file and command |
| [CONTRIBUTING.md](CONTRIBUTING.md) | Development setup, tests, deploying |
| [SECURITY.md](SECURITY.md) | Threat model, residual risks, reporting |
| [CHANGELOG.md](CHANGELOG.md) | Release notes |

The base image recipe is [`guest/user-data.yaml`](guest/user-data.yaml) (cloud-init); it is the place to add toolchains your jobs expect. Rebake after changing it.

## License

Licensed under either of Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE)) or MIT license ([LICENSE-MIT](LICENSE-MIT)) at your option.

### Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this project by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
