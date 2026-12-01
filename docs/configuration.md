# Configuration reference

kiln keeps its settings in `config.json` inside its data directory. You normally edit them from the dashboard (Settings), which calls `POST /api/config`. You can also edit the file by hand and restart kiln.

## How the file is handled

- Location: `<data>/config.json`, where `<data>` is `$KILN_DATA` or `~/.local/share/kiln`.
- A missing file means all defaults. A partial file is fine: every field has a default, and unknown fields are ignored.
- The dashboard saves the whole object atomically (write to `config.json.tmp`, then rename) after validating it. A rejected save returns the reason and changes nothing.
- On startup kiln validates the file with the same rules as a dashboard save and refuses to start if it is invalid (so a typo like `"egress": "Filtered"` can never quietly mean open networking). The error names the field.
- Changes made from the dashboard apply to the running process. Hand edits need a restart.

"Live" below means a change from the dashboard takes effect without restarting kiln. VMs that are already running keep the values they booted with (for example the timeouts and the memory size), unless noted.

## Fields

### Core

| Field | Type | Default | Valid values | Applies | What it does |
|---|---|---|---|---|---|
| `listen` | string | `"0.0.0.0:7878"` | `host:port` socket address | restart | Address the dashboard and API bind to. The dashboard refuses anything that is not a tailnet peer or the box itself regardless of the bind address, but prefer a narrower address if the box has a public interface. After saving a new address the Overview shows "Restart needed to apply: listen" with **Restart when idle** (see [Restarting kiln](#restarting-kiln)). kiln test-binds a new address before saving it and again before a restart, and refuses one it could not serve on (not an address of this machine, a port below 1024, a port another program holds). If the configured address still cannot be bound at startup (an interface that went away, a hand edit), kiln serves on the last address that worked (`<data>/listen.last`) or else `127.0.0.1:7878`, logs it, and shows "listen X could not be bound (...); serving on Y" on the Overview. It keeps trying the configured address (5 s, doubling to 30 s) and serves on it as well as soon as it can be bound, so a tailnet address that tailscaled assigns after kiln started needs no restart. |
| `repos` | string array | `[]` | `owner/name`, using letters, digits, `-`, `_`, `.`; no duplicates (case-insensitive) | live | GitHub repositories kiln serves jobs for. Other forges' repos are in `forges`. |
| `forges` | object array | absent | each `{id, kind, url, credential, network, repos}`; see [Forges](#forges) | live | Other forges kiln serves besides GitHub (GitLab and Gitea). Absent means GitHub only, from `repos`. Set it from Settings › Forges rather than by hand. |
| `app_accounts` | string array | `[]` | GitHub logins: letters, digits and single hyphens, at most 39 characters | live | GitHub accounts, besides the App owner's, whose App installations kiln serves (App mode only; ignored with a token). Matched by login, case-insensitively. There is no dashboard field: edit `config.json` and restart kiln, or `POST /api/config`, then **Refresh** in Settings › Forges. Example: `"app_accounts": ["acme-labs"]`. |
| `label` | string | `"kiln"` | non-empty; `A-Z a-z 0-9 _ . -` | live (new VMs) | Label jobs put in `runs-on`. VMs also register `<label>-<N>cpu`. On an arm64 host (Apple Silicon) VMs register `<label>-arm64` and `<label>-arm64-<N>cpu` instead, never the plain label. |
| `allowed_users` | string array | `[]` | Tailscale login names | live | Tailnet users allowed to use the dashboard. Empty means only the owner of the CI box. Nodes tagged `tagged-devices` get in only if you list `tagged-devices` explicitly. |

### Capacity and sizes

| Field | Type | Default | Valid values | Applies | What it does |
|---|---|---|---|---|---|
| `max_vms` | integer | `2` | `0` to `64` | live | Maximum VMs at once (booting, idle, busy or held). `0` pauses launching; polling and everything else continues, and warm VMs are not kept. |
| `max_vms_per_repo` | integer | `0` | `0` and up | live | Most VMs (booting, idle or busy, warm ones included; debug holds don't count) one repo may have at once, so a busy repo cannot take every slot. `0` = unlimited. A queued job held by it waits with reason `repo_cap`. Config file only. |
| `repo_max_vms` | object | `{}` | `"owner/name"` (entries for repos kiln does not serve are ignored) to `0` and up | live | Per-repo override of `max_vms_per_repo`; `0` lifts the cap for that repo. |
| `psi_hold_cpu` | integer | `0` | `0` to `100` | live | Hold launches while the host's CPU pressure (`/proc/pressure/cpu`, `some avg10`: the share of the last 10 s tasks stalled waiting for a CPU) is above this percent. `0` = off. Applies only while at least one job VM is running, so a busy desktop never holds kiln at zero VMs; it limits overlap, not the first job. Shows as `host_hold`, in `kiln doctor` and in the Overview banner. Config file only. |
| `psi_hold_io` | integer | `0` | `0` to `100` | live | The same for IO pressure (`/proc/pressure/io`). |
| `vm_cpus` | integer | `4` | `1` to the host's thread count | live (new VMs) | vCPUs of the default size, the one plain `[self-hosted, kiln]` gets. Also used by `kiln bake` for the bake VM. |
| `vm_mem_mb` | integer | `8192` | at least `1024` | live (new VMs) | RAM in MB of the default size. Other sizes use min(N x 2048, 24576) MB unless `size_mem_mb` says otherwise. The bake VM uses at least 4096. |
| `size_mem_mb` | object | `{}` | vCPU count (`1` to the host's threads) to MB (`1024` to `1048576`) | live (new VMs) | Memory of a non-default size, e.g. `{"8": 12288}` for an 8 vCPU / 12 GB VM on a box shared with a desktop. The default size always uses `vm_mem_mb`. Set in Settings › Capacity as `8=12` (GB). |
| `vm_disk_gb` | integer | `40` | at least `10` | next bake | Virtual size of the guest disk. It is applied when the base image is baked (the image is resized then); job overlays inherit it. Rebake after changing it. |

### Polling and timeouts

| Field | Type | Default | Valid values | Applies | What it does |
|---|---|---|---|---|---|
| `poll_secs` | integer | `5` | at least `3` | live | Seconds between polls; with several forges the pace follows the slowest forge's rate-limit state, not each forge's own. On GitHub, 304 responses do not count against the rate limit, so 5 is cheap. When under 20% of the rate limit is left kiln slows to every 30 s; after a rate-limit 403 or a 429 it pauses until GitHub says to resume. With a GitHub App each installation has its own limit: only the repos of the limited installation pause (shown as a repo error), the rest keep polling, and the 20% check uses the most constrained installation. |
| `job_timeout_mins` | integer | `60` | `1` to `1440` | live (VMs started after the change) | Longest a job may run, counted from when the runner reports "Running job". |
| `idle_timeout_mins` | integer | `10` | `1` to `1440` | live (VMs started after the change) | A VM that never gets a job (boot included) is killed after this. |
| `stop_grace_secs` | integer | `25` | `0` to `570` | live | On SIGTERM (`systemctl stop` or `restart`), how long running jobs get to finish before their VMs are killed. The cap is the shipped unit's `TimeoutStopSec=600` minus about 30 s of cleanup. A host shutdown, reboot or logout of the user manager waits up to this long too. On macOS the launchd plist sets `ExitTimeOut` to 600 for the same reason; kiln reads `TimeoutStopSec` only under systemd, so there it does not shorten the grace for you. See [Restarting kiln](#restarting-kiln). |

Every VM also has a hard lifetime cap of (idle timeout + job timeout + debug hold) x 60 + 300 seconds from its start, whatever its console prints. Warm VMs use `max(idle_timeout_mins, warm_recycle_mins + 5)` as their idle component.

### Docker mirror

| Field | Type | Default | Valid values | Applies | What it does |
|---|---|---|---|---|---|
| `docker_mirror` | bool | `true` | | live (within seconds) | Run the Docker Hub pull-through cache (Linux only: ignored on macOS, where VMs pull from Docker Hub directly). On `serve` kiln downloads the pinned `registry` v3.1.2 into `<data>/bin` (SHA-256 verified, refused on a mismatch), writes `<data>/registry/config.yml` and supervises `registry serve` on `127.0.0.1:5000`. Images are cached for 7 days. If port 5000 is taken kiln leaves it alone and reports "port 5000 in use". VMs reach it at `10.0.2.2:5000` and dockerd falls back to Docker Hub when it is down. The registry contacts Docker Hub as it starts and crashes if the name does not resolve, so kiln starts it only once `registry-1.docker.io` resolves (at boot, before the network is up, it reports "does not resolve yet (waiting for the network)" and checks every 5 s). If it exits later, kiln restarts it with a backoff of 5 s growing to 60 s. |
| `mirror_gb` | integer | `20` | `1` to `500` | live | Cap on the mirror's storage. Every 10 minutes kiln measures `<data>/registry/data`; over the cap it stops the registry, deletes the data and restarts it. There is no LRU, wiping is acceptable for a cache that refills. |

### Actions cache

| Field | Type | Default | Valid values | Applies | What it does |
|---|---|---|---|---|---|
| `gha_cache` | bool | `false` | | live (new connections) | Serve `actions/cache` and the setup actions' caches from the host instead of GitHub (Linux only). The listener on `127.0.0.1:5001` is always up; a connection that is not a live kiln VM, a VM whose image is not patched, the `cache` setting off and every tag or release build is proxied to GitHub unchanged. |
| `gha_cache_gb` | integer | `20` | `1` to `500` | live | Size cap of the shared (trusted) Actions cache under `<data>/gha-cache`; over it the least recently used entries are evicted after each promotion and hourly, so a full cache keeps rotating. A job's uploads are staged outside that budget and never evict anything: they are refused (the save is skipped) once one VM has staged 10 GB or half of `gha_cache_gb` (whichever is less), all VMs together have staged this many GB, or the data disk would be left with under max(2 GB, 5%) free. An entry bigger than the whole cap is dropped at promotion. |

**Trust.** kiln learns which VM a request comes from from the kernel (the socket's owning process and its `kiln-vm-<id>.scope` cgroup; where systemd scopes do not work the local cache is off for every job, and the process kiln started for the VM only identifies traffic to proxy), never from the request; the job's token is only cross-checked against the VM's runner id. A job's saves are staged privately and visible to that job alone; they are promoted into the repo's shared cache only under the verdict that commits the repo cache disk (a successful `push` to the default branch or a `cache_branches` branch, one job on the VM, and the forge's own check where it applies) and deleted otherwise. Entries are stored per repo under a hash of the forge kind, host and full repo path, and that identity is checked on every read. "Clear cache" on a repo clears its Actions cache as well.

**How it works.** Workflows are unchanged. On an image baked with the Actions cache patch (see below), `actions/cache`, the `setup-*` actions' caches and `Swatinem/rust-cache` talk to kiln on the host (`10.0.2.2:5001` from the VM) instead of GitHub's cache service. Restores come from the host's disk, and nothing is uploaded to GitHub. Everything else the runner sends to GitHub's Results service (artifacts, step summaries) is passed through to GitHub untouched.

**Turn it on.** It is off by default while it soaks. Set `gha_cache` to `true` in Settings › Cache (or `config.json`); it applies to the next job without a restart, and the Settings › Cache page lists each repo's entries and size. `kiln doctor` has an `actions cache` row: the listener answering, and whether the image is patched for its runner.

**Requirements.**
- A Linux host (the listener is not started on macOS).
- GitHub repos. Gitea and GitLab jobs do not use it yet.
- An image baked by a kiln that has this feature (it patches the Actions runner at bake). kiln launches nothing on an older image until it is rebaked (`auto_rebake` does it by itself; or `kiln bake`, Settings › Image). If the runner's layout changes in a release kiln does not understand, the bake leaves the runner unpatched and records why (shown in Settings › Cache and `kiln doctor`), and jobs use GitHub's cache as before.
- The global `cache` setting on (it is not per repo).

**Trust rules.** The same as the cache disk: a job reads the repo's shared cache; only a successful `push` to the default branch (or a `cache_branches` branch) writes it. Pull requests read but never write, a failed job's saves are deleted, and tag and release builds skip the cache entirely. An existing key is never overwritten: the first trusted writer wins.

**Limits.**
- Clients that speak protobuf instead of JSON (sccache's GitHub Actions backend) are proxied to GitHub, not served locally.
- A single entry can be up to 10 GB.
- Over `gha_cache_gb`, the least recently used shared entries are evicted after each promotion and hourly; staged uploads never evict them and are limited separately (see `gha_cache_gb`). Entries are not expired by age.
- A re-run of a pull request starts from the shared cache, not from what an earlier run of that PR saved.
- A guest that is not a live kiln VM, or a VM on an unpatched image, is proxied to GitHub as if kiln were not there.

### Repo cache

| Field | Type | Default | Valid values | Applies | What it does |
|---|---|---|---|---|---|
| `cache` | bool | `true` | | live (new VMs) | Attach a per-repo persistent cache disk to every job and commit it back when the trust rule allows. |
| `cache_branches` | object | `{}` | `"owner/name"` (entries for repos kiln does not serve are ignored) to a list of exact branch names (case-sensitive, no wildcards; letters, digits, `-_./`) | live | Extra branches whose successful pushes also save that repo's cache, besides the default branch. For a branch model like feature, then PR to `dev`, then `dev` promoted: `{"o/n": ["dev"]}`. The other trust conditions are unchanged: only `push` events whose job GitHub reports as `success`, and the commit must really be on that branch (a tag named `dev` does not count). Pull requests never save, whatever their branch is called. |
| `cache_gb` | integer | `30` | `5` to `500` | live | Virtual size of a cache disk when it is created. A cache that has actually grown past 1.2 x `cache_gb` at commit time is deleted and starts empty. The size of existing cache files does not change. |
| `repo_cache_gb` | object | `{}` | `"owner/name"` (entries for repos kiln does not serve are ignored) to `5` to `500` | live | Per-repo override of `cache_gb`, for both the size of a new cache disk and the 1.2x reset limit. An existing disk keeps its virtual size until it is reset or cleared. Set on the repo page. |

### Image

| Field | Type | Default | Valid values | Applies | What it does |
|---|---|---|---|---|---|
| `bake_node_versions` | list of strings | `["24"]` | 1 to 4 entries, each a major (`"20"`, newest release of it) or an exact version (`"20.19.5"`) | next bake | Node versions pre-installed into `/opt/hostedtoolcache`, so `actions/setup-node` with a matching `node-version` resolves offline. The newest is the plain `node` on `PATH`. Versions are looked up on nodejs.org at bake time and recorded in `base.json`; changing the set (not just its order) marks the image stale (rebake needed). An image baked by an older kiln, before the current job hooks (fork refusal, cold release builds), is stale too. |
| `bake_apt_packages` | list of strings | `[]` | up to 32 apt package names (`a-z 0-9 . + -`, starting with a letter or digit and not ending in `-` or `+`, which apt reads as remove or install markers) | next bake | Extra packages installed into the base image (`apt-get install --no-install-recommends`), e.g. `chromium` and its fonts for a PDF render test. Recorded in `base.json`; changing the set marks the image stale. A name apt doesn't know fails the bake. |
| `auto_rebake` | bool | `true` | | live | Rebake automatically when the image is stale: while a GitHub repo is served, its runner version differs from the latest actions/runner release or it is more than 25 days old (GitLab and Gitea runners are pinned and never stale by age); either way, `bake_node_versions` or `bake_apt_packages` changed since the bake, or an older kiln baked it. At most once every 6 hours (the timer resets when kiln restarts); a rebake that failed (for example because the network was not up) is tried again after 5 minutes, then 10, 20 and so on up to the 6 hours. kiln does not start one at all while it is still waiting for the network after a start. Jobs that queue meanwhile launch on the old base, which is swapped atomically, except when the image was baked by a kiln older than the current guest recipe (`recipe` in `base.json`): then nothing launches until the rebake, because that image lacks the current job hooks (fork refusal, cold release builds). With `auto_rebake` off, rebake by hand after upgrading kiln. |
| `reclaim_lost_jobs` | bool | `true` | | live | When kiln loses a GitHub job, the runner stays busy and the run hangs until GitHub gives up on it. This covers a VM kiln lost (kiln restarted or crashed under the job), a VM killed at shutdown past `stop_grace_secs`, and a VM you killed from the dashboard; it does not cover a job killed on `job_timeout_mins` (that is a real failure and stays one). With this on, kiln asks GitHub whether the job is still running on that very runner and, if so, no other kiln VM works on the same run, and no QEMU of that VM still runs, **force-cancels the whole run** (every job in it, not only the lost one), notes it on the VM ("kiln force-cancelled run N") and logs a warning with the run URL; the runner is then deleted. A reclaimed run ends `cancelled`, which is not a pass: merge automation (`gh pr checks`, branch protection, scripts) should require `conclusion == success`. A refusal (403, 404 or 409) is final for that VM; a rate-limit answer is retried. kiln never re-runs the workflow. GitLab and Gitea are not affected. Set `false` to leave such runs for GitHub to time out. Config file only (no dashboard toggle). |

### Network

| Field | Type | Default | Valid values | Applies | What it does |
|---|---|---|---|---|---|
| `egress` | string | `"open"` | `"open"`, `"filtered"` | live (new VMs) | Job network. `open`: full outbound via the host's NAT (LAN and tailnet included). `filtered`: each VM in a rootless network namespace with an nftables allow-list (internet, DNS, Docker mirror, kiln's Actions cache listener on port 5001 (it proxies to GitHub unless the cache is on for that VM), and for a forge with `network: internal` that forge's own `ip:port` only, which requires the forge `url` to be an IPv4 address such as `http://192.168.1.20:8080` (a DNS name is refused for filtered VMs, because a name can be pointed at any private host); loopback, host-own, link-local, slirp's `10.0.2.0/24` and port 25 are refused, and opening an address opens every site behind it, such as a reverse proxy's vhosts). The probe checks each configured forge's origin (GitHub: `api.github.com`) and, with no public forge, `https://github.com/`. Linux only: refused on macOS. Switching to `filtered` triggers a probe at once; while it fails no jobs launch (never a fallback to open), and kiln retries it after 5 s, doubling up to every 2 minutes. While name resolution is down (at boot) no namespace is started at all and it is retried every 5 s, so the probe passes a few seconds after the network is up, and the dashboard reads "starting: waiting for the network" rather than a failure for the first 3 minutes. Idle VMs booted under the old mode are recycled. See [architecture.md](architecture.md#egress). |

### Debugging

| Field | Type | Default | Valid values | Applies | What it does |
|---|---|---|---|---|---|
| `debug_hold_mins` | integer | `0` | `0` to `120` | live (new VMs) | Keep a job VM whose job failed alive for SSH this long. `0` is off. Needs at least one key in `debug_ssh_keys`. A held VM keeps its VM slot; see [Debug holds and the queue](#debug-holds-and-the-queue). |
| `debug_ssh_keys` | string array | `[]` | single-line public keys starting `ssh-`, `ecdsa-` or `sk-` | live (new VMs) | Keys allowed into a held VM (login as `runner`, key-only). Changing keys, or turning the hold on or off, recycles idle VMs that booted with the old values. |

#### Debug holds and the queue

A held VM keeps its memory and one of the `max_vms` slots, so holds compete with queued jobs. kiln keeps that cost bounded:

- **Only failures are held.** A job whose result is `Failed` (or `Abandoned`, the runner losing the job) is held. A cancelled job never is: usually it is `concurrency: cancel-in-progress` on a branch someone is pushing to, and there is nothing to inspect. Succeeded, skipped, and jobs kiln itself stopped (job timeout, kill) are not held either, nor a VM that never ran a job. A job that hits its workflow `timeout-minutes` is cancelled by GitHub and is therefore not held.
- **Never the last slot.** At most `max_vms - 1` VMs are held at once, so one slot always stays free for the queue. With `max_vms: 1` nothing is held. A failure that finds no room is released at once, with the note "not held: holds never take the last free VM slot".
- **Early release when jobs wait.** When a job is queued and every slot is taken, with at least one held, kiln releases the hold that would expire first (one per poll). Its VM's note says "hold released early: a queued job needed the slot", and the journal logs it. Until the slot frees, the Overview shows "N of M slots held for debugging — jobs are waiting" (`poll.blocked_kind` `held`) with **Release oldest**.

In practice a hold lasts `debug_hold_mins` only while the box has spare slots; under load, SSH in quickly.

### Updates

| Field | Type | Default | Valid values | Applies | What it does |
|---|---|---|---|---|---|
| `auto_update` | bool | `false` | | live | Install a newer signed release by itself, once no job runs, no demand VM waits for one, no VM is held for debugging and no bake runs (looked at every minute after a successful check). Idle warm VMs do not hold it back; the drain reaps them. A version that was rolled back is never installed by itself again, only a newer one. See [Updates](#updates). |
| `update_repo` | string | `"Bunty9/kiln"` | `owner/name` | live (next check) | Repository whose GitHub releases kiln checks and installs. Only releases signed with kiln's release key are installed, whatever the repo. |

### Privacy

| Field | Type | Default | Valid values | Applies | What it does |
|---|---|---|---|---|---|
| `usage_stats` | bool or null | `null` | | live (sending at the next hourly check) | Send an anonymous usage report about once a day. `null` means not chosen yet: it sends nothing, and the dashboard asks (Setup page, or an Overview banner) while either switch is `null`. |
| `crash_reports` | bool or null | `null` | | live | Record kiln's panics (no panic message) and send them hourly. `null` means not chosen yet: nothing is recorded or sent, and the dashboard asks. Turning it off deletes waiting crash files at once. |

What each report contains, and what it never contains, is in [SECURITY.md › Telemetry](../SECURITY.md#telemetry); Settings › Privacy shows the usage report as this box would send it now, and an example crash report. `DO_NOT_TRACK=1` or `KILN_TELEMETRY=0` turns both off whatever is set here.

### Warm pool

| Field | Type | Default | Valid values | Applies | What it does |
|---|---|---|---|---|---|
| `warm` | object | `{}` | `{"owner/name": 0..4}`; entries for repos kiln does not serve are ignored | live | Pre-booted idle VMs of the default size kept ready per repo. They hold RAM and a `max_vms` slot while idle. |
| `warm_recycle_mins` | integer | `30` | `5` to `1440` | live | Idle warm VMs older than this are deregistered and replaced so they never go stale. |

## Install as an app

The dashboard is an installable web app: its own window, a dock or home-screen icon, and shortcuts to Jobs, Repos and Settings. Browsers allow this only over HTTPS (or on `localhost`), so:

1. Turn on **Serve over HTTPS** in Settings › Network (it runs `tailscale serve`). The dashboard is then at `https://<box>.<tailnet>.ts.net:8443`, still tailnet-only. The tailnet must have HTTPS certificates enabled ([admin console › DNS](https://login.tailscale.com/admin/dns) › HTTPS Certificates): without them `tailscale serve` waits forever, so kiln checks first and refuses with that message, and `kiln doctor` shows `tailscale HTTPS: unavailable on this tailnet`. Every tailscale CLI call kiln makes is bounded (15 s for `serve`, 20 s otherwise) and killed with its whole process group when it overruns, so turning serve on answers within 35 s at worst (the ≤20 s `tailscale status` preflight plus the ≤15 s `serve`).
2. Open that URL. In Chrome or Edge click **Install app** at the top right (or the install icon in the address bar). On iOS use Share › Add to Home Screen; on Android, the menu's Install app.

No dashboard key is needed over HTTPS: `tailscale serve` proxies to kiln's unix socket `<data>/serve.sock` and tells kiln who you are (`Tailscale-User-Login`), and the same `allowed_users` rule applies as over plain HTTP. A browser on the CI box itself still needs the key; a tagged node is refused unless `tagged-devices` is in `allowed_users`. Never point a raw TCP forward (`--tcp`, `--tls-terminated-tcp`) or Funnel at the socket: kiln then stops trusting it and asks for the key (see SECURITY.md). Funnel (serving to the public internet) is refused. If you turned Serve on with kiln 0.2.1 or older, turn it off and on again once: the old setting proxies to `127.0.0.1:7878`, where every request looks local and needs the key. The macOS App Store build of Tailscale is sandboxed and may not be able to reach the socket; the standalone `tailscaled` can.

Over plain `http://<box>:7878` nothing is installed and Settings › Notifications says so. The app talks to the same server as the tab; the API is never cached. If kiln is unreachable, the app shows the last loaded dashboard (or a short "kiln is unreachable" page) and retries on its own. A new kiln release installs a new service worker on the next load.

## Updates

kiln can update itself from GitHub releases (Settings › Updates, or `POST /api/update/apply`). It checks `update_repo`'s latest release 60 seconds after starting, every 6 hours and on demand (**Check now**). Drafts and pre-releases are never offered, and only a version newer than the running one (`X.Y.Z`) is.

**Applying an update:**

1. **Download** the tarball for this build: `kiln-X.Y.Z-x86_64-linux.tar.gz` for the glibc build, `kiln-X.Y.Z-x86_64-linux-musl.tar.gz` for the static musl build, the same with `aarch64` in place of `x86_64` on arm64 Linux, `kiln-X.Y.Z-aarch64-macos.tar.gz` on Apple Silicon (Settings › Updates shows which one runs), with its `.sha256` and `.sig`.
2. **Verify** the Ed25519 signature against the release key built into the running kiln, then the SHA-256. Anything unsigned, signed with another key or corrupted is refused before it is unpacked. Only the `kiln` binary is extracted, and it must report the release's version.
3. **Drain:** kiln launches no new VMs (warm ones included), reaps idle ones, and waits for running jobs to finish, at most the job timeout plus 2 minutes; whatever still runs then is stopped as on a normal shutdown. A running bake is always waited for (it has its own 30-minute cap), and no bake can start while kiln drains. VMs held for debugging (`debug_hold_mins`) keep `auto_update` from starting, but not a manual update: its drain waits for them like for running jobs, up to the same deadline. Queued jobs wait. **Cancel** (Settings › Updates or the Overview banner, `POST /api/update/cancel`) stops a drain and resumes launching.
4. **Restart:** the executable is replaced atomically (the old one is kept as `<exe>.prev`, for example `~/.local/bin/kiln.prev`) and kiln re-executes itself in place with the same arguments. Under systemd the PID stays the same, so the unit sees no restart. Open dashboards reload themselves, including an installed app showing a page it kept from the old version.

kiln must be able to write the directory its binary lives in (`~/.local/bin` in the standard install). If it cannot, the update fails before draining.

**Installed with Nix:** a kiln running from `/nix/store` never checks for or installs releases, and ignores `auto_update`. Settings › Updates says so, `GET /api/update` reports `"managed": true`, and `POST /api/update/check` and `/apply` return 409. Update it by rebuilding ([docs/nix.md](nix.md)).

**Rollback:** if the new version fails to start twice (systemd's `Restart=on-failure` restarts it), the next start puts `<exe>.prev` back, runs it, and shows why on the dashboard. A start counts from the moment `kiln serve` runs, before it reads `config.json`, so a version that dies early is rolled back too; `kiln bake`, `kiln doctor` and `kiln --version` never count. A start is confirmed after 60 seconds of serving, so restarting kiln twice by hand within 60 seconds of an update also counts as two failed starts and rolls it back. The rolled-back version is recorded in `<data>/update/skip`: `auto_update` never retries it, only a newer release; **Update** in Settings › Updates installs it anyway and clears the record. To roll back by hand, stop kiln and `mv ~/.local/bin/kiln.prev ~/.local/bin/kiln`.

**Access to the release repo:** with a token, kiln reads releases with it. In GitHub App mode it uses the installation token if the App is installed on `update_repo`, and otherwise reads it unauthenticated (never with another installation's token), so a public repo works and a private one needs the App installed on it. A check that cannot see the repo says so in Settings › Updates.

**Trust:** the signing key lives only in the release workflow's secrets; the public half is compiled into kiln. Changing `update_repo` cannot make kiln install a build not signed with that key: another repo can offer only genuine signed releases, and only ones newer than the running version (never a downgrade). If the key is ever rotated, kilns built with the old key refuse the new releases: install that one release by hand (see the README), after which updates resume.

## Restarting kiln

**Which settings need a restart:** only `listen`, which is bound once at startup. Every other field is read where it is used, so a dashboard save applies it within seconds (some only to VMs started afterwards, or at the next bake, as the tables say). Hand edits to `config.json` are read only at startup, so they all need a restart.

**Restart when idle** (Overview banner after saving `listen`, or `POST /api/restart`) restarts without killing jobs. It drains exactly like an update: no new VMs start (warm ones included), idle VMs are reaped, and kiln waits for running VMs to finish, at most the job timeout plus 2 minutes, and for a running bake. VMs held for debugging are not waited for, as on SIGTERM: the restart ends the hold. Then it shuts down as usual and re-executes the same binary in place (if you installed a new binary over it by hand, that one), so under systemd the PID stays and the unit sees no restart. The Overview shows "Restart pending · waiting for N VMs to finish" meanwhile, the journal logs the drain every 30 s, and `/api/state` carries it as `restart: {needed, state: "draining" | "restarting", progress, running}`. **Cancel restart** (`POST /api/restart/cancel`) resumes launching. Only one drain runs at a time: a restart is refused (409, with what is running: "an update is draining", "kiln is stopping", ...) while an update or an update check runs, and an update is refused while a restart drains. A restart is also refused when the saved `listen` cannot be bound (see `listen` above), so it never leaves kiln unreachable. A restart request confirms a just-applied update (it reached the new version), so it never counts as a failed boot toward the rollback. The audit log notes each restart as "when idle: N running" or "now: killed N running VMs".

**Restart now** (`POST /api/restart?now=true`, also offered during a restart's drain) does not wait: running jobs are killed and fail on GitHub with "The runner has received a shutdown signal". The dashboard asks for confirmation and says how many VMs that kills. A running bake is still waited for.

**`systemctl --user restart kiln` / `stop`:** on the first SIGTERM (or Ctrl-C) kiln stops launching at once, reaps idle VMs, and waits up to `stop_grace_secs` (default 25) for running jobs to finish; VMs held for debugging are not waited for. The journal logs "stopping: waiting for N running VMs (at most S s more)" every 5 s and the dashboard keeps serving with a "kiln is stopping" banner. Then, or on a second SIGTERM/SIGINT, kiln kills what still runs and cleans up as before (runners deregistered, disks deleted). `systemctl` itself never sends a second SIGTERM; to end the wait from a shell, send one to kiln only: `systemctl --user kill --kill-whom=main kiln` (plain `systemctl kill` signals the whole cgroup, QEMU included). In a foreground `kiln serve`, press Ctrl-C again: job VMs run in their own process group, so the first Ctrl-C reaches kiln only and they get the grace too. The shipped unit sets `TimeoutStopSec=600`, so `stop_grace_secs` goes up to 570. An update does not touch the installed unit: under systemd kiln reads the unit's `TimeoutStopSec` at startup and, if it is too short for `stop_grace_secs` plus 25 s of cleanup (an older unit says 30), shortens the grace to fit and logs a warning; `kiln doctor` flags it as "kiln.service TimeoutStopSec=30s is shorter than stop_grace_secs ...". Reinstall the unit (`install -Dm644 deploy/kiln.service ~/.config/systemd/user/kiln.service && systemctl --user daemon-reload`) to get the longer timeout.

## After a reboot

kiln needs no action after the machine reboots, as long as the service is enabled and lingering is on (`loginctl enable-linger $USER`). A systemd *user* unit cannot be ordered after `network-online.target` (a system unit), so kiln normally starts a second or two after the user manager, before DHCP, Wi-Fi or tailscaled are done. The shipped unit's `ExecStartPre` waits up to 30 s for a default route; kiln copes with the rest itself:

| What | At boot, before the network is up | Then |
|---|---|---|
| Dashboard | serves at once | |
| GitHub App discovery | retried after 5 s, 10 s, 20 s, 40 s, then every minute | the repos appear within seconds of the network |
| Update check | retried after 5 minutes, then 10, 20... up to the usual 6 hours | |
| Docker mirror | not started while `registry-1.docker.io` does not resolve (the registry would crash); checked every 5 s | starts, and is "running" only once it answers |
| Filtered egress probe | not run while the names it checks do not resolve; every 5 s | runs a few seconds after the network is up |
| Auto-rebake | not started while waiting for the network; after a failure retried after 5 minutes, doubling | |
| Leftover runners | the runners of VMs the reboot lost are deleted by id, then every repo is swept; both retried (5 s doubling to 5 minutes) until they worked, and the sweep waits for an App's repo list | |
| Dashboard address | if `listen` is a tailnet address that tailscaled has not assigned yet, kiln serves on loopback and takes the address as soon as it can bind it | |
| `tailscale serve` | requests through the serve socket need the dashboard key until `tailscale serve status` is readable (rechecked every 5 s) | tailnet identities are trusted again |

**"starting:"** For 3 minutes after `kiln serve` starts (5 minutes after boot for a bare `kiln doctor`) a check that is only waiting for the network, tailscaled, the mirror or the egress probe passes with a detail like `starting: waiting for the network (...)`, and raises no alert or notification. After that the same check fails with its real error: a network that never comes back shows up as red checks, an "egress filtering unavailable" banner and, after a minute, a `health.raised` notification. Anything still failing after the grace period is a real problem; start with `journalctl --user -u kiln -b`.

**Leftovers of the previous run:** every VM record that was still active is marked `lost` (and the dashboard and notifications say so). The disks, overlays, JIT secrets (SMBIOS files) and rootlesskit state of *every* VM, and `<data>/rk` and `<data>/egress-check`, are deleted at the start, whatever state the record ended in; logs and records stay.

**Checking it:** `kiln doctor` and Settings › Diagnostics after a reboot should be green within a minute or two. If one of these stays red:

| Check | Likely cause |
|---|---|
| `app discovery` / `github app` / `repo ...` | DNS or routing: `getent hosts api.github.com`; check `resolvectl status` |
| `docker mirror: ... does not resolve yet` | the same; or `port 5000 in use` by another program |
| `filtered egress: waiting for the network` | the same; `step: internet unreachable` means the namespace itself cannot reach GitHub (check `slirp4netns`, the firewall) |
| `tailscale up: BackendState ...` | tailscaled is not running or not logged in (`sudo systemctl status tailscaled`) |
| `kiln.service` | an old unit: reinstall `deploy/kiln.service` (`install -Dm644 deploy/kiln.service ~/.config/systemd/user/kiln.service && systemctl --user daemon-reload`) to get the network wait and the 600 s stop timeout; kiln works without it |

## Environment variables

| Variable | Meaning |
|---|---|
| `KILN_DATA` | Data directory. Default `$HOME/.local/share/kiln`. |
| `KILN_GITHUB_TOKEN` | GitHub token, highest precedence. |
| `KILN_FORGE_<ID>_TOKEN` | Token of a GitLab or Gitea forge with `credential: "env"` (id upper-cased, `-` as `_`). Used only when set in the environment; the dashboard cannot set it, and it is never saved to disk. |
| `GITHUB_TOKEN` | GitHub token, used when `KILN_GITHUB_TOKEN` is unset. |
| `HOME` | Used to find the default data directory. |
| `DO_NOT_TRACK` | `1`, `true` or `yes`: no usage or crash reports, whatever `usage_stats` and `crash_reports` say. |
| `KILN_TELEMETRY` | `0`, `false`, `no` or `off`: same as `DO_NOT_TRACK=1`. |
| `KILN_TELEMETRY_URL` | An `https://` address to send reports to instead of the built-in one (for testing a receiver). Set to anything else, nothing is sent. |

kiln logs through `tracing` to stderr (the systemd journal for the user unit). To set a token for the unit, add `Environment=KILN_GITHUB_TOKEN=...` to the service, or save it from the dashboard instead.

## GitHub App

A GitHub App is the recommended way to authenticate. kiln holds only the App's private key; the tokens it uses are minted per installation, expire after an hour, and carry exactly *Administration: write*, *Actions: write*, *Contents: read* and *Metadata: read*. The App cannot push code (so the hello PR is off in App mode), but *Administration: write* lets it change branch protection and repository settings on every repo it is installed on. Treat `app.pem` like an admin credential.

**Create it from the dashboard:** Settings › Forges › Create GitHub App (enter an organization to create it there, or leave it empty for your account). GitHub shows the App with its permissions preset; confirm, and GitHub sends you back to the dashboard, which saves the App and shows an **Install the App on your repos** button. No webhook is configured: kiln keeps polling. The setup link is valid for an hour and survives a kiln restart; if finishing it fails on a network error, try again with the same link. If GitHub says the code expired or was already used but the App exists on github.com, open it there, generate a private key, and use **Use an existing App**.

**Or use an existing App:** Settings › Forges › Use an existing App, with its App ID and a private key (`.pem`, PKCS#1 as GitHub issues it, or PKCS#8). kiln checks the pair against GitHub before saving.

**Which repos:** in App mode the repos kiln serves are exactly the repos the App is installed on. Install or uninstall it on github.com to change the list; the `repos` setting is only used with a token. kiln refreshes the list every 5 minutes, or every 30 seconds while the App serves no repo or has never been discovered successfully, so a new installation shows up quickly. **Refresh** in Settings › Forges (`POST /api/app/refresh`) runs it at once. If a refresh fails, kiln keeps the last list and shows the error. Per-repo settings (`warm`, `cache_branches`, `repo_cache_gb`) stay keyed by `owner/name`; entries for repos the App is not installed on are kept and ignored.

**Which accounts:** installations on the App owner's account and on the accounts listed in `app_accounts` are served; nothing else. The owner is read from GitHub at every refresh and matched by its numeric account id, so renaming the account is safe. Installations on any other account (possible if the App is public) are ignored and listed as "Skipped" on the dashboard's GitHub App card. To serve one, add its user or org login to `app_accounts` (string array, default `[]`, GitHub logins: letters, digits and single hyphens, at most 39 characters; there is no dashboard field: edit `config.json` and restart kiln), then Refresh. `app_accounts` entries are matched by login, case-insensitively: if such an account is renamed, update the list.

**Files:** `<data>/app.pem` and `<data>/app.json` (`{id, slug, html_url, owner}`, `owner` being the owner's login for display), both mode 0600 and written atomically. `<data>/app_states.json` (mode 0600) holds setup links in progress for up to an hour. kiln uses App mode when `app.json` and `app.pem` load at startup; if the key is unusable it logs the error and falls back to the token. **Remove App** in Settings deletes both files and returns to token auth (the App stays on GitHub until you delete it there).

## GitHub token

**Precedence at startup:** `KILN_GITHUB_TOKEN`, then `GITHUB_TOKEN`, then `<data>/token`, then the output of `gh auth token`. The dashboard shows which source is in use.

**Saving from the dashboard** validates the token first: it must authenticate, and the runners API of every configured repo is probed, so a missing *Administration* permission shows immediately (Diagnostics checks the others). The token is then written to `<data>/token` with mode `0600` and used from then on. After a dashboard save, only the file counts for in-process reloads, so a stale environment variable cannot take over again. On the next restart the environment variable wins again if it is set, so unset it if you want the saved token to stay in charge.

**Reloading:** if there is no token, or a poll fails with a 401, kiln re-reads the sources at most once a minute. This picks up a token that appeared (an unlocked keyring, a fixed environment) or was rotated. On hosts where `gh` keeps its token in a keyring that stays locked after a headless reboot, save the token from the dashboard instead.

**Required permissions:**

- Classic PAT: the `repo` scope (plus `workflow` for the hello PR).
- Fine-grained token, on each repo: *Administration: write* (register and delete runners), *Actions: read and write* (list and rerun or cancel runs, dispatch workflows, read jobs), *Contents: read* (check that a cache-saving push is really on its branch; without it caches never save). *Contents: write* and *Workflows: write* are needed only for the optional hello PR. *Metadata: read* is implicit.

`kiln doctor` (and Settings › Diagnostics) probes each repo once per permission and names the one that is missing, for example "token lacks Contents: read". Reads can work while GitHub refuses to register runners, so it also exercises the write path: it mints a runner registration token (`POST …/actions/runners/registration-token`; harmless, it expires in an hour and nothing uses it) and reports "runner registration works" or "runner registration failing: HTTP 500". The result is cached for 10 minutes per repo, since the dashboard runs the checks periodically. When GitHub reports an expiry for the token (fine-grained tokens, and classic ones created with one), the dashboard shows it under Settings › Forges and warns from 14 days before.

The token stays on the host. A job VM only ever receives a single-use JIT runner configuration.

## Forges

`repos` and the GitHub token above are kiln's GitHub setup. Other forges live in the `forges` list, one entry each:

```json
{ "repos": ["acme/demo"],
  "forges": [
    { "id": "github", "kind": "github" },
    { "id": "gitlab", "kind": "gitlab", "url": "https://gitlab.example.com",
      "credential": "file", "network": "public", "repos": ["acme/platform/api"] },
    { "id": "gitea", "kind": "gitea", "url": "https://gitea.example.com",
      "credential": "file", "network": "public", "repos": ["acme/demo"] } ] }
```

- `id`: `[a-z][a-z0-9-]{0,23}`, unique, and part of cache file names, so it cannot change. `github` is reserved for the GitHub entry (which has no `url` or `repos`: GitHub repos stay in the top-level `repos`).
- `url`: the address of the site, ASCII, no credentials, https (http only with `network: "internal"`). The dashboard rewrites a pasted address into canonical form (lowercase host, no default port, no trailing slash).
- `credential`: `file` (the default, `<data>/forges/<id>.token`, mode 0600) or `env` (`KILN_FORGE_<ID>_TOKEN`, id upper-cased with `-` as `_`). The dashboard writes the file; it cannot set an `env` token.
- `network`: `public` (default) or `internal`. `internal` allows http and addresses on your LAN or tailnet, and opens each job VM's network to that address and port: a reverse proxy there exposes every site behind it. Loopback, this machine's own addresses and link-local addresses are refused whatever the mode, so bind the forge to a non-loopback address.
- `repos`: the projects kiln serves on that forge, as paths (`group/subgroup/project` on GitLab, `owner/repo` on Gitea). Elsewhere in the config (`warm`, `cache_branches`, `notify_rules[].repo`) such a repo is written `<id>:<path>`; GitHub repos stay bare `owner/name`.

A settings save cannot add or remove a forge, or change an existing forge's address, kind, token source or network, because its saved token would go to the new address. Add a forge on Settings › Forges (`POST /api/forges`); to change its address, remove it and add it again. Removing a forge deletes its token file and its cache disks, so an id that is reused inherits nothing from the old server. Only `repos` can change in place. Two entries for one server (same kind and canonical address) are refused.

**Rolling back.** A kiln release that has the `extra` catch-all keeps `forges` it does not understand when it saves settings, so a downgrade still starts and the entry comes back on the next upgrade. Remove `notify_rules` that name a `<id>:<path>` repo before downgrading: an older kiln refuses them. Releases before that one drop `forges` on a settings save.

### Scripting the API

Every `/api/` call needs the dashboard key, in the `x-kiln-key` header, from a process on the kiln host. Over the unix socket:

```sh
curl --unix-socket <data>/serve.sock -H "x-kiln-key: $(cat <data>/dashboard.key)" http://localhost/api/state
```

or over TCP: `curl -H "x-kiln-key: $(cat <data>/dashboard.key)" http://127.0.0.1:<port>/api/state`. Writes (`POST`, `DELETE`) also need `x-kiln: 1`. The socket is not keyless on purpose: job VMs' QEMU runs as the same user, so a socket anyone on the host could use would be open to a guest that escapes.

### From the dashboard

Settings › Forges › **Add a forge** takes the kind (GitLab or Gitea), an address, a name, the network and an optional first project. The same form is the first setup step when GitLab or Gitea is chosen. Then the forge's card takes its token and projects:

- `POST /api/forges` adds the forge with no token. `POST /api/forges/{id}/token` tries the token against the forge and saves it only if it works, with the scopes kiln needs. The token is never returned or logged; the audit log says which forge got a new token. `POST /api/forges/{id}/repos` replaces the project list (paths, `<id>:<path>`, or a project URL on that forge). `DELETE /api/forges/{id}` removes the forge and its token file, and is refused while it has running VMs. `POST /api/forges/{id}/check` is the card's **Test**. All of them need the `x-kiln` header like every write, and are audited.

### GitLab

kiln serves GitLab projects on gitlab.com and self-managed GitLab. It refuses a server older than 16.0 and recommends 17 or newer; the whole path (plain, `image:`, `services:`, tag, fork merge request, child and downstream pipeline, cancel, runner cleanup) was tested end to end against GitLab CE 19.4.1 with the pinned GitLab Runner 19.4.1 in the VM image. gitlab.com itself (its tier limits and rate limits) is untested.

**Setup**

1. Create a **bot account** (a user dedicated to kiln) and add it as **Maintainer** to only the projects kiln serves; Maintainer is what creating a project runner needs.
2. Create a personal access token for it with exactly:

   | Scope | Why |
   |---|---|
   | `create_runner` | make a one-job runner for each VM |
   | `manage_runner` | pause it and delete it |
   | `read_api` | queued jobs, pipelines, job logs, merge request and branch lookups, job results |

   Give it an expiry; the dashboard warns 14 days before. Project and group access tokens work too where your GitLab tier offers them. Save it under Settings › Forges (or write it to `<data>/forges/<id>.token`).
3. Add the forge (`kind: "gitlab"`, see [Forges](#forges)) and its projects, press **Test**, and tag a job.

**Rerun, Cancel and Run pipeline** (Repos page) need the wider `api` scope, which kiln does not recommend. kiln reads the token's scopes (`GET /personal_access_tokens/self`, every 10 minutes and whenever a token is saved) and shows those three controls only when the token has `api`; the server refuses them otherwise ("needs the api scope"). With only the three runner scopes, rerun and cancel pipelines in GitLab itself. Cancelling from the dashboard still stops the pipeline's VMs first, even when GitLab then refuses the cancel for lack of `api`; GitLab's own pipeline stays running until cancelled there.

**What the token can do.** With `read_api`, a token whose user is Maintainer or Owner on a project can read that project's CI/CD variables with their values, masked and protected ones included (`GET /projects/:id/variables`); GitHub's API never returns secret values. Group and instance variables are not readable by a project member. That is why the bot must be a dedicated account in only the served projects, with an expiring token. The token never enters a job VM, QEMU's environment or an error message. A job VM gets only a runner credential for one project, which kiln pauses before the job's code runs and deletes when the VM ends. A two-token split (a Maintainer with `create_runner` and `manage_runner` but no `read_api`, and a Reporter with `read_api`) would stop either token reading variables; kiln takes one token today, and the dashboard does not offer the split. Variables marked `hidden` (GitLab 17.x and newer) are not returned by the API. See [SECURITY.md](../SECURITY.md#gitlab).

**Setup check** (`kiln doctor`, Settings › Diagnostics, and the card's **Test**, which creates nothing): the GitLab version, who the token belongs to, its scopes and expiry, and its role on each project. Saving a token refuses one that is rejected or lacks a scope, naming it ("the token lacks `create_runner`"). A role below Maintainer is shown on the project's row. When creating a runner still gets **403**, GitLab does not say why; there are three causes: the role is below Maintainer; the instance setting `valid_runner_registrars` (Admin › Settings › CI/CD › Runner registration) lacks `project`; or runner registration is switched off for the project or its group (a toggle with no API, so kiln cannot check it).

**Using it.** Give a job `tags: [kiln]` in `.gitlab-ci.yml`:

```yaml
build:
  tags: [kiln]
  script:
    - make test
```

- **Tags.** `kiln` is the default size (`vm_cpus`); `kiln-2cpu`, `kiln-4cpu`, `kiln-8cpu` and `kiln-16cpu` pick a size. A job may carry `kiln` together with its own size only if that size is the default. A job with no tag, another tag, an unknown size or two different sizes is left to your other runners. `label` renames `kiln`. On an arm64 host (Apple Silicon or aarch64 Linux) the tags are `kiln-arm64` and `kiln-arm64-<N>cpu`, so x64 jobs never land there; GitLab on arm64 has not been tested.
- **What runs.** A job without `image:` runs directly in the VM as the `runner` user. With `image:` and `services:` the job and its services run in Docker inside the VM (a service gets its own network alias; services run privileged, since the VM is the isolation boundary). Artifacts upload as usual. `docker:dind` as a service is untested.
- **Which jobs run** is decided from GitLab's API, never from a `CI_*` variable (see [SECURITY.md](../SECURITY.md#gitlab)). Merge request pipelines from forks, multi-project downstream pipelines (source `pipeline`) and any job kiln cannot classify are refused. Child pipelines (`parent_pipeline`) run only if their ref passes the usual rules (a branch of the project, or a same-project merge request) and never save the cache. Tag pipelines and merge-train pipelines run without the cache. A pending job that kiln would refuse gets no VM of its own: it stays `pending` in GitLab until a VM for another job takes and refuses it, or someone cancels it.
- **Cache.** The repo cache disk works as on GitHub. It is saved only after a `push` pipeline on the default branch or a protected branch in `cache_branches`, whose job the API reports as `success` on this VM's own runner, with exactly one job started and a recorded `ok` verdict for it.
- **Runner cleanup.** The runner of every VM is deleted when the VM ends. At startup, and about hourly for GitLab and Gitea, kiln also deletes this install's runners that no VM can own (never by their status).
- **Forks you did not intend.** GitLab can run a fork's pipeline in your project when someone clicks Run pipeline and the project allows it (*Run pipelines in the parent project for merge requests from forks*, `ci_allow_fork_pipelines_to_run_in_parent_project`): that exposes the project's unprotected CI/CD variables to the fork's code on any runner. kiln refuses the job but cannot prevent the exposure. Leave that setting off.
- **Network.** `network: public` (the default) is for gitlab.com or a GitLab with a public address. For a GitLab on your LAN or tailnet use `network: internal`; with `egress: "filtered"` the forge `url` must then be an IPv4 literal (for example `http://100.64.0.7:8929`), because a DNS name is never resolved for the one extra accept rule kiln adds for that `ip:port`. Every site behind a shared reverse proxy on that address becomes reachable from job VMs. Loopback, this machine's own addresses, link-local addresses, slirp's `10.0.2.0/24` and port 25 are refused. See [Forges](#forges) and [Egress](architecture.md#egress).
- **Notifications.** `notify_rules[].repo` is `<forge-id>:<group/project>` (for example `gl:acme/demo`) or `*`; `workflow` is `pipeline` or `*`, since GitLab has no workflow file; `outcome` and `to` are as for GitHub. See [Workflow rules](#workflow-rules) and [The generic payload](#the-generic-payload).

### Gitea

kiln needs Gitea **1.25 or newer** (the jobs listing it reads the queue from does not exist before); it was tested end to end on 28.1 with gitea-runner 5.0.0. 1.26.3 or newer is recommended: before it, approving one fork pull request once trusts that user's later ones, and the Test warns. Rerun and retiring a runner safely need 1.26, Cancel and approving a run need 28; the dashboard hides a button the server cannot do. Versions are compared as numbers: Gitea 28 is newer than 1.26.

Create a **service account** (a user dedicated to kiln) and give it the **Owner** role on every repo kiln serves: it owns the repo (a personal namespace, or an organisation it belongs to as a member of the **Owners** team). Gitea hands the runner registration token to an Owner only, and a collaborator with Admin permission gets 403. Then create an access token for it (Settings › Applications) with exactly:

| Scope | Why |
|---|---|
| `write:repository` | the runner registration token, the queue and runs, runner delete, rerun, cancel and dispatch (`write` includes `read`) |
| `read:user` | `GET /user`, to show who the token is |

Save it under Settings › Forges (or write it to `<data>/forges/<id>.token`). Gitea tokens do not expire unless you remove them, and cannot be read back, so the Test finds a missing scope by trying each call.

**What the account can do.** An Owner can push to the repo, change its settings and, in the worst case, delete it; the registration token it gets is reusable and registers more runners. That is broader than a GitHub App. Use a dedicated account that owns only the repos kiln serves (a personal namespace holding just those, or a small organisation), and use its token for nothing else. kiln keeps the registration token in memory and never gives it to a job VM, which gets only a runner credential for one job, deleted when the job ends.

**Setup check** (`kiln doctor`, Settings › Diagnostics, and the card's **Test**, which creates no runner): the server version, who the token is, and for each repo whether the account can see it, read its jobs and get the registration token. Saving a token refuses one that is rejected or lacks a scope ("the token lacks `write:repository`"). A **403** on the registration token without a scope message means the account is not the repo's owner or in its organisation's Owners team; the repo's row says so with the account's own role. A Gitea older than 1.25 is refused.

**Using it.** Ask for kiln in `.gitea/workflows/ci.yml` (or `.github/workflows`):

```yaml
name: CI
on: [push]
jobs:
  test:
    runs-on: [kiln]
    steps:
      - run: echo hello from kiln
```

`kiln-4cpu` and the other size labels work like GitHub's; jobs that do not ask for kiln are left to your other runners. Fork pull requests, `pull_request_target` from a fork and every `workflow_run` are never run by kiln (see [SECURITY.md](../SECURITY.md#fork-pull-requests)).

**Caching on Gitea.** The repo cache disk (Docker layers, `~/.cargo`, `~/.npm`, ...) works as on GitHub, but Gitea's `actions/cache` does **not** persist between jobs: the runner's cache server and its work directory live on the VM's disk, not on the cache disk (a cold run must be able to unmount the cache disk), so each job starts with an empty `actions/cache`. Rely on the cache disk for package and toolchain caches instead.

## Notifications

kiln can send alerts to up to 20 destinations (Settings › Notifications). They are stored in `<data>/notify.json` (mode 0600, written atomically). If that file cannot be read, notifications are off, the Overview says so, and kiln never rewrites the file.

**Kinds:** `generic` (signed JSON, below), `slack` (incoming webhook), `discord` (webhook) and `ntfy` (optional access token). The URL and the ntfy token are write-only: the API never returns them. A generic destination's signing secret is returned once, when it is made (on create, on **Rotate secret**, or when an edit changes the kind to generic or the URL to another origin), and never again. All three are kept out of logs, the audit log and job VMs. Changing a destination's URL to a different host (or scheme or port) drops its stored ntfy token unless the same edit supplies a new one, and gives a generic destination a new signing secret, so a credential never follows the URL to a new party.

**URL rules:** https only, no `user:password`, at most 2048 characters. Slack must be on `hooks.slack.com`; Discord on `discord.com` or `discordapp.com` under `/api/webhooks/`. Only public addresses are allowed. CGNAT `100.64.0.0/10` and IPv6 unique-local `fc00::/7` are refused unless the destination is marked "on my tailnet", which then allows only `100.64.0.0/10` and `fd7a:115c:a1e0::/48`, for a receiver on your tailnet such as `https://100.64.0.7/hook`. LAN, loopback, link-local, IPv6 site-local (`fec0::/10`), cloud metadata (`169.254.0.0/16`), documentation (including `2001:db8::/32` and `3fff::/20`), multicast and reserved ranges are always refused. Stored URLs are checked against these rules again on every send, so a hand-edited `notify.json` cannot get past them. IPv6 mapped, compatible, NAT64 (`64:ff9b::/96`) and 6to4 addresses are judged by the IPv4 address inside them; the other translation prefixes (local-use NAT64 `64:ff9b:1::/48`, SIIT `::ffff:0:0:0/96`, Teredo `2001::/32`) and discard `100::/64` are always refused.

**Events** (each destination picks job, health and security alerts):

| Type | When |
|---|---|
| `job.failed` | A job failed, was cancelled, was killed after it started, timed out, or was lost when kiln restarted. Once per VM. A failed GitHub or Gitea job adds `failure_step` and `failure_lines` (up to 3 error lines, each cut to 100 characters) to the `job` object and the step and lines to chat messages. Runner-registration failures are not jobs and are never sent, and neither are jobs the verdict gate refuses on purpose (a fork pull request, a `workflow_run`, a GitLab multi-project `pipeline`, a job from another project, a job kiln cannot classify): kiln working as designed is not a failure, and no event is sent for it. The dashboard shows such a job as `refused` with the reason, and Overview keeps its banner for refused forks. |
| `job.refused` | The verdict gate refused a job because kiln or the forge failed closed, not by policy: the verdict timed out, the forge API errored during the verdict (including a job that is not the VM's runner's), the runner could not be paused, the runner held a job other than the one it started, or the console job id was not numeric. Once per VM, to destinations with job alerts on. The `job` object is the `job.failed` one with `outcome: "refused"`, `class: "failure"` and `reason` (the gate's text). Existing payloads are unchanged. A dying exec gate is a `job.failed` kill, and a guest-side refusal (missing `JOB_RESPONSE_FILE`, garbage verdict) fails the job and is a `job.failed`. |
| `job.finished` | A job succeeded and a workflow rule (below) matches it. |
| `health.raised`, `health.cleared` | A launch blocker (old image, GitHub registration outage, egress filtering broken, low memory or disk), a poll error, Landlock missing, or a failing destination. Sent only after the state has held for 2 scheduler ticks and 60 s. "Draining" is not announced. |
| `security.changed` | Settings saved (the names of the changed settings, never values), GitHub token replaced, GitHub App changed (created, converted or removed), a forge added or removed, a forge's token replaced, a forge's project list changed. A settings save that changes nothing is not announced; saving a destination always is. Destination changes (added, changed with the names of the changed fields, removed, secret rotated) go to every destination, including one being removed, before the change applies. |
| `more` | Rate-limit summary: "+N more events" in place of events beyond 30 a minute. |
| `test` | The **Send test** button, at most once per destination every 10 s. |

**Delivery:** each destination has its own queue (256 events; the oldest are dropped and counted) and is limited to 30 messages a minute, with the overflow folded into one "+N more events" message; `security.changed` is never folded. A failed send is retried up to 3 times after about 5 s, 30 s and 2 min (±20 %). A 429 honours `Retry-After` (1–300 s). 408, 429 and 5xx responses, timeouts and connection errors are retried; 3xx responses (redirects are never followed), other 4xx responses, refused addresses and an invalid signing secret are permanent. The client follows no redirects, ignores proxy environment variables, and uses a 5 s connect and 10 s total timeout. A destination whose failures have gone on for an hour (from its first failure to its latest, with no success in between), or that failed permanently 3 times in a row, is "failing": the Overview shows a banner and it is announced through the destinations that are not themselves failing. On shutdown, alerts get up to 2 s to go out.

**Text from repos** (repo, job, branch, workflow and actor names) is stripped of control, bidi and invisible characters, collapsed and cut to 100 characters, then escaped for the target. Slack gets `& < >` escaped, `mrkdwn` off and link previews off. Discord gets markdown and `<` escaped, `@` neutralised and `allowed_mentions: {parse: []}`. ntfy gets repo text only in the body. In Slack, Discord and ntfy a zero-width space follows every `.` and `:` in repo text, so nothing auto-links; the only clickable links are job links on the forge's own address (`https://github.com/`, or a GitLab or Gitea server's own address, plain `http://` included for an internal forge). The "include dashboard link" option adds a link to the job in kiln's own dashboard, only when Serve over HTTPS is on and kiln has read its address (`https://<machine>.<tailnet>.ts.net[:port]`, tailnet addresses only); otherwise the message carries no link. kiln learns the address when the dashboard is opened through Serve, when the Network page or `kiln doctor` reads the serve config, and forgets it when the config is unreadable or exposes kiln unsafely.

**Limits:** names are 1–40 characters; an ntfy token is up to 200 visible ASCII characters (no spaces).

### Workflow rules

`notify_rules` in `config.json` (also the table under Settings › Notifications; at most 50) send chosen workflows to chosen destinations:

```json
"notify_rules": [
  { "repo": "acme/kiln", "workflow": "release.yml", "outcome": "any", "to": ["a1b2c3d4"] }
]
```

`repo` is `owner/name` (GitHub), `<forge-id>:<path>` for a GitLab or Gitea project (the same key used elsewhere in the config, e.g. `gl:group/proj`), or `*`; `workflow` is `*` or a file name such as `release.yml` (GitHub and Gitea; GitLab has no workflow file, so a rule on a GitLab repo names the pipeline, which kiln reports as `pipeline`, or `*`); `outcome` is `success`, `failure` or `any`; `to` lists destination ids (from `GET /api/notify`). `repo` must be one of the repos you serve (on any forge) or `*`; `to` is 1–20 destination ids (8 hex characters), and unknown ids are rejected. Removing a destination prunes it from the rules and drops rules left empty. A job whose workflow file is unknown matches only `*`. A failed job that matches rules goes once to the union of the rule targets and every destination with job alerts on.

### The generic payload

`job.forge` is the forge's id (`github`, or the id you gave a GitLab or Gitea forge) and `job.forge_kind` is `github`, `gitlab` or `gitea`. For GitLab, `workflow` is `.gitlab-ci.yml` and `workflow_name` is `pipeline`. `job.url` is the forge's own link to the job, sent only if it is on that forge's address. Chat messages for GitLab and Gitea repos add the forge name after the repo, e.g. `gl:group/proj (GitLab)`.

The body is JSON with typed fields and never the actor's IP, logs or secrets:

```json
{
  "type": "job.failed",
  "id": "msg_01",
  "at": 1791402114,
  "kiln": { "version": "0.2.5", "link": null },
  "job": {
    "repo": "acme/kiln", "forge": "github", "forge_kind": "github",
    "workflow": "release.yml", "workflow_name": "Release",
    "job": "build", "branch": "main", "event": "push", "outcome": "failed",
    "duration_s": 212, "url": "https://github.com/acme/kiln/actions/runs/1/job/2"
  }
}
```

`health.raised`/`health.cleared` carry `health: {kind, message, state}` instead of `job`, `security.changed` carries `security`, and a rate-limit summary carries `more: N`.

The headers are `webhook-id`, `webhook-timestamp` (Unix seconds) and `webhook-signature` (`v1,<base64>`), as in [Standard Webhooks](https://www.standardwebhooks.com/). The signing secret (`whsec_…`, 32 random bytes) is shown once: when you create the destination, rotate it, or edit it into the generic kind. To verify, compute HMAC-SHA256 over `id.timestamp.body` with the base64-decoded part after `whsec_`, compare it with the `v1` signature in constant time, and reject timestamps more than 5 minutes from your clock:

```python
import base64, hashlib, hmac, time

def verify(secret, headers, body: bytes) -> bool:
    id_, ts = headers["webhook-id"], headers["webhook-timestamp"]
    try:
        if abs(time.time() - int(ts)) > 300:
            return False
    except ValueError:
        return False
    key = base64.b64decode(secret.removeprefix("whsec_"))
    mac = hmac.new(key, f"{id_}.{ts}.".encode() + body, hashlib.sha256).digest()
    want = "v1," + base64.b64encode(mac).decode()
    return any(hmac.compare_digest(want.encode(), s.encode()) for s in headers["webhook-signature"].split())
```

Use `webhook-id` to drop duplicates: a retry repeats the same id. Inbound GitHub webhooks are a separate, future feature.

## Troubleshooting host resources

**Every launch fails with `Failed to initialize io_uring: Cannot allocate memory`.** io_uring rings are charged to the user's shared locked-memory counter against `RLIMIT_MEMLOCK` (8 MiB by default). Other processes of the same user (Node.js opens rings, so editors and agent tools can hold hundreds) can use it up, and then `qemu-img` cannot create one. kiln recognises the message, pauses launches with a doubling delay (1 minute, up to 15), keeps only the first failed VM, tries one launch to see whether it has cleared, and shows "io_uring: locked-memory limit reached" on the Overview. `kiln doctor` reports the same in its `io_uring` check by creating and closing a ring. kiln avoids this by lowering its own soft `RLIMIT_MEMLOCK` to 0 at start (nothing kiln runs needs locked memory; the hard limit is untouched and QEMU and `qemu-img` inherit it). They then cannot get a ring and use threads, and `kiln doctor` reports "QEMU does not use io_uring". If kiln's soft limit is already unlimited it is left alone. There is nothing to configure: do not raise the limit (`LimitMEMLOCK`), kiln lowers its own. `grep locked /proc/$(pidof kiln)/limits` shows what applies.

**Jobs are queued and nothing starts.** `poll.waiting` in `/api/state` (and a quiet line under Slots on the Overview) lists, per repo and VM size, how many queued jobs got no VM this tick and why: `repo_backoff`, `host_hold` (memory stalls, the optional CPU/IO pressure holds or the io_uring limit), `old_image`, `launch_gate` (low memory or disk), `egress`, `draining`, `github_api`, `repo_cap` (the repo has its `max_vms_per_repo` VMs), `held` (debug holds fill the slots), `slots_full` (all `max_vms` slots busy; normal, no banner) or `budget`. The journal logs one line when a repo's reason changes or clears. A run GitHub itself holds as `pending` for over 10 minutes (a concurrency group or an approval wait) while kiln has free slots raises a `github_pending` health item naming the run; kiln does not cancel or re-run it, do that on GitHub.

**A job is killed at `job_timeout_mins` but its workflow asks for longer.** Once a day per GitHub repo kiln scans `.github/workflows` on the default branch for `timeout-minutes` (job and step level) above `job_timeout_mins` on jobs that run on kiln's label, and raises a `workflow_timeout` health item naming the file, job and both numbers ("may run on kiln" when `runs-on` is a matrix or an expression). Lower the workflow's value or raise `job_timeout_mins`; the item clears at the next scan. The killed job's note then says what the workflow asked for.

**The whole kiln service was killed under memory pressure** (`systemd-oomd killed N process(es) in this unit`). Job VMs now run in their own scopes (`systemctl --user list-units 'kiln-vm-*'`), so the killer's biggest candidate is one VM; the job shows as killed with "likely out of memory". The scope is capped at the VM's RAM plus 1.5 GB (`MemoryMax`, effective only if the memory controller is delegated to the user manager, the default). `kiln doctor` shows `vm cgroups`; without `systemd-run` (no systemd, a container) VMs stay in kiln's cgroup. kiln also holds launches while Linux's memory pressure (`/proc/pressure/memory`, `some avg10`) is above 20%, in addition to the free-memory check; there is no setting for it.

## Data directory

```
<data>/                          $KILN_DATA or ~/.local/share/kiln; set to mode 0700 at every start
  config.json                    settings
  token                          GitHub token, mode 0600 (only if saved from the dashboard)
  forges/<id>.token              a GitLab or Gitea forge's token, mode 0600 in a 0700 directory (only if saved from the dashboard); deleted when the forge is removed
  app.json, app.pem              GitHub App id and private key (mode 0600), when an App is configured
  dashboard.key                  secret for requests from the box itself, mode 0600, generated on first start
  listen.last                    the listen address that last bound, for the fallback when the configured one is taken
  install_id                     6-hex prefix for the runner names kiln registers on GitLab and Gitea, so it can tell its own runners from another install's; created at first use
  serve.sock                     unix socket `tailscale serve` proxies to, mode 0600, recreated by `serve` at start
  onboard.json                   hello PRs opened from the dashboard
  usage.json                     GitHub job minutes per UTC day and VM size, for "Saved this month" (the last 400 days that had jobs)
  usage-other.json               the same per UTC day and forge id for GitLab and Gitea jobs: counted, never priced (older kiln versions ignore this file)
  jobs.jsonl                     one compact line per finished job (repo, job name, size, outcome, timings; no URLs, logs or commit text), kept 90 days and at most 50,000 lines, mode 0600; feeds Settings > Analytics. Created on first start from the VM records on disk (older kiln versions ignore this file)
  notify.json                    notification destinations and their secrets, mode 0600
  telemetry_id                   random install id for usage and crash reports; created at the first send, deleted as soon as both are off
  telemetry_last                 when the last usage report was sent
  crash/                         crash reports not yet sent (at most 20; only while crash_reports is on, deleted when it is turned off)
  audit.log, audit.log.1         one JSON line per admitted API write (mode 0600, rolled over at 8 MiB); refusals go to kiln's log
  update/                        self-update: pending.json (an update not yet confirmed), error (why
                                 the last one was rolled back), the release being unpacked
  images/
    base.qcow2                   frozen base image
    base.vmlinuz                 kernel the VMs boot (direct kernel boot)
    base.json                    {recipe, baked_at, runner_version, node_versions, node_wanted, apt_wanted}
    bake.log, bake.lock          last bake log; lock so only one bake runs
  bin/registry                   pinned Docker registry binary
  registry/                      config.yml, registry.log, data/ (the pull cache)
  cache/<owner>__<name>.qcow2    per-repo cache disk of a GitHub repo (lowercase names); other forges use <forge-id>~<path>.qcow2 with `/` as %2F
                                 (<stem>+pending.qcow2 beside it is a parked overlay)
  rk/<id>/                       rootlesskit state of a filtered VM (deleted when it exits)
  vms/<id>/                      one directory per VM
    meta.json                    VM record
    console.log, steps.log       console and step output, each capped at 64 MiB
    egress.nft                   filtered mode's rules (deleted when the VM exits)
    q/                           the only directory the VM's confined QEMU may write: disk.qcow2,
                                 cache.qcow2, the JIT secret and sockets (deleted when the VM exits)
```

kiln keeps the 200 most recent VM records and prunes older finished ones, directory included. The cache directory counts toward the "low disk" message.

## Commands

```
kiln serve        run the scheduler and dashboard (default when no command is given)
kiln bake         build the base VM image
kiln doctor       check host prerequisites, exit 1 if any check fails
kiln --version    print the version (also -V and version)
```

- `kiln serve` is what the systemd unit runs. Only `serve` touches leftovers from a previous run, so `bake` and `doctor` are safe to run next to a live `serve`.
- `kiln bake` downloads the Ubuntu 24.04 cloud image and matching kernel (re-downloading only changed files), fetches the latest actions/runner version, boots a bake VM that runs the recipe in `guest/user-data.yaml`, and swaps the result into `images/` atomically. It takes 5 to 10 minutes and times out after 30. Bake VMs always use open networking. Running job VMs keep using the old base until they exit.
- `kiln doctor` checks: KVM (Hypervisor.framework on macOS), `qemu-system-x86_64` (`qemu-system-aarch64` on arm64 hosts), `qemu-img`, `xorriso`, `curl` and `tailscale`, free disk (at least 15 GB), memory against `max_vms` x `vm_mem_mb`, the image (and whether it is stale), the baked Node versions, the token (and its expiry, when GitHub reports one), each repo's permissions (runners, actions and contents, naming any that is missing) and whether GitHub registers runners for it, each GitLab or Gitea forge's token (version, scopes or expiry, and its role on every project), the Docker mirror, filtered egress, Tailscale state, and stray QEMU processes. The dashboard's Diagnostics page shows the same checks.
- Any other argument prints usage and exits with status 2.
