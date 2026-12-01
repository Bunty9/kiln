# Architecture

kiln is one Rust binary (`kiln serve`) that turns a Linux box into a pool of ephemeral CI runners for GitHub Actions, GitLab CI and Gitea Actions, one KVM virtual machine per job. The lifecycle below is written for GitHub; [GitLab jobs](#gitlab-jobs) and [Gitea jobs](#gitea-jobs) say what differs. This page describes the pieces, the life of a job, and the design decisions behind them. For the settings mentioned here see [configuration.md](configuration.md); for the threat model see [../SECURITY.md](../SECURITY.md).

```
   Forge: GitHub, GitLab or Gitea (REST API)
     ^   |
     |   | poll queued jobs (GitHub: ETag-cached runs and jobs),
     |   | register a single-use runner, delete runner, job + run details
     |   v
 +--------------------------------------------------------------+
 | kiln serve (one process)                                     |
 |                                                              |
 |  scheduler ---- launch/reap ----> VM supervisor (per VM task)|
 |  (tick every poll_secs)             |  qemu-img overlay      |
 |                                     |  spawn QEMU (or        |
 |  mirror supervisor                  |    rootlesskit+QEMU)   |
 |  (registry on 127.0.0.1:5000)       |  read console, decide  |
 |                                     |  cache commit, cleanup |
 |  web/API  :7878 (axum, embedded     |                        |
 |  dashboard.html, access guard)      |                        |
 +-------------------------------------|------------------------+
             ^  tailnet only            | serial ttyS0 (console + control)
             |                          | serial ttyS1 (steps, unix socket)
          you / browser                 v
                         +--------------------------------+
                         | job VM (Ubuntu 24.04, q35, KVM)|
                         |  disk   = overlay of base.qcow2|
                         |  vdb    = overlay of repo cache|
                         |  kiln-job -> run.sh --jitconfig|
                         |  reaches host as 10.0.2.2      |
                         +--------------------------------+
   base image: `kiln bake` (cloud-init recipe guest/user-data.yaml)
```

## Components

**Scheduler and poller** (`main.rs`). A loop that runs a "tick" every `poll_secs`. Each tick checks the token, rate-limit pause and base image, asks each forge which jobs are queued, decides how many VMs to launch or drop per repo and size, and publishes the poll status that the dashboard shows. At startup, before the first tick, it deletes offline idle `kiln-*` runners that a crashed kiln left registered.

**Forge clients** (`forge/`: `gitlab.rs`, `gitea.rs`, plus the shared `mod.rs`). One per configured GitLab or Gitea forge, behind the same `Forge` enum as GitHub: demand, runner registration and retirement, the facts for the verdict, runs, jobs and logs for the dashboard. Tokens are read from `<data>/forges/<id>.token` or the environment, sent only in sensitive headers, with no redirects followed and no proxy.

**GitHub client** (`github.rs`). A small `reqwest` wrapper. GET responses are cached by ETag, so a 304 is free against the rate limit. It tracks `x-ratelimit-*` headers and pauses on a rate-limit 403 or a 429, per auth identity: the token, or in App mode each installation. A paused token stops the whole tick; a paused installation only skips its repos, each with a repo error. It also does JIT config generation, runner deletion, the cache trust lookup, the optional hello PR and the dashboard's proxied calls.

**VM supervisor** (`vm.rs`). One async task per VM. It creates the overlay, spawns QEMU, reads the console, tracks the runner's lifecycle, enforces timeouts, takes the debug-hold decision, commits or discards the cache overlay, and deletes everything when the VM ends. The same module holds the launch gates, the resource budget, the reaper, the egress ruleset and probe, `bake`, and the `doctor` checks.

**Bake** (`vm.rs`, `guest/user-data.yaml`). Builds `images/base.qcow2`: downloads the Ubuntu 24.04 cloud image and its kernel (all together so they match), fetches the latest `actions/runner` release, renders the cloud-init recipe, boots a one-off VM that installs packages, the runner, the pinned GitLab and Gitea runners (version and SHA-256 compiled into kiln) and Node (each tarball checked against nodejs.org's `SHASUMS256.txt`), then freezes the result. Image and kernel are swapped in by rename, so a job never sees a half-copied file. `base.json` records the recipe version; kiln launches nothing on an image from an older recipe until it is rebaked.

The bake also patches the unpacked runner for the local Actions cache (`kiln-patch-runner`). The runner overwrites `ACTIONS_RESULTS_URL` and `ACTIONS_CACHE_URL` for every action from the job message, so a job-started hook cannot redirect `actions/cache`. The patch renames the two data keys the runner looks up (`ResultsServiceUrl`, `CacheServerUrl`, same-length UTF-16LE literals in `bin/Runner.Worker.dll`), so the hook's `$GITHUB_ENV` values survive. It applies only if each literal occurs exactly once (and never as UTF-8); otherwise the runner stays stock. The guest records `patched` or `unsupported <reason>` in `/etc/kiln/gha-cache`, prints it as a `kiln: gha-cache` line that kiln copies into `base.json` (`gha_cache`), and on a patched image `kiln-prejob.sh` points both URLs at `10.0.2.2:5001` (or, if that does not answer, the results URL at GitHub so artifacts still work).

**Actions cache** (`ghacache.rs`, `ghapeer.rs`). A separate axum server on `127.0.0.1:5001`, always listening on Linux (never the dashboard router, never behind the dashboard key). Job VMs reach it as `10.0.2.2:5001` (an extra DNAT and accept pair in the filtered-egress rules, like the mirror). Who is calling comes from the kernel, never the job: the peer socket's inode in `/proc/net/tcp`, the process that owns it, and that process's `kiln-vm-<id>.scope` cgroup (or the pid kiln started for the VM where there are no scopes). The runtime token is only cross-checked against the VM's runner id. An unidentified peer, a VM whose image is not patched, or one with the cache off gets every request reverse-proxied to GitHub's Results service with its `Authorization` header passed through and never logged. For an identified VM it answers the Twirp `CacheService` calls (create, finalize, get download URL) and the blob PUT and GET the toolkit uses, streaming blocks to disk; every other Results path (artifacts) is proxied. Writes are staged per VM and promoted by `finish_cache` under the same verdict that commits the cache disk, then trusted entries are evicted LRU under `gha_cache_gb` (staged bytes have their own caps and never evict). The dashboard's per-repo numbers come from one directory walk a minute (`ghacache::usage`).

**Mirror** (`mirror.rs`). Supervises a pinned `registry` binary as a Docker Hub pull-through cache on host loopback. Details under [Docker mirror](#docker-mirror).

**Web and API** (`web.rs`). An axum server that serves the dashboard (one HTML file embedded in the binary with `include_str!`) and a JSON API, behind an access guard. See [API](#api).

**Guest scripts** (inside `guest/user-data.yaml`, installed in the image). `kiln-job` is the boot entry: it reads the JIT config, runs one job and powers off. `kiln-job` also has a GitLab branch (`run_gitlab`) and a Gitea one (`run_gitea`); `kiln-exec` is the GitLab custom executor, `kiln-verdict-wait` the guest side of the host verdict (see [GitLab jobs](#gitlab-jobs)), and `kiln-gate` the Gitea root exec gate (see [Gitea jobs](#gitea-jobs)). `kiln-steps` copies the runner's live step logs to the second serial port. `kiln-cache` formats and bind-mounts the cache disk, detaches it again (`detach`), and removes login tokens from it after a job (`scrub`). `kiln-prejob.sh` is the runner's job-started hook: it fails a job whose event is a pull request, or a `workflow_run` triggered by one, from another repository, and runs tag pushes and `release` events without the cache. `kiln-bake` is the one-time setup.

## Job lifecycle

1. **Queued.** The scheduler sees a queued job whose labels are ours (see [Sizes](#sizes)).
2. **Decision.** If the repo has more queued jobs of that size than VMs that are booting or idle, and the gates and budget allow, it launches the difference.
3. **JIT config.** kiln calls `generate-jitconfig` for the repo with a name like `kiln-<unix time>-<seq>` and the labels for that VM's size. The result is a single-use, auto-deregistering runner. The config is written to `<vm>/jit` with mode 0600 and handed to the guest as a fw_cfg file (`-fw_cfg name=opt/kiln/jit,file=...`), and on x86 also as an SMBIOS OEM string (`-smbios type=11,path=...`), which is what x86 guests read (the stock image has no `qemu_fw_cfg` module; arm64 bakes install it). Both are read by QEMU at start, and `file=`/`path=` keep the secret out of `ps`. kiln deletes the file as soon as the guest prints its first console line, which proves QEMU has read it. This happens before the VM's directory exists and before any disk or QEMU: if GitHub refuses (or does not answer), the attempt costs one API call, the VM record ends `failed` with a note like "runner registration failed: GitHub returned HTTP 500 (generate-jitconfig)", and nothing is left on disk (the record is kept in memory only, marked `mint_failed`, and only the latest 5 are kept; the dashboard does not count them as job failures or notify about them).
4. **Overlay.** `qemu-img create` makes `disk.qcow2` backed by `base.qcow2`. If caching is on, a second overlay backed by the repo's cache disk is attached as `vdb`.
5. **Boot.** QEMU starts through `kiln __confine` (see [VMM confinement](#vmm-confinement)), with a seccomp filter (`-sandbox`). It (q35, KVM, `-cpu host`, virtio disk, virtio-net on user-mode networking, virtio-rng) boots `base.vmlinuz` directly with no initrd. virtio and ext4 are built into the Ubuntu kernel, which gets the runner listening about 10 seconds after the VM is created on the reference box (see [benchmarks](benchmarks.md)). `panic=1` and `-no-reboot` make a kernel panic end the VM instead of hanging. Overlay disks use `cache=unsafe` because they are thrown away anyway.
6. **Runner.** `kiln-job` runs `run.sh --jitconfig` as user `runner`. The runner prints "Listening for Jobs" (VM state becomes idle), then GitHub assigns it a job ("Running job", state busy), and finally "completed with result: ..." ends it.
7. **Result.** When the runner exits, the guest prints `kiln: decide`. kiln answers `release` (or `hold N` for the [debug hold](#debug-hold-and-the-control-channel)) and the guest powers off through sysrq. QEMU exits and closes stdout, which ends the supervisor loop.
8. **Cache.** The overlay is merged into the repo cache or discarded (see [Cache](#cache)).
9. **Cleanup.** Whatever happened, kiln deletes the disk overlay, the JIT file, the nft file, sockets and the rootlesskit state, then records the end state:
   - `done`: the runner reported a result (even a failed job is `done`; the verdict is in `result`).
   - `failed`: kiln, the host or GitHub broke (runner registration refused, QEMU exited non-zero, a job started but the runner exited without a result, the runner exited before coming online, boot timeout).
   - `unneeded` (shown as "not needed"): the runner came online but no job reached it, because the queued job went to another runner or was cancelled, and it exited. Not a failure: the dashboard does not count it, and it does not feed the backoff.
   - `killed`: killed from the dashboard, by a timeout, by the reaper, or by shutdown.
   - `lost`: it was active when kiln stopped uncleanly.
   
   A runner that never ran a job is deleted from GitHub so it does not linger offline. A VM that failed without running any job counts toward the repo's [backoff](#backoff).

`console.log` and `steps.log` stay in `vms/<id>/` along with `meta.json`.

## Scheduling

### Demand by count

GitHub gives a queued job to any idle runner whose labels match, not necessarily to the runner kiln started for it. So kiln never matches VMs to job ids. Per repo and per VM size it computes:

```
launch = queued - (booting + idle)
```

capped by free `max_vms` slots. The poll lists runs with `status=queued` and `status=in_progress` (a run is in progress while its later jobs still wait) and then each run's jobs, counting a job only once. Jobs for a size larger than the host's thread count are ignored. Repos are visited starting at a rotating offset so the first repo does not always win scarce slots.

### Sizes

`job_size` accepts a job only if every label is one of the implicit ones (`self-hosted`, `linux`, and the host's architecture: `x64`, or `ARM64` on an arm64 host) or ours, and exactly one is ours: `<label>` for the default size, or `<label>-<N>cpu` with N in 2, 4, 8, 16 (no leading zeros). RAM for a non-default size is min(N x 2048, 24576) MB; the default size uses `vm_cpus` and `vm_mem_mb`. A VM of N vCPUs registers `self-hosted, linux, x64, <label>-Ncpu`, and also `<label>` only when N equals `vm_cpus`, so a big VM never takes a default job while the default VM can also serve `<label>-<vm_cpus>cpu`. On an arm64 host (Apple Silicon, see [apple-silicon.md](apple-silicon.md)) `<label>` is `<label>-arm64` throughout and the architecture label is `ARM64`, so x64 jobs never land on arm64 VMs and vice versa.

### Gates and budgets

Before launching, a tick applies:

- **Launch gate.** Not enough memory (`MemAvailable` below the size's RAM plus 1 GB) or low disk (under 15 GB free) blocks launching and shows a banner. The disk message names the Docker mirror and repo cache sizes, the usual reclaimable hogs.
- **Egress gate.** In filtered mode, a failing egress probe blocks all launches.
- **Budget.** QEMU allocates guest RAM lazily, so `MemAvailable` alone lets a burst overcommit. The budget counts what active VMs have committed: memory is total RAM minus committed minus a 2 GB reserve, and vCPUs may oversubscribe the host's threads by 1.5x because CI load is bursty. A tick grants no more VMs than both allow.
- **`max_vms`** caps the number of active VMs; `0` pauses launching.

### Backoff

When a VM ends `failed` without ever having run a job, the repo's launches pause for 30 s x 2^fails seconds (so 60, 120, 240, 480, then a 900 s ceiling). A VM that runs a job clears the repo's backoff. The dashboard shows the retry time. A runner registration GitHub refuses with a 4xx (a missing permission, say) is such a per-repo failure.

A registration that fails with a 5xx, or that cannot reach GitHub, is GitHub's problem rather than the repo's: retrying another repo or job would fail the same way. It pauses **all** launches on that forge, warm ones included, for 1, 2, 5, then 10 minutes (capped) per consecutive failure, and does not touch the per-repo backoff. Once a pause is over kiln launches one VM as a probe (one mint attempt per step), not the whole queue; the rest wait until a registration succeeds. Each step is logged once at warn level. The first successful registration clears it. While paused, or while jobs are queued, `poll.blocked` says "GitHub is rejecting runner registration (HTTP 500) — launches paused, retrying in N min" with `blocked_kind` `github_api`, and the Overview shows it as a banner. GitHub's status page may show nothing during such an outage.

### Reaper

Surplus idle VMs (more waiting VMs than queued jobs plus the warm target) are dropped, oldest first, but only ones online for at least 30 seconds and not yet attached to a job. Deregistering the runner is the arbiter: if GitHub refuses because the runner just got a job, the VM lives. This covers cancelled jobs and jobs another runner took.

### Warm pool

`warm: {"owner/name": N}` keeps N idle default-size VMs ready per repo, so a job starts in about 4 seconds instead of waiting for a boot. Each tick launches `queued + N - waiting`. Idle warm VMs older than `warm_recycle_mins` are replaced, and their idle timeout is that plus 5 minutes. Warm launches wait while a cache commit is running or parked so that replacements boot on the new cache. If a parked commit is only blocked by idle job-less readers, kiln recycles those readers. A warm VM's `warm` flag clears when it takes a job.

### Security-policy recycling

Each VM records a fingerprint of the boot-time settings that matter for security (egress mode, debug SSH keys, whether failures are held). Idle VMs that have not taken a job and whose fingerprint differs from the current settings are deregistered, so an open-egress VM cannot pick up a job after you switched to filtered, nor can a VM carrying a removed SSH key.

### Timeouts

Not busy: `idle_timeout_mins` from VM start, which covers boot as well as waiting (the note says "boot timeout" if the runner never came online, "idle timeout" if it did). Busy: `job_timeout_mins` from the runner's "Running job". Held: the hold end plus 60 seconds. All of them are capped by a **hard lifetime cap** of (idle + job + hold) x 60 + 300 seconds from start, regardless of what the console says.

## Cache

Each repo has one persistent cache disk, `cache/<owner>__<name>.qcow2` (GitLab and Gitea repos: `cache/<forge-id>~<path>.qcow2`, `/` written `%2F`), created blank at `cache_gb` virtual size. The guest formats it on first use and bind-mounts it over `/var/lib/docker`, `~/.cache`, `~/.npm`, `~/.cargo`, `~/.rustup`, `~/go/pkg/mod`, `~/.gradle/caches`, `~/.m2/repository` and `/var/cache/apt/archives`. `/opt/hostedtoolcache` is not cached because the baked Node versions (`bake_node_versions`) live there. Docker layers, package downloads and the Rust toolchain are therefore warm with no `actions/cache` round trip. dockerd is not started at boot (the unit is disabled; `docker.socket` stays and starts it on first use). At mount everything in the cached `/var/lib/docker` except `image`, `overlay2`, `volumes` and `buildkit` is deleted (container records, plugins, swarm state, networks), so a planted restart-always container or swarm service has nothing to restore. On GitHub the first container step starts dockerd after the job-started hook has decided cold or warm; GitLab and Gitea start it only after their verdict. The cache disk is mounted ext4 with `nosuid,nodev`.

### Trust model: trusted writer, throwaway readers

Every job VM gets its own private qcow2 overlay of the repo's cache as a second disk. Any job (PR or branch) starts warm and many can run at once. kiln merges an overlay back (`qemu-img commit`) only if all of these hold:

- `cache` is enabled and the job succeeded on the console;
- GitHub's API reports the job's conclusion as `success` (the console result is controlled by the job, so it alone never earns a commit; kiln waits up to 30 s for GitHub to record the conclusion);
- the run's event is `push` and its branch is the repo's default branch (looked up through the API, cached for an hour) or one of its `cache_branches`;
- the pushed commit is really on that branch: the branch tip is resolved through `git/ref/heads/<branch>` and the compare API says the commit is identical to it or behind it. A pushed tag named like a writer branch also arrives as `event=push` with that name, and resolving the bare name could pick the tag.

On Gitea the rule is read from the job API for this VM's own runner, with a `push` to the default branch or a `cache_branches` entry (not required to be protected) and a recorded `ok` verdict. On GitLab the same rule is read from the job API: source `push` on a branch of this project, the default branch or a protected `cache_branches` branch, a job `success` on this VM's own runner, and an `ok` verdict for that job. Merge request, tag, child (`parent_pipeline`), schedule and other sources never save. Anything else is discarded with the overlay, and the job page says why ("cache not saved: pull_request event"). This mirrors GitHub's branch-scope rule for `actions/cache`: a PR can read the cache but can never poison it.

### Release builds run cold

A job for a pushed tag (`GITHUB_REF_TYPE=tag`) or a `release` event builds what gets shipped, so its job-started hook detaches the cache before the first step (Docker is stopped, every bind mount and the cache disk unmounted, Docker started again explicitly once the cache is detached) and the job runs on the clean base image. GitLab and Gitea get the same result from their verdict (`cold`), where the cache disk is detached before dockerd starts. Every successful default-branch job writes the cache, including whatever its dependencies run, so without this a dependency compromised once on the default branch could plant a toolchain in `~/.rustup` or `~/.cargo/bin` that a later release build would use (the "Cacheract" pattern). If the cache cannot be detached, the job fails.

After every job, before the overlay may be committed, `kiln-cache scrub` deletes login tokens that tools write under cached paths (`~/.cargo/credentials{,.toml}`, `~/.cache/huggingface/token`), so a trusted job's `cargo login` never reaches a later pull request. Other credentials written under cached directories would persist the same way: keep secrets out of `~/.cache`, `~/.cargo`, `/var/lib/docker` and the other cached paths, as with `actions/cache`.

### Parking and lock retry

Committing under a live reader would corrupt that reader's overlay, so a trusted overlay is first renamed to `<repo>.pending.qcow2` ("parked"). It is committed as soon as no other active VM of the repo has the cache attached. A newer trusted overlay supersedes a parked one, since every live overlay shares the same base. `qemu-img commit` takes the image write lock before touching anything, so if some QEMU still has the cache open it refuses; kiln recognises that error, leaves the overlay parked, and the next tick retries.

While a commit runs, new jobs of that repo start without the cache and say "cache busy". A failed commit deletes the cache so it starts over. A cache whose allocated size grows past 1.2 x `cache_gb` is deleted after the commit. "Clear" in the dashboard (`POST /api/cache/clear`) deletes the cache and any parked overlay, and is refused while jobs of the repo run.

## Docker mirror

`mirror.rs` downloads the registry v3.1.2 tarball once (pinned URL and SHA-256; a mismatch is refused and not retried until restart), extracts it atomically, writes its config (filesystem storage under `registry/data`, proxy to `https://registry-1.docker.io`, 168 h TTL) and supervises it with restart backoff from 5 s to 60 s. It listens on `127.0.0.1:5000`. Guests reach it as `10.0.2.2:5000` because QEMU user-mode networking maps `10.0.2.2` to host loopback, and the base image's `daemon.json` lists it as a registry mirror, so Docker falls back to Docker Hub if it is down. A broken mirror therefore never breaks a job. Every 10 minutes the supervisor enforces `mirror_gb` by wiping the data directory when over the cap.

## Egress

`egress: "open"` boots QEMU directly with user-mode networking. The guest has full outbound access through the host's NAT, including the LAN and tailnet.

`egress: "filtered"` wraps QEMU as follows, and every step fails closed:

1. The VM's QEMU is started through `rootlesskit --net=slirp4netns`, so it lives in a new, unprivileged network namespace with its own slirp4netns TAP.
2. A shell with `sh -e` first sets `net.ipv4.conf.all.route_localnet=1` and loads a generated nftables ruleset (`egress.nft`). If either fails, QEMU never starts.
3. It then `exec`s QEMU through `setpriv` with all capabilities dropped and `no-new-privs`, so QEMU cannot alter the rules after they are loaded. Without `setpriv` the VM fails closed.

The ruleset has an output chain with policy `drop`. It accepts established traffic and loopback, DNS to slirp's resolver (`10.0.2.3:53`), and the Docker mirror (`10.0.2.2:5000`, only when `docker_mirror` is on) and, for a forge with `network: internal`, that forge's `ip:port` (placed before the drops; the forge `url` must be an IPv4 literal, so no DNS answer can move the hole, and it is refused at each launch if it is loopback, a host address, link-local, inside slirp's 10.0.2.0/24 (`10.0.2.2` is the host's loopback) or port 25; the guest's own DNS answers cannot widen it because the rule matches the address only). A DNAT rule rewrites the mirror's host-loopback address to slirp4netns's host alias. Then it drops the private and special ranges: `0.0.0.0/8`, `10.0.0.0/8`, `100.64.0.0/10` (tailnet), `127.0.0.0/8`, `169.254.0.0/16` (cloud metadata), `172.16.0.0/12`, `192.0.0.0/24`, `192.168.0.0/16`, `198.18.0.0/15` and `224.0.0.0/3`. Outbound SMTP (port 25) is dropped. Finally it accepts IPv4 out of the TAP, which is the public internet. IPv6 is turned off in QEMU's network and has no accept rule. The result: a job reaches the internet, DNS and the mirror, and cannot reach the LAN, the tailnet, the host's own addresses, or any other port on host loopback.

**Readiness probe.** Before any filtered VM launches (a pass is cached for 10 minutes; a failure is retried after 5 s, doubling up to every 2 minutes; forced when you switch to filtered or change `listen` or `docker_mirror` while filtered, and by `kiln doctor`), kiln starts a probe namespace with the same ruleset and checks that the mirror is reachable, the dashboard port (via `10.0.2.2`) and the tailnet IP are not, and the internet is. It also requires `rootlesskit`, `slirp4netns`, `nft` and `setpriv`. While the probe fails the scheduler launches nothing and says why. It never falls back to open.

## VMM confinement

QEMU is the boundary between a hostile job and the host, so it runs with as little as kiln can give it, the rootless counterpart of libvirt's sVirt profile and seccomp sandbox:

- **seccomp (Linux only; macOS has neither this nor Landlock, so an escaped QEMU reaches the kiln user's files).** Every QEMU kiln starts on Linux (job and bake VMs) gets `-sandbox on,obsolete=deny,elevateprivileges=deny,spawn=deny,resourcecontrol=deny`: no `execve`/`fork` of new programs, no setuid, no obsolete syscalls, no scheduler or CPU-affinity changes. A QEMU built without seccomp rejects the option, so the VM fails to start rather than run unfiltered; `kiln doctor` checks it ("qemu sandbox").
- **Landlock.** A job VM's QEMU is exec'd by `kiln __confine --rw <vm dir>/q --ro <images dir> [--ro <repo cache disk>] -- qemu-system-x86_64 ...`, which applies a Landlock ruleset to itself first. QEMU can then read and execute the system directories (`/usr`, `/lib`, `/etc`, ...), read `/proc` and `/sys`, use `/dev/kvm` and the standard character devices (not the rest of `/dev`), read the directory `/etc/resolv.conf` points into (slirp's DNS), read the images directory and its repo's cache disk, and read and write only `<vm dir>/q` (disks, JIT secret, sockets). kiln's own files for the VM (`meta.json`, logs, nft rules) sit one level up, so QEMU cannot plant a symlink for kiln to write through. The token, the App key, the dashboard key, the audit log, other jobs' directories and other repos' caches are out of reach, as long as the data directory is not under one of the readable system paths (kiln refuses to start if it is); QEMU inherits only an allow-list of kiln's environment variables, never a token. QEMU's stdout and stderr still reach the console log, which it can append to but not open. kiln connects to the `q/` sockets (monitor, steps) through an `O_PATH|O_NOFOLLOW` handle it has checked is a socket, so a symlink planted there cannot redirect it. It cannot ptrace processes outside the sandbox (kiln, other VMs); on Linux 6.12+ (Landlock ABI 6) it also cannot signal them or use abstract unix sockets, and with the newest Landlock ABI it cannot connect to unix sockets elsewhere (tailscaled, Docker). In filtered mode the chain is `rootlesskit → sh (nft) → setpriv → kiln __confine → qemu`, so the namespace setup runs before the restriction, and rootlesskit's state directory (whose API socket can publish ports) is `<data>/rk/<id>`, outside what QEMU may touch. VM records are trusted at startup only if their `id` names their own directory. Before a trusted overlay is committed, kiln checks with `qemu-img info` that it is a regular qcow2 file backed by exactly the repo's cache disk, with no external data file: the header was QEMU's to write, and `qemu-img commit` writes wherever it points. Landlock is best effort: on a kernel without it QEMU runs unconfined, says so on its console, and the "landlock" doctor check fails.

## Debug hold and the control channel

The guest's serial console `ttyS0` (`ttyAMA0` on arm64) is QEMU's stdio. Its output is the console log and also kiln's event stream; its input is a host-to-guest control channel.

After the runner exits, `kiln-job` prints `kiln: decide` and waits up to 20 seconds for a line on `ttyS0`:

- `release`: power off.
- `hold <secs>`: write the authorized keys (passed like the JIT config, as `opt/kiln/ssh`), generate fresh SSH host keys and print their fingerprints (`kiln: hostkey ...`), start `sshd`, and wait until the time is up or a `release` line arrives.

kiln answers only the first `kiln: decide`; an early one gets `release`, which also forfeits the hold. The hold is granted only when `debug_hold_mins > 0`, a key is configured, a job actually started, its result was "Failed" or "Abandoned" (never "Canceled"), and fewer than `max_vms - 1` VMs are already held. When a job is queued and every slot is taken with at least one held, kiln releases the hold that expires first (see [configuration.md](configuration.md#debug-holds-and-the-queue)). While held, the VM's state is `held`, it keeps its memory and its `max_vms` slot, and the dashboard shows the command (`ssh -p 2201 runner@100.64.0.7`) with Release and Kill buttons. Kill sends `release` first for a clean shutdown and kills QEMU five seconds later.

### SSH publish

sshd does not run during jobs. At launch kiln only reserves a port from 2200 to 2299 (no other active VM uses it and the host can bind it), bound to the box's Tailscale IPv4 address or to loopback if Tailscale is down. The port is published to the guest only when the hold starts:

- **Open egress:** `hostfwd_add` through the QEMU monitor socket.
- **Filtered, with `rootlessctl`:** `rootlessctl add-ports` on rootlesskit's API publishes host `<ip>:<port>` to the same port in the namespace.
- **Filtered, no `rootlessctl`:** the forward is set statically at launch (`-p`), so the port is open for the whole life of the VM.

If publishing fails the VM is released instead of held and a note says so. Host keys are not baked into the image, so the fingerprints shown on the job page let you check you reached the right guest (the guest is job-controlled, so this only catches network-level impersonation).

## GitLab jobs

GitLab (`forge/gitlab.rs`) shares the scheduler, VM supervisor, cache and egress code with GitHub. What differs is how a job gets its runner and how kiln decides to let it run, because a GitLab runner is not bound to a job in advance the way a GitHub JIT runner is.

1. **Demand.** Each tick lists the project's pending jobs (keyset pages, `kiln`-tagged only) and keeps those whose tags fit one of kiln's runners (`kiln`, `kiln-<N>cpu`; `kiln-arm64...` on arm64). Each job's origin is read from the API (`ref`, `tag`, pipeline `source`, one merge request or branch lookup); a fork, an unknown source or a failed lookup counts as a fork and is not demand, so it gets no VM of its own.
2. **Registration.** kiln calls `POST /user/runners` with the token's `create_runner` scope: a `project_type` runner for that project, `run_untagged: false`, `locked: true`, `access_level: not_protected`, the size's tags, and a description `<install id>-<vm name>`. The `glrt-` token in the answer is the only credential the VM gets. It is handed over as the guest secret (`kiln.forge=gitlab`, `kiln.url`, `kiln.cred` in base64, plus `kiln.timeout`), one SMBIOS string per line on x86 and fw_cfg files on arm64, read by QEMU at start so nothing shows in `ps`, and the host's copy is deleted once the guest's first console line proves QEMU has read it.
3. **Run.** `kiln-job` checks the URL and the token shape, starts the verdict reader on the console, then runs `gitlab-runner run-single --max-builds 1` as `runner` with the custom executor `kiln-exec` (no `config.toml`; the token goes in `CI_SERVER_TOKEN`, not on the command line). The runner picks up one job, and its `received ... job=<id>` console line tells kiln which job the VM has.
4. **Verdict.** On that line kiln runs the gate (`forge::gate`, 30 s limit): it **pauses** the runner (`PUT /runners/{id}` with `manage_runner`), waits a moment, lists the jobs the runner holds (it must hold exactly the console's job id), reads the facts from the project's job API (never a `CI_*` variable, never anything from the guest), and decides `ok`, `cold` (tag or merge-train ref) or `refuse` (not this project's job, a fork, source `pipeline`, an unknown source, a pause or API error, a timeout). The line `kiln.verdict=<v> <job id>` goes back on the console's input. In the guest, `kiln-exec prepare` blocks in `kiln-verdict-wait` (60 s) before it touches any job input: refuse, timeout or garbage fails the job once with exit code 1 (the runner never retries it), the verdict's job id must equal the id in the runner's `JOB_RESPONSE_FILE`, and a second job in the same VM is refused. `cold` detaches the cache disk and restarts Docker; `ok` starts Docker, which is down at boot. A refused VM gets about 10 s to fail the job cleanly and is then killed.
5. **Job.** Without `image:` the stages run as `bash` in the VM; with `image:` they run in a container (`docker exec`) with the build directory mounted, next to the job's `services:` containers on a per-job network. Every `CUSTOM_ENV_*` value is treated as job-controlled data: quoted, never evaluated, image and service names validated and passed after `--`.
6. **Result and cache.** The runner's exit status and console say nothing the host believes. When the VM ends, kiln asks the job API for the job, only if the console bound exactly one job on a runner that started exactly one, with a recorded `ok` or `cold` verdict for that id and the job's runner id equal to this VM's runner: `success` is a pass, any other end a failure. The cache overlay is merged only for source `push` on the default branch (or a protected `cache_branches` branch) with an `ok` verdict (see [Cache](#cache)).
7. **Retire and sweep.** When a VM ends for any reason its runner is deleted (`DELETE /runners/{id}`), whatever the job did, with no pause since the VM is over. Retiring a live idle VM (surplus, warm recycling) pauses the runner first and keeps it if it already holds a job; a recycle after a security-settings change deletes it at once, since the VM is killed either way. A runner is never unpaused: it runs one job at most, and an unpause could undo the gate's pause. At startup, and about hourly, the sweep deletes this install's runners (`<install id>-` prefix, not registered by this process) that no VM can own: older than 24 hours and 10 minutes, or never contacted for over 10 minutes, never judged by status. A dashboard cancel kills the pipeline's VMs first, then asks GitLab to cancel (needs the `api` scope); the runner would only notice a cancel after about a minute.

## Gitea jobs

Gitea (`forge/gitea.rs`) shares the scheduler, VM supervisor, cache and egress code too. A Gitea runner cannot be told which job to take, and it starts the job the moment it fetches it, so the guard is inside the VM instead of in a runner hook.

1. **Demand.** Each tick lists the repo's queued jobs (the jobs listing needs Gitea 1.25), matching labels client-side and joining each job to its run. A fork pull request, `pull_request_target` from a fork and every `workflow_run` are flagged and are not demand; a banner names the repo while one is queued, but launches go on, since a VM that is handed the job refuses it.
2. **Registration.** kiln asks `repos/{repo}/actions/runners/registration-token` (Owner only) and registers an ephemeral runner with the `Register` RPC for that one job. The registration token stays in kiln's memory; the VM gets only the resulting per-runner `.runner` credential, passed as a guest secret like GitLab's.
3. **Run and gate.** `run_gitea` writes the credential, arms two independent `kiln-gate` processes (fanotify `FAN_OPEN_EXEC_PERM` on every filesystem) and starts `gitea-runner daemon --once` under the gate. Every exec of the `runner` user is held until the host's verdict. dockerd is down (`gate-docker`) until the verdict, and `vm.memfd_noexec=2` is set for the job.
4. **Verdict.** kiln reads the job id from the runner's `task started` console line, requires from the API that the job is in progress on this VM's own runner and belongs to the served repo, reads the run's event and head repository, and answers `ok`, `cold` (tag, release) or `refuse` on the console input. A refused VM gets about 10 s and is killed. If either gate dies before a verdict, the runner's processes are killed, the guest prints `kiln.gate=dead` and kiln kills the VM; a VM that ends between job start and verdict counts as a dead gate.
5. **Result, cache and cleanup.** The job's result comes from the Gitea job API for this VM's runner, never the console. The cache overlay is merged only for a `push` to the default branch or a cache branch with an `ok` verdict. The runner is deleted when the VM ends (disabled at once and deleted later if Gitea still shows its job running), and a startup and hourly sweep deletes this install's leftovers.

Gitea's own `actions/cache` does not persist: its server and work directory live on the VM's disk, so a cold run can unmount the cache disk.

## Console parsing

The runner's console lines drive the VM's state: "Listening for Jobs" (booting to idle), "Running job: <name>" (to busy), "completed with result: <r>". Because a job is root in the guest and can print anything, each step is accepted once and only forward. Lines are read in chunks of at most 64 KiB, and a longer line and its remainder are never parsed. `console.log` and `steps.log` stop growing at 64 MiB while parsing continues. Console lines can shape the timeline but never extend a VM's life beyond the hard cap. Steps output travels over the second serial port (`ttyS1`; a virtio-serial port named `kiln.steps` on arm64) to a unix socket that kiln copies into `steps.log`.

## Notifications

`src/notify.rs` holds everything. Event sources build typed events: the VM supervisor when a job ends (`job.failed`, `job.finished`), the scheduler tick for health, and the config, token, App and notify handlers for `security.changed`. A hub receives them, applies the workflow rules and each destination's event switches, and pushes onto one bounded queue per destination (oldest dropped and counted). One worker per destination renders the event for its kind, signs generic bodies, sends through a client whose DNS resolver refuses non-public addresses, and handles rate limiting (overflow folded into one message), retries and the failing state. Health events pass a debounce first: a condition must hold for 2 scheduler ticks and 60 s before it is raised or cleared, so a flapping gate does not page anyone. A failing destination raises a health problem that is announced through the destinations that are not themselves failing. See [configuration.md](configuration.md#notifications) and [SECURITY.md](../SECURITY.md).

## Shutdown and crash recovery

On the first SIGTERM or SIGINT kiln stops launching, reaps idle VMs and gives running jobs up to `stop_grace_secs` (default 25) to finish; a second signal ends the wait (under systemd: `systemctl --user kill --kill-whom=main kiln`). Job VMs run in their own process group, so a terminal's Ctrl-C reaches kiln only. Then it marks active VMs "kiln shutting down", signals every VM's kill notifier and waits up to 20 seconds in total for the supervisors to finish cleanup (delete disk and JIT secret, deregister the runner, persist the record). The systemd unit uses `KillMode=mixed` with `TimeoutStopSec=600`. To restart without killing jobs at all, use **Restart when idle** (`POST /api/restart`): it drains exactly like an update (below) and re-executes the same binary in place.

Under systemd, the unit's cgroup kill takes QEMU down with kiln; outside systemd QEMU can outlive a SIGKILLed kiln, and `kiln doctor` reports it as stray. On the next `serve`, any VM recorded as active is marked `lost` and its disk, cache overlay and JIT secret are deleted, and the scheduler's startup sweep deletes offline idle `kiln-*` runners from GitHub. A parked cache overlay survives and is committed by a later tick.

## Self-update

See [configuration.md](configuration.md#updates) for the user-facing side. `update.rs` fetches `repos/{update_repo}/releases/latest` and, on apply, the three assets of this build's flavor (`kiln-X.Y.Z-{x86_64,aarch64}-linux[-musl].tar.gz` or `kiln-X.Y.Z-aarch64-macos.tar.gz`, chosen by OS, CPU and libc; a platform with no release build refuses to update, `.sha256`, `.sig`) with `Accept: application/octet-stream`. The Ed25519 signature is checked against the key compiled into the binary before anything else, then the SHA-256. `tar -tzf` must list only paths under `kiln-X.Y.Z-.../` with no `..`, and only `kiln-X.Y.Z-.../kiln` is extracted (into `<data>/update/`); it must print `kiln X.Y.Z` for `--version` (so a validly signed old tarball under a new tag is refused). It is copied to `<exe>.new` (mode 755) next to the running executable.

Draining sets `App.draining`: `tick` launches nothing, keeps no warm VMs, treats every waiting VM as surplus (reaped through runner deregistration as usual) and reports "draining" as the blocked reason. When no VM is active and no bake runs (or after the job timeout + 2 minutes), kiln writes `<data>/update/pending.json` `{from, to, attempts: 0}`, hard-links the executable to `<exe>.prev`, renames `<exe>.new` over it, runs the normal shutdown, waits for the mirror registry to stop, and `exec`s the new binary with the same arguments: the PID stays (systemd sees no restart) and every fd std and tokio opened is close-on-exec. If the exec fails it exits 1 so systemd starts the new binary.

At `serve` start, `pending.json` (if its `to` is the running version) gets `attempts + 1`; above 2 the previous binary is renamed back and exec'd, and the reason is kept in `<data>/update/error` for the dashboard. After 60 s of serving, `pending.json` is deleted. A version that hangs without exiting is not detected.

## API

Everything is under the access guard (see [SECURITY.md](../SECURITY.md)). All writes need the `x-kiln` header, and requests from the box itself need `x-kiln-key`. Every admitted write is appended to `<data>/audit.log` as one JSON line (refused writes go to kiln's log only, so a job VM sending them in a loop cannot roll real entries out of the file): `{at, actor, from, method, path, status, note}`, where `actor` is the tailnet login or `local`, and `note` says what changed (the config keys of a save, the repo of a cache clear).

| Method and path | Purpose |
|---|---|
| `GET /` | The dashboard page |
| `GET /api/state` | Config, token status, GitHub App (`app`: id, slug, owner, accounts, repos, last refresh, error, skipped installations), poll status (queued, errors, backoff, rate limit: the token's, or in App mode the most constrained installation's with each one's in `rates` by installation id; `waiting` (queued jobs that got no VM this tick, `{repo, jobs, cpus, reason, detail?}`; `reason` is `repo_backoff`, `host_hold`, `old_image`, `launch_gate`, `egress`, `draining`, `github_api`, `held`, `repo_cap`, `slots_full` or `budget`, and `slots_full` raises no banner), blocked reason and `blocked_kind`: `draining`, `old_image`, `github_api`, `forge_api`, `egress`, `memory`, `load` (the CPU/IO pressure holds), `disk`, `budget` or `held`), the last 100 VMs (a job the verdict gate refused has `verdict: ["refuse", job id]` and a `note` starting `refused:`), `platform` (`{os, arch}` as Rust's `std::env::consts` names them: `macos` or `linux`, `aarch64` or `x86_64`), image info, host stats, mirror status, cache sizes |
| `GET /api/analytics?days=&repo=&cpus=` | Finished jobs of the last 1, 7 or 30 days from the 90-day history, for Settings › Analytics: `{first, repos, sizes, rows}` |
| `GET /api/host` | The host sampler's retained CPU and memory samples (per VM), oldest first, for the Overview host graphs |
| `POST /api/config` | Save settings (validated); returns `{restart_required, restart_needed}` |
| `POST /api/token` | Validate and save a GitHub token |
| `POST /api/app/manifest` | Start the one-click GitHub App creation: returns GitHub's form URL, the manifest and a one-time state |
| `POST /api/app/convert` | Finish it: trade GitHub's code (with the state) for the App's id and key, save them, switch to App mode |
| `POST /api/app` | Use an existing App (id and private key), checked against GitHub before saving |
| `DELETE /api/app` | Remove the App's key and record, back to token auth |
| `POST /api/app/refresh` | Ask GitHub now which repos the App is installed on; returns the `app` object of `/api/state` |
| `GET /api/doctor` | The `kiln doctor` checks |
| `GET /api/log?src=<bake or vm id>&file=<console or steps>&from=<offset>` | Incremental log read (up to 512 KiB per call) |
| `POST /api/vms/{id}/kill` | Kill a VM |
| `POST /api/vms/{id}/release` | End a debug hold early |
| `POST /api/cache/clear` | Delete a repo's cache (`{"repo":"o/n"}`; `<forge-id>:<path>` for GitLab and Gitea) |
| `GET /api/onboard` | Hello PRs this kiln has opened |
| `POST /api/onboard/hello` | Open a PR adding `.github/workflows/kiln-hello.yml` to a configured repo |
| `POST /api/bake` | Start a bake (202; refused while one runs) |
| `GET /api/telemetry` | Privacy settings preview: `{endpoint, disabled_by_env, usage, crash_example, pending_crashes}`, where `usage` is the exact report this box would send now (see SECURITY.md › Telemetry) |
| `GET /api/update` | Update status: `{current, latest, available, notes, published_at, flavor, state, error, progress, rollback, checked_at, auto, repo}`; `state` is `idle`, `checking`, `downloading`, `verifying`, `draining`, `applying` or `error`. `/api/state` carries a compact copy as `update` |
| `POST /api/update/check` | Check for a release now; returns the status (a failed check is in its `error`). 409 while a check or update runs |
| `POST /api/update/apply` | Download, verify, drain and restart into the latest release (202). 409 while a check or update runs |
| `POST /api/restart` | Drain like an update (held VMs are not waited for), then re-exec in place (`?now=true` skips the wait and kills running jobs). 409 while an update runs or when `listen` cannot be bound. `/api/state` carries it as `restart` |
| `POST /api/restart/cancel` | Cancel a draining restart and resume launching |
| `POST /api/update/cancel` | Stop a draining update and resume launching. 409 unless one is draining |
| `GET /api/tailscale` | Tailscale status and serve config |
| `GET /api/tailscale/netcheck` | `tailscale netcheck` |
| `POST /api/tailscale/ping` | Ping a peer (`{"peer": "..."}`, restricted characters) |
| `POST /api/tailscale/serve` | Turn HTTPS serve on or off (port 8443) |
| `GET /api/forges` | Each forge: id, kind, web URL, caps, auth source, served repos, health |
| `POST /api/forges`, `POST /api/forges/{id}/token`, `/check`, `/repos`, `DELETE /api/forges/{id}` | Add a GitLab or Gitea forge, try and save its token, test it, replace its project list, remove it (refused while it has running VMs). Removing deletes the token and cache disks. Audited; add, remove and token changes raise a security alert |
| `GET /api/runs?repo=` | Recent runs of a served repo (`status`, `branch`, `page` filter), in kiln's own shape with server-built links |
| `GET /api/runs/{id}?repo=` | One run with its jobs |
| `GET /api/jobs/{id}/log?repo=&from=` | A page of the forge's log for a job (`text`, `next`, `complete`) |
| `GET /api/workflows?repo=` | The repo's workflows (`[]` where the forge has none) |
| `POST /api/runs/{id}/rerun?repo=[&failed=1]`, `POST /api/runs/{id}/cancel?repo=`, `POST /api/dispatch` | The only forge writes; each needs the matching cap, `x-kiln` and is audited |

These endpoints replace the old `/api/gh/` passthrough. The `repo` must be one kiln serves, ids are numeric, and nothing else is written through them: not run approvals, deployment reviews or log deletion.
