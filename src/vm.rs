//! Job VMs: one throwaway QEMU/KVM guest per GitHub Actions job.
//!
//! Rootless by design: KVM access + QEMU user-mode networking, no tap devices,
//! no bridges, no sudo. Each job boots a qcow2 overlay of the baked base image,
//! so the base never changes and a job's writes vanish with its overlay.

use crate::forge::{Dereg, JobRef, Reason, RepoRef};
use crate::{App, now, platform};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Booting,
    Idle,
    Busy,
    Done,
    Failed,
    Killed,
    /// Job failed; the guest is kept alive for SSH until `hold_until`.
    Held,
    /// Was active when kiln stopped; its QEMU died with us.
    Lost,
    /// The runner came online but no job reached it (another runner took it, or it
    /// was cancelled), and it exited. Normal, not a failure.
    Unneeded,
    /// A state written by a newer kiln (read after a rollback): ended, shown neutrally,
    /// so the record stays in the history instead of being dropped.
    #[serde(other)]
    Unknown,
}

const NO_ROOM: &str = "not held: holds never take the last free VM slot";
const NOT_NEEDED: &str = "not needed: the queued job went to another runner or was cancelled";

/// End state and note of a VM whose guest powered off cleanly without a job result.
fn exit_without_result(online: bool, job: bool) -> (State, &'static str) {
    match (online, job) {
        (true, false) => (State::Unneeded, NOT_NEEDED),
        (_, true) => (State::Failed, "runner exited without a result"),
        (false, false) => (State::Failed, "runner exited before coming online"),
    }
}

impl State {
    /// Will take the next queued job without us launching another VM.
    pub fn is_waiting(self) -> bool {
        matches!(self, State::Booting | State::Idle)
    }
    pub fn is_active(self) -> bool {
        matches!(self, State::Booting | State::Idle | State::Busy | State::Held)
    }
}

/// What this VM's cache disk did.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Debug, Default)]
#[serde(rename_all = "lowercase")]
pub enum CacheUse {
    #[default]
    None,
    /// Attached as a throwaway overlay.
    Read,
    Committed,
    Discarded,
}

/// What a VM's job did with the local Actions cache: entries restored and saved, and whether the saved ones were
/// promoted to the repo's trusted scope or discarded, with a short reason.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug, Default)]
pub struct GhaUse {
    pub restored: u32,
    pub saved: u32,
    /// "promoted" or "discarded".
    pub outcome: String,
    pub reason: String,
}

/// VMs `load_history` found still active (kiln died under them): alerted once notify starts.
static NEWLY_LOST: std::sync::Mutex<Vec<Vm>> = std::sync::Mutex::new(Vec::new());

pub fn take_newly_lost() -> Vec<Vm> {
    std::mem::take(&mut NEWLY_LOST.lock().unwrap())
}

/// The workflow run behind a VM's job, for the dashboard: where the code came from.
#[derive(Serialize, Deserialize, Clone, Default, PartialEq, Debug)]
pub struct Run {
    pub branch: String,
    pub sha: String,
    /// Pull request number (same-repo PRs only: GitHub lists none for forks).
    pub pr: Option<u64>,
    /// `push`, `pull_request`, `workflow_dispatch`, ...
    pub event: String,
    /// Commit message head or PR title, as GitHub shows the run.
    pub title: String,
    pub workflow: String,
    pub number: u64,
    /// Workflow file name (e.g. `release.yml`), what `notify_rules` match on; empty if unknown.
    #[serde(default)]
    pub file: String,
    #[serde(default, skip_serializing_if = "is_default")]
    pub kind: crate::forge::EventKind,
    #[serde(default, skip_serializing_if = "is_default")]
    pub links: crate::forge::Links,
}

fn is_default<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
}

impl Vm {
    /// The verdict gate refused this VM's job (a policy refusal such as a fork pull request or a `workflow_run`, or a fail-closed one): kiln working as designed, not a failure.
    pub fn refused(&self) -> bool {
        self.verdict.as_ref().is_some_and(|(c, _)| c == "refuse") || self.note.as_deref().is_some_and(|n| n.starts_with("refused:"))
    }
    /// A refusal kiln made because it or the forge failed closed: the owner must be told.
    pub fn refused_by_failure(&self) -> bool {
        self.refused() && self.refuse_failure
    }

    /// Why a finished job did not pass, from the VM record alone (None: it passed). The receiver
    /// accepts exactly these names (its lib/validate.js `CAUSES`). Refusals come first: the guest
    /// fails a refused job cleanly, so its result alone would read as `failed`.
    pub fn fail_cause(&self) -> Option<&'static str> {
        if self.result.as_deref() == Some("Succeeded") {
            return None;
        }
        if self.refused() {
            return Some(if self.refuse_failure { "refused_failure" } else { "refused_policy" });
        }
        let note = self.note.as_deref().unwrap_or("");
        Some(match self.result.as_deref() {
            Some("Failed") => "failed",
            Some("Canceled" | "Cancelled") => "cancelled",
            Some(_) => "other",
            None if self.state == State::Lost => "lost",
            None if note.starts_with("job timeout") => "timeout",
            None if note.starts_with("killed: the pipeline was cancelled") => "cancelled",
            None if note == crate::resil::OOM_NOTE => "oom",
            None if note.starts_with("killed") || note.starts_with("kiln shutting down") => "killed",
            None if self.state == State::Failed => "no_result",
            None => "other",
        })
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Vm {
    pub id: String,
    pub repo: String,
    pub runner_id: Option<u64>,
    pub state: State,
    pub job: Option<String>,
    pub result: Option<String>,
    #[serde(default)]
    pub job_url: Option<String>,
    /// The forge's id of the job this VM ran: set once; a second id kills the VM.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    /// "Running job" lines this VM's own console showed, counted even when `apply_line` ignores
    /// them. `finish_cache` commits only for exactly one. Needs no API poll, so a second job that
    /// ends before `attach_jobs` sees it still blocks the commit.
    #[serde(default, skip_serializing_if = "is_default")]
    pub starts: u32,
    /// The host's own call on the bound job, (call, job id): `ok`, `cold` or `refuse`. A gated forge's
    /// cache commit needs an `ok` for exactly `job_id`; a record with none never commits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<(String, String)>,
    /// The refusal came from kiln or the forge failing, not from policy (`Verdict::failure`); old records read false.
    #[serde(default, skip_serializing_if = "is_default")]
    pub refuse_failure: bool,
    /// When GitHub queued the job this VM's runner picked up.
    #[serde(default)]
    pub queued_at: Option<u64>,
    pub started: u64,
    /// The runner said "Listening for Jobs".
    #[serde(default)]
    pub online_at: Option<u64>,
    pub busy_since: Option<u64>,
    /// The runner reported the job's result: where GitHub would stop billing.
    #[serde(default)]
    pub done_at: Option<u64>,
    pub ended: Option<u64>,
    pub note: Option<String>,
    /// Size this VM was booted with (0 in records from before size labels).
    #[serde(default)]
    pub cpus: u32,
    #[serde(default)]
    pub mem_mb: u32,
    #[serde(default)]
    pub cache: CacheUse,
    /// Why the cache was not saved.
    #[serde(default)]
    pub cache_note: Option<String>,
    /// Held VMs: `ssh -p N runner@host`, and when the hold ends.
    #[serde(default)]
    pub ssh: Option<String>,
    #[serde(default)]
    pub ssh_port: Option<u16>,
    #[serde(default)]
    pub hold_until: Option<u64>,
    /// Host key fingerprints the held guest printed (first 4), to verify before trusting the login.
    #[serde(default)]
    pub ssh_hostkeys: Vec<String>,
    /// Job network this VM booted with: "open" | "filtered" ("" in older records).
    #[serde(default)]
    pub egress: String,
    /// Fingerprint of the security settings baked in at boot (see `policy_id`).
    #[serde(default)]
    pub policy: String,
    /// Launched to fill the warm pool; cleared once it takes a job.
    #[serde(default)]
    pub warm: bool,
    /// GitHub refused the runner registration: no VM booted, no job touched. Memory-only
    /// (no directory) and not counted as a job failure on the dashboard.
    #[serde(default)]
    pub mint_failed: bool,
    /// Set once the runner picks up a job (see `attach_jobs`).
    #[serde(default)]
    pub run: Option<Run>,
    /// The job came from a fork pull request, which kiln refuses to run.
    #[serde(default)]
    pub fork: bool,
    /// Pid of the process kiln started for this VM (rootlesskit, or QEMU): the Actions cache's fallback for finding a
    /// connection's VM without cgroup scopes (identification only; such a VM never gets the local cache). Memory only.
    #[serde(skip)]
    pub pid: Option<u32>,
    /// The local Actions cache's account of this VM's job (none when it never used it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gha: Option<GhaUse>,
    /// Why a failed job failed: its failing step and first error lines (older records have none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<crate::failure::Failure>,
}

impl Vm {
    /// Holds off `auto_update`: a job (or a demand VM about to take one) or a debug hold.
    /// Idle warm VMs do not: the drain reaps them.
    pub fn blocks_auto_update(&self) -> bool {
        match self.state {
            State::Busy | State::Held => true,
            State::Booting | State::Idle => !self.warm || self.job_url.is_some(),
            _ => false,
        }
    }
}

const KEEP_HISTORY: usize = 200;
/// console.log and steps.log stop growing here (parsing continues).
const LOG_CAP: usize = 64 << 20;
/// Longest console line kept in memory; a guest can print forever without a newline.
const LINE_CAP: u64 = 64 << 10;

pub fn check_id(id: &str) -> Result<()> {
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        bail!("bad vm id");
    }
    Ok(())
}

fn images(data: &Path) -> PathBuf {
    data.join("images")
}

pub fn image_ready(data: &Path) -> bool {
    images(data).join("base.qcow2").exists() && images(data).join("base.vmlinuz").exists()
}

/// Remove what a VM directory may hold that must not outlive the VM: its disks, JIT secret
/// and rootlesskit state. Goes by the directory, never by what a record inside it claims.
fn scrub_vm_dir(dir: &Path) {
    let gone = |r: std::io::Result<()>, p: &Path| {
        if let Err(e) = r
            && e.kind() != std::io::ErrorKind::NotFound
        {
            // A credential or disk that stays on disk must not stay unseen.
            tracing::warn!("{}: not removed: {e}", p.display());
        }
    };
    gone(std::fs::remove_dir_all(qemu_dir(dir)), &qemu_dir(dir));
    gone(std::fs::remove_dir_all(rk_dir(dir)), &rk_dir(dir));
    // Layout before 0.2.4: QEMU's files sat in the VM directory itself.
    for f in ["disk.qcow2", "cache.qcow2", "jit", "ssh"] {
        gone(std::fs::remove_file(dir.join(f)), &dir.join(f));
    }
}

pub fn load_history(data: &Path) -> Vec<Vm> {
    // GitLab and Gitea jobs never create usage.json: seed only when neither ledger exists.
    let seed = !data.join("usage.json").exists() && !data.join(USAGE_OTHER).exists();
    let seed_jobs = !data.join(crate::history::FILE).exists();
    let mut vms: Vec<Vm> = std::fs::read_dir(data.join("vms"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| {
            let meta = e.path().join("meta.json");
            match std::fs::read(&meta).map_err(|e| e.to_string()).and_then(|b| serde_json::from_slice::<Vm>(&b).map_err(|e| e.to_string()))
            {
                // A record is used to delete files by its id: it must name its own directory.
                Ok(v) if check_id(&v.id).is_ok() && e.file_name().to_str() == Some(v.id.as_str()) => return Some(v),
                Ok(v) => tracing::warn!("ignoring {}: its id {:?} does not name its directory", meta.display(), v.id),
                Err(err) => tracing::warn!("ignoring {}: {err}", meta.display()),
            }
            scrub_vm_dir(&e.path());
            None
        })
        .collect();
    // A reboot or crash skipped the normal cleanup of every run: no disk, JIT secret or rootlesskit state
    // may outlive its VM, whatever state its record ended in.
    for v in &vms {
        scrub_vm_dir(&data.join("vms").join(&v.id));
    }
    // rootlesskit state of VMs whose directory is gone (pruned history, a kill in between).
    let _ = std::fs::remove_dir_all(data.join("rk"));
    let _ = std::fs::remove_dir_all(data.join("egress-check"));
    for v in &mut vms {
        if v.state.is_active() {
            v.state = State::Lost;
            // The real end is unknown: the last thing known to have happened.
            v.ended.get_or_insert(v.busy_since.unwrap_or(v.started));
            // The crash skipped the normal cleanup: don't leave a disk or a credential behind.
            scrub_vm_dir(&data.join("vms").join(&v.id));
            write_meta(data, v);
            NEWLY_LOST.lock().unwrap().push(v.clone());
            // It never reached the end of `launch`, where finished jobs are counted.
            if !seed {
                record_usage(data, v);
            }
        }
    }
    vms.sort_by_key(|v| v.started);
    // First start with the ledger: seed it from the history still on disk.
    if seed {
        vms.iter().for_each(|v| bump_usage(data, v));
    }
    // First start with the job history: seed it from every record on disk, once per VM id.
    if seed_jobs {
        crate::history::backfill(data, &vms);
    }
    vms
}

/// Job minutes per UTC day and VM size, kept beyond the VM history so a month's
/// total survives `prune`: day -> cpus -> [jobs, minutes]. GitHub jobs only: this file's
/// format is what older binaries read, so it never changes (a row they can't parse would
/// make them start a new ledger and move this one aside).
type Usage = std::collections::BTreeMap<u64, std::collections::BTreeMap<u32, [u64; 2]>>;
/// The same for every other forge, in a file older binaries never open: day -> forge id -> [jobs, minutes].
/// Counted, never priced.
type UsageOther = std::collections::BTreeMap<u64, std::collections::BTreeMap<String, [u64; 2]>>;
const USAGE_OTHER: &str = "usage-other.json";

fn read_ledger<T: serde::de::DeserializeOwned + Default>(data: &Path, name: &str) -> std::io::Result<T> {
    match std::fs::read(data.join(name)) {
        Ok(b) => serde_json::from_slice(&b).map_err(std::io::Error::other),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e),
    }
}

/// A ledger for display: a corrupt or unreadable one reads as zero, with a warning (writers move it aside).
fn ledger_or_zero<T: serde::de::DeserializeOwned + Default>(data: &Path, name: &str) -> T {
    read_ledger(data, name).unwrap_or_else(|e| {
        tracing::warn!("{name} is unreadable, showing zero usage: {e}");
        T::default()
    })
}

/// Add a finished job, counted the way GitHub bills it: from the job starting to its
/// result, rounded up to the minute. A debug hold after the result is not counted.
/// GitHub jobs go to `usage.json`, other forges' to `usage-other.json`.
pub fn record_usage(data: &Path, v: &Vm) {
    crate::history::append(data, v);
    bump_usage(data, v);
}

fn bump_usage(data: &Path, v: &Vm) {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let (Some(from), Some(to)) = (v.busy_since, v.done_at.or(v.ended)) else { return };
    let _g = LOCK.lock().unwrap();
    let mins = to.saturating_sub(from).div_ceil(60).max(1);
    let forge = forge_id(&v.repo);
    if forge == crate::forge::ForgeId::github() {
        bump_ledger::<std::collections::BTreeMap<u32, [u64; 2]>>(data, "usage.json", to / 86400, |m| {
            let e = m.entry(v.cpus).or_default();
            e[0] += 1;
            e[1] += mins;
        });
    } else {
        bump_ledger::<std::collections::BTreeMap<String, [u64; 2]>>(data, USAGE_OTHER, to / 86400, |m| {
            let e = m.entry(forge.as_str().to_string()).or_default();
            e[0] += 1;
            e[1] += mins;
        });
    }
}

fn bump_ledger<V: Default + Serialize + serde::de::DeserializeOwned>(data: &Path, name: &str, day: u64, f: impl FnOnce(&mut V)) {
    let path = data.join(name);
    let mut u = read_ledger::<std::collections::BTreeMap<u64, V>>(data, name).unwrap_or_else(|e| {
        // Kept for a look, never silently overwritten.
        let aside = path.with_extension("json.corrupt");
        tracing::warn!("{}: {e}; moved to {} and starting a new ledger", path.display(), aside.display());
        let _ = std::fs::rename(&path, &aside);
        Default::default()
    });
    f(u.entry(day).or_default());
    // ponytail: rewrites the whole file per job; ~400 days x 4 sizes stays a few KB.
    while u.len() > 400 {
        u.pop_first();
    }
    let tmp = path.with_extension("json.tmp");
    if let Err(e) = std::fs::write(&tmp, serde_json::to_vec(&u).unwrap_or_default()).and_then(|_| std::fs::rename(&tmp, &path)) {
        tracing::warn!("write {}: {e}", path.display());
    }
}

/// GitHub usage from UTC day `since` on, as [day, cpus, jobs, minutes] rows.
pub fn usage_since(data: &Path, since: u64) -> Vec<[u64; 4]> {
    ledger_or_zero::<Usage>(data, "usage.json")
        .range(since..)
        .flat_map(|(&d, m)| m.iter().map(move |(&c, &[j, n])| [d, c.into(), j, n]))
        .collect()
}

/// Other forges' usage from UTC day `since` on, as [day, forge id, jobs, minutes] rows.
pub fn usage_other_since(data: &Path, since: u64) -> Vec<(u64, String, u64, u64)> {
    ledger_or_zero::<UsageOther>(data, USAGE_OTHER)
        .range(since..)
        .flat_map(|(&d, m)| m.iter().map(move |(f, &[j, n])| (d, f.clone(), j, n)))
        .collect()
}

fn update(app: &App, id: &str, f: impl FnOnce(&mut Vm)) -> Option<Vm> {
    let mut vms = app.vms.lock().unwrap();
    let v = vms.iter_mut().find(|v| v.id == id)?;
    f(v);
    Some(v.clone())
}

fn write_meta(data: &Path, v: &Vm) {
    let path = data.join("vms").join(&v.id).join("meta.json");
    // Temp file + rename: a crash mid-write must not leave a record `load_history` skips,
    // or the next start never cleans up that VM's disk and JIT secret.
    let tmp = path.with_extension("json.tmp");
    let Ok(json) = serde_json::to_vec_pretty(v) else { return tracing::warn!("{}: record not serializable", v.id) };
    let r = std::fs::write(&tmp, json).and_then(|_| std::fs::rename(&tmp, &path));
    if let Err(e) = r {
        tracing::warn!("write {}: {e}", path.display());
    }
}

pub fn persist(app: &App, v: &Vm) {
    write_meta(&app.data, v);
}

/// Seconds to keep a repo's launches paused after `fails` consecutive failures.
fn backoff_secs(fails: u32) -> u64 {
    (30u64 << fails.min(5)).min(900)
}

/// A launch failed for want of io_uring locked memory: hold every launch with a doubling delay. The first
/// failure keeps its (Failed) record to explain; repeats are probes of the same cause and leave no record.
/// True when the VM was dropped, the caller then does nothing more.
async fn io_uring_hit(app: &Arc<App>, id: &str, repo: &str, dir: &Path) -> bool {
    let (repeat, secs) = {
        let mut g = app.io_uring.lock().unwrap();
        let repeat = g.0 > 0;
        *g = (g.0 + 1, now() + backoff_secs(g.0 + 1));
        (repeat, g.1 - now())
    };
    tracing::warn!("{id}: {} (launches paused {secs} s)", crate::resil::IO_URING_FAIL);
    if !repeat {
        return false;
    }
    finish_cache(app, id, repo, dir, false).await;
    let rid = app.vms.lock().unwrap().iter().find(|v| v.id == id).and_then(|v| v.runner_id);
    app.vms.lock().unwrap().retain(|v| v.id != id);
    let _ = tokio::fs::remove_dir_all(dir).await;
    if let Some(rid) = rid {
        retire(app, repo, vec![(id.to_string(), rid)], Reason::Unused).await;
    }
    app.releases.lock().unwrap().remove(id);
    app.kills.lock().unwrap().remove(id);
    true
}

/// Register the VM synchronously (so the next scheduler tick counts it), then
/// boot it in the background.
pub fn launch(app: Arc<App>, repo: String, cpus: u32, warm: bool) {
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let id = format!("kiln-{}-{seq}", now());
    let vm = Vm {
        id: id.clone(),
        repo: repo.clone(),
        runner_id: None,
        state: State::Booting,
        job: None,
        result: None,
        job_url: None,
        job_id: None,
        verdict: None,
        refuse_failure: false,
        starts: 0,
        queued_at: None,
        started: now(),
        online_at: None,
        busy_since: None,
        done_at: None,
        ended: None,
        note: None,
        cpus,
        mem_mb: app.cfg().mem_mb(cpus),
        cache: CacheUse::None,
        cache_note: None,
        ssh: None,
        ssh_port: None,
        hold_until: None,
        ssh_hostkeys: vec![],
        egress: app.cfg().egress,
        policy: policy_id(&app.cfg()),
        warm,
        mint_failed: false,
        run: None,
        fork: false,
        pid: None,
        gha: None,
        failure: None,
    };
    // Registered before the task starts so Kill and shutdown also work during JIT/qemu-img.
    let kill = Arc::new(tokio::sync::Notify::new());
    app.kills.lock().unwrap().insert(id.clone(), kill.clone());
    let release = Arc::new(tokio::sync::Notify::new());
    app.releases.lock().unwrap().insert(id.clone(), release.clone());
    app.vms.lock().unwrap().push(vm);
    tokio::spawn(async move {
        let dir = app.data.join("vms").join(&id);
        let outcome = run(&app, &id, &repo, &dir, &kill, &release).await;
        // The process is gone: its pid may be reused, and must not identify another process's connections as this VM.
        update(&app, &id, |v| v.pid = None);
        // Whatever is left in the VM's scope would hold the cache's write lock below.
        crate::resil::stop_scope(&id).await;
        let uring = outcome.as_ref().err().is_some_and(|e| crate::resil::io_uring_exhausted(&format!("{e:#}")));
        if uring && io_uring_hit(&app, &id, &repo, &dir).await {
            return;
        }
        // A refused runner registration: no VM was booted and no directory created.
        let mint = outcome.as_ref().err().and_then(registration_refusal);
        finish_cache(&app, &id, &repo, &dir, matches!(outcome, Ok(State::Done))).await;
        // Never leave a big overlay or a credential behind, whatever happened.
        // remove_dir_all never follows symlinks, whatever QEMU left in its directory.
        let _ = tokio::fs::remove_dir_all(qemu_dir(&dir)).await;
        let _ = tokio::fs::remove_file(dir.join("egress.nft")).await;
        let _ = tokio::fs::remove_dir_all(rk_dir(&dir)).await;
        let v = update(&app, &id, |v| {
            v.ended = Some(now());
            v.state = match outcome {
                Ok(s) => s,
                Err(e) => {
                    v.note = Some(format!("{e:#}"));
                    State::Failed
                }
            };
            v.mint_failed = mint.is_some();
            // Booted fine: the io_uring limit (if it was the problem) has cleared.
            if v.online_at.is_some() {
                *app.io_uring.lock().unwrap() = (0, 0);
            }
            // Failed means kiln or the host broke; a job's own verdict is Done.
            if v.result.is_some() {
                v.state = State::Done;
            }
        });
        if let Some(mut v) = v {
            let note = v.note.as_deref().unwrap_or("-");
            // GitHub-wide: one warning per backoff step, not one per VM or tick.
            let step = match mint {
                Some((true, status)) => {
                    let mut m = app.api_backoff.lock().unwrap();
                    let a = m.entry(forge_id(&v.repo)).or_default();
                    a.fail(status, now()).then(|| a.retry_at.saturating_sub(now()).div_ceil(60))
                }
                _ => None,
            };
            match (mint, step) {
                (Some((true, _)), Some(mins)) => tracing::warn!("{} {note}: all launches paused {mins} min", v.id),
                (Some((false, _)), _) => tracing::warn!("{} {note}", v.id),
                _ => {
                    let at = v.run.as_ref().map_or(String::new(), |r| {
                        format!(" {}{} run={}", v.repo, r.pr.map_or(format!(" branch={}", r.branch), |p| format!(" #{p}")), r.number)
                    });
                    tracing::info!("{} {:?} job={:?} result={:?}{at}: {note}", v.id, v.state, v.job, v.result)
                }
            }
            if mint.is_none_or(|(wide, _)| !wide) {
                let mut b = app.backoff.lock().unwrap();
                if v.job.is_some() {
                    b.remove(&v.repo);
                } else if v.state == State::Failed {
                    let e = b.entry(v.repo.clone()).or_default();
                    e.0 += 1;
                    e.1 = now() + backoff_secs(e.0);
                }
            }
            // A failed mint (or anything else before boot) never made a directory: memory only.
            // Persisted before the runner is retired, so a crash in between still names the claim.
            if dir.exists() {
                persist(&app, &v);
            }
            // A JIT runner that never ran a job stays registered (offline) on GitHub. A gated forge's
            // runner never removes itself, so it goes whatever the VM did; the VM is over.
            if let Some(rid) = v.runner_id
                && (v.job.is_none()
                    || forge_for(&app, &v.repo).is_ok_and(|(f, _)| f.gated())
                    || (app.cfg().reclaim_lost_jobs && lost_when(&v).is_some()))
            {
                retire(&app, &v.repo, vec![(v.id.clone(), rid)], Reason::Unused).await;
            }
            record_usage(&app.data, &v);
            // A failed job (not cancelled, refused or killed): its log says why. Read after the record is
            // persisted and the runner retired, so the reads cannot delay them; the notification waits
            // for the summary. GitHub's steps.log is local; Gitea's log is read from the forge. GitLab
            // has neither (kiln-steps runs for GitHub only), so its records carry no summary.
            if crate::notify::outcome(&v) == Some("failed") && !v.refused() && !v.fork {
                let log = dir.join("steps.log");
                v.failure = tokio::task::spawn_blocking(move || crate::failure::from_file(&log)).await.ok().flatten();
                if v.failure.is_none() {
                    v.failure = forge_failure(&app, &v).await;
                }
                if v.failure.is_some() {
                    update(&app, &id, |x| x.failure = v.failure.clone());
                    if dir.exists() {
                        persist(&app, &v);
                    }
                }
            }
            crate::notify::job_ended(&app, &v);
        }
        // Last: shutdown waits on `kills` to know cleanup is complete.
        app.releases.lock().unwrap().remove(&id);
        app.kills.lock().unwrap().remove(&id);
        prune(&app);
    });
}

/// A Gitea job's failure summary, from the log the forge keeps: one download (every page request
/// fetches the whole log), 15 s at most.
async fn forge_failure(app: &App, v: &Vm) -> Option<crate::failure::Failure> {
    let (f, rr) = forge_for(app, &v.repo).ok()?;
    if f.kind() != crate::forge::Kind::Gitea {
        return None;
    }
    let id = v.job_id.as_deref().and_then(|j| j.parse().ok()).or_else(|| v.job_url.as_deref().and_then(job_id))?;
    let p = tokio::time::timeout(Duration::from_secs(15), f.job_log(&rr, id, 0)).await.ok()?.ok()?;
    crate::failure::summarize(p.text.lines().map(String::from))
}

/// Idle VMs of `repo` and size `cpus` (online for 30s+, oldest first) that
/// could be dropped: returns up to `n` of (vm id, runner id).
fn reap_candidates(vms: &[Vm], repo: &str, cpus: u32, n: usize, t: u64) -> Vec<(String, u64)> {
    let mut c: Vec<_> = vms
        .iter()
        .filter(|v| v.repo.eq_ignore_ascii_case(repo) && v.cpus == cpus && v.state == State::Idle && v.job_url.is_none())
        .filter_map(|v| Some((v.online_at.filter(|&o| o + 30 < t)?, v.id.clone(), v.runner_id?)))
        .collect();
    c.sort();
    c.into_iter().take(n).map(|(_, id, rid)| (id, rid)).collect()
}

/// Kill up to `n` surplus idle VMs (see `retire`).
pub async fn reap(app: &App, repo: &str, cpus: u32, n: usize) {
    let c = reap_candidates(&app.vms.lock().unwrap(), repo, cpus, n, now());
    retire(app, repo, c, Reason::Surplus).await;
}

/// Kills the active VMs of `repo` whose job belongs to GitLab pipeline `id`: the runner only
/// notices a cancel after about a minute, so a maintainer stopping a suspicious job must stop the VM.
/// Matched by the pipeline link, or by a console-bound job id in `jobs` (the API's list for the pipeline).
pub fn kill_pipeline(app: &App, repo: &str, id: u64, jobs: &[String]) -> usize {
    let tail = format!("/-/pipelines/{id}");
    let ids: Vec<String> = app
        .vms
        .lock()
        .unwrap()
        .iter()
        .filter(|v| v.repo.eq_ignore_ascii_case(repo) && v.state.is_active())
        .filter(|v| {
            v.run.as_ref().and_then(|r| r.links.run.as_deref()).is_some_and(|u| u.ends_with(&tail))
                || v.job_id.as_ref().is_some_and(|j| jobs.contains(j))
        })
        .map(|v| v.id.clone())
        .collect();
    for i in &ids {
        update(app, i, |v| {
            v.note.get_or_insert("killed: the pipeline was cancelled".into());
        });
        if let Some(k) = app.kills.lock().unwrap().get(i) {
            k.notify_one();
        }
    }
    ids.len()
}

/// The forge and repo ref a VM's repo key stands for.
pub(crate) fn forge_for(app: &App, repo: &str) -> Result<(Arc<crate::forge::Forge>, RepoRef)> {
    let rr = RepoRef::parse(repo)?;
    let f = app.forges.get(&rr.forge).with_context(|| format!("forge {:?} is not configured", rr.forge.as_str()))?;
    Ok((f, rr))
}

/// The one way a runner (and so its VM) is dropped: every caller of it goes through here.
/// Deregistering is the arbiter: if the forge refuses (Busy), the runner just got a job and
/// its VM must live. Otherwise the VM is killed, except for `Unused` (its VM is already over).
/// False when the forge could not be asked (a call failed), so the caller may try again.
async fn retire(app: &App, repo: &str, c: Vec<(String, u64)>, reason: Reason) -> bool {
    let (forge, rr) = match forge_for(app, repo) {
        Ok(f) => f,
        Err(e) => {
            tracing::warn!("{repo}: {e:#}");
            // The forge cannot be asked, but a stale-policy VM must not take a job under the old settings.
            for (id, _) in &c {
                kill_idle(app, id, reason, &format!("{e:#}"));
            }
            // Startup cleanup has nothing to retry for a forge that is gone.
            return reason == Reason::Unused;
        }
    };
    let mut ok = true;
    for (id, rid) in c {
        match forge.deregister(&rr, rid, reason).await {
            Dereg::Gone => {}
            Dereg::Busy if reason != Reason::Unused => continue,
            Dereg::Busy => {
                tracing::warn!("{id}: runner {rid} still has a job");
                // True once the run was cancelled: the delete is tried again (Cleanup's backoff).
                ok &= !reclaim(app, repo, &id, &forge, &rr).await;
                continue;
            }
            Dereg::Err(e) => {
                ok = false;
                if crate::boot::waiting_for_network() {
                    tracing::info!("{id}: runner {rid} not deleted yet, waiting for the network: {e:#}");
                } else {
                    tracing::warn!("{id}: {e:#}");
                }
                // Fail closed: an idle VM that cannot be deregistered is killed anyway. Its runner is deleted
                // later by the sweep (GitLab/Gitea) or by the forge (a GitHub JIT runner expires).
                kill_idle(app, &id, reason, &format!("{e:#}"));
                continue;
            }
        }
        if reason == Reason::Unused {
            continue;
        }
        note(app, &id, reason.note());
        if let Some(k) = app.kills.lock().unwrap().get(&id) {
            k.notify_one();
        }
    }
    ok
}

/// Kills an idle VM with no job whose runner could not be deleted (stale policy or warm recycle only).
fn kill_idle(app: &App, id: &str, reason: Reason, why: &str) {
    if !matches!(reason, Reason::StalePolicy | Reason::Warm) {
        return;
    }
    let idle = app.vms.lock().unwrap().iter().any(|v| v.id == id && v.state == State::Idle && v.job_url.is_none());
    if idle {
        note(app, id, &format!("{} (runner delete failed: {why})", reason.note()));
        if let Some(k) = app.kills.lock().unwrap().get(id) {
            k.notify_one();
        }
    }
}

/// Why this VM's job is gone without a result, when kiln itself ended it: it died with a crash or restart,
/// or kiln killed it at shutdown, or the operator killed it from the dashboard. None for every other end
/// (the runner reports those). Not the job timeout: a job that hung in its own code is a real failure,
/// and a cancelled run would read as a pass to merge automation.
fn lost_when(v: &Vm) -> Option<&'static str> {
    if v.result.is_some() {
        return None;
    }
    match (v.state, v.note.as_deref().unwrap_or_default()) {
        (State::Lost, _) => Some("kiln stopped under it"),
        (State::Killed, n) if n.starts_with("kiln shutting down") => Some("kiln shut down"),
        (State::Killed, n) if n.starts_with("killed from dashboard") => Some("you killed it from the dashboard"),
        _ => None,
    }
}

/// Whether kiln already tried to force-cancel for this VM (it never tries twice).
const CANCELLED: &str = "kiln force-cancelled run ";
const NOT_CANCELLED: &str = "kiln could not force-cancel run ";

/// A GitHub runner that still has a job after its VM was lost or killed by kiln holds the run in progress
/// until GitHub gives up on it (hours). Cancels that run, but only once GitHub confirms that the job is
/// still running on this very runner and no other VM of kiln works on the same run. True when the runner
/// delete should be tried again; false when there is nothing (more) to do for this VM.
async fn reclaim(app: &App, repo: &str, id: &str, forge: &crate::forge::Forge, rr: &RepoRef) -> bool {
    if !app.cfg().reclaim_lost_jobs || forge.kind() != crate::forge::Kind::GitHub {
        return false;
    }
    let Some(v) = app.vms.lock().unwrap().iter().find(|v| v.id == id).cloned() else { return false };
    let Some(why) = lost_when(&v) else { return false };
    match v.note.as_deref() {
        Some(n) if n.contains(CANCELLED) => return true,
        Some(n) if n.contains(NOT_CANCELLED) => return false,
        _ => {}
    }
    let Some(url) = v.job_url.as_deref() else {
        // `attach_jobs` fills it on the first poll after a restart.
        return v.job.is_some() || v.busy_since.is_some();
    };
    let (Some(run), Some(job)) = (run_id(url), job_id(url)) else { return false };
    let shared = |o: &Vm| {
        o.id != id && o.state.is_active() && o.repo.eq_ignore_ascii_case(repo) && o.job_url.as_deref().and_then(run_id) == Some(run)
    };
    if app.vms.lock().unwrap().iter().any(shared) {
        tracing::info!("{id}: run {run} is also held by another VM, not cancelling it yet");
        return true;
    }
    // Without a VM scope a kill -9 of kiln leaves QEMU running: the job is then still healthy.
    let vms_dir = format!("{}/", app.data.join("vms").display());
    if qemu_alive(&crate::platform::process_cmdlines(), &vms_dir, id) {
        tracing::info!("{id}: its QEMU still runs, the job is not lost; not cancelling run {run} yet");
        return true;
    }
    match forge.job_held_by(rr, job, id).await {
        Ok(true) => {}
        Ok(false) => {
            tracing::info!("{id}: job {job} is not running on this runner, not cancelling run {run}");
            return false;
        }
        Err(e) => {
            tracing::warn!("{id}: cannot confirm job {job}, not cancelling run {run} yet: {e:#}");
            return true;
        }
    }
    let link = url.split("/job/").next().unwrap_or(url);
    let (done, msg) = match forge.force_cancel(rr, run).await {
        Ok(200..300) => (true, format!("{CANCELLED}{run}: its job was lost when {why}")),
        Ok(s @ (403 | 404 | 409)) => (false, format!("{NOT_CANCELLED}{run}: GitHub answered {s}")),
        Ok(s) => {
            tracing::warn!("{id}: force-cancel of run {run} answered {s}, will try again");
            return true;
        }
        Err(e) => {
            tracing::warn!("{id}: force-cancel of run {run} failed, will try again: {e:#}");
            return true;
        }
    };
    tracing::warn!("{repo}: {msg} ({link})");
    // Appended: the original reason (`fail_cause`) stays readable.
    let add = |v: &mut Vm| v.note = Some(v.note.as_deref().filter(|n| !n.is_empty()).map_or(msg.clone(), |n| format!("{n}; {msg}")));
    if let Some(v) = update(app, id, add) {
        persist(app, &v);
    }
    done
}

/// Startup: deletes the forge runners of saved records that have ended, for every gated forge,
/// and of VMs the last run lost (a crash or reboot) on any forge: their runners are known by id, so no
/// sweep by name has to guess. A failed delete at the VM's end is not retried, and a record lost in a
/// crash never ran its delete. Only the last day is tried: older runners fall to the orphan sweep, and a
/// 404 is as good as a delete. False when a delete failed (no network yet): the caller tries again.
pub async fn retire_ended(app: &App) -> bool {
    let t = now();
    let reclaim = app.cfg().reclaim_lost_jobs;
    let mut by_repo: std::collections::HashMap<String, Vec<(String, u64)>> = Default::default();
    for v in app.vms.lock().unwrap().iter().filter(|v| v.ended.is_some_and(|e| e + 86400 > t)) {
        if let Some(rid) = v.runner_id {
            let gated = forge_for(app, &v.repo).is_ok_and(|(f, _)| f.gated());
            if gated || v.state == State::Lost || (reclaim && lost_when(v).is_some()) {
                by_repo.entry(v.repo.clone()).or_default().push((v.id.clone(), rid));
            }
        }
    }
    let mut ok = true;
    for (repo, c) in by_repo {
        ok &= retire(app, &repo, c, Reason::Unused).await;
    }
    ok
}

/// (demand launches, warm launches) for one repo at the default size: demand is
/// queued jobs no waiting VM covers; warm tops the waiting VMs up to queued + target.
pub fn launch_split(queued: usize, waiting: usize, target: usize) -> (usize, usize) {
    (queued.saturating_sub(waiting), if waiting >= queued { target.saturating_sub(waiting - queued) } else { target })
}

/// Waiting VMs beyond demand and the warm target.
pub fn surplus(waiting: usize, queued: usize, target: usize) -> usize {
    waiting.saturating_sub(queued + target)
}

/// Idle VMs to recycle: warm ones online longer than `recycle_secs` (so they never go
/// stale), and, with a cache commit parked while only idle job-less VMs still read the
/// cache, all of those (warm or a leftover from a burst; they would block the commit).
fn recycle_candidates(vms: &[Vm], repo: &str, recycle_secs: u64, t: u64, pending: bool) -> Vec<(String, u64)> {
    let mine = |v: &&Vm| v.repo.eq_ignore_ascii_case(repo);
    let idle_free = |v: &Vm| v.state == State::Idle && v.job_url.is_none();
    let mut readers = vms.iter().filter(mine).filter(|v| v.state.is_active() && v.cache == CacheUse::Read).peekable();
    let flush = pending && readers.peek().is_some() && readers.all(&idle_free);
    vms.iter()
        .filter(mine)
        .filter(|v| idle_free(v) && ((v.warm && v.online_at.is_some_and(|o| o + recycle_secs < t)) || (flush && v.cache == CacheUse::Read)))
        .filter_map(|v| Some((v.id.clone(), v.runner_id?)))
        .collect()
}

/// The settings a VM fixes at boot and that must never be stale when it takes a job:
/// egress mode, the SSH keys it would accept, and whether failures are held.
pub fn policy_id(cfg: &crate::Config) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (&cfg.egress, &cfg.debug_ssh_keys, cfg.debug_hold_mins > 0).hash(&mut h);
    format!("{}-{:x}", cfg.egress, h.finish())
}

/// Idle job-less VMs booted under older security settings than the current ones:
/// e.g. an open-egress VM must never pick up a job after egress was switched to
/// filtered, nor a VM holding an SSH key that was since removed.
fn stale_policy(vms: &[Vm], repo: &str, policy: &str) -> Vec<(String, u64)> {
    vms.iter()
        .filter(|v| v.repo.eq_ignore_ascii_case(repo) && v.state == State::Idle && v.job_url.is_none() && v.policy != policy)
        .filter_map(|v| Some((v.id.clone(), v.runner_id?)))
        .collect()
}

pub async fn recycle_stale_policy(app: &App, repo: &str, policy: &str) -> bool {
    let c = stale_policy(&app.vms.lock().unwrap(), repo, policy);
    retire(app, repo, c, Reason::StalePolicy).await
}

pub async fn recycle_warm(app: &App, repo: &str, recycle_mins: u64) {
    let pending = pending_file(&app.data, repo).exists();
    let c = recycle_candidates(&app.vms.lock().unwrap(), repo, recycle_mins * 60, now(), pending);
    retire(app, repo, c, Reason::Warm).await;
}

/// A cache commit for `repo` is running or parked: warm VMs wait for it so they boot on the new cache.
pub fn cache_busy(app: &App, repo: &str) -> bool {
    pending_file(&app.data, repo).exists() || app.committing.lock().unwrap().contains(&repo.to_ascii_lowercase())
}

/// The forge a VM's repo key belongs to (GitHub for anything unparsable, as before).
fn forge_id(repo: &str) -> crate::forge::ForgeId {
    crate::forge::RepoRef::parse(repo).map(|r| r.forge).unwrap_or_else(|_| crate::forge::ForgeId::github())
}

/// (forge-wide, status) when `e` is a forge refusing a runner registration, whichever forge.
fn registration_refusal(e: &anyhow::Error) -> Option<(bool, Option<u16>)> {
    e.downcast_ref::<crate::github::MintError>().map(|m| (m.wide(), m.status))
}

/// The state the VM ends in (Killed, Failed, Unneeded or Done); Err = infrastructure failure
/// (a `github::MintError` when the forge refused the runner registration).
async fn run(app: &Arc<App>, id: &str, repo: &str, dir: &Path, kill: &tokio::sync::Notify, release: &tokio::sync::Notify) -> Result<State> {
    let cfg = app.cfg();
    // Checked before registering a runner: QEMU is started through this binary.
    let exe = crate::update::current_exe()?;
    let v = update(app, id, |_| {}).context("vm vanished")?;
    let (cpus, mem_mb) = (v.cpus, v.mem_mb);
    // Mint first: a refused registration costs one API call, and leaves no VM directory.
    let (forge, rr) = forge_for(app, repo)?;
    // Filtered: the VM's private forge, resolved now (every launch) and refused before a runner is minted.
    let allow = if v.egress == "filtered" { forge_allow(&crate::forge::effective(&cfg.forges, &cfg.repos), &rr.forge)? } else { vec![] };
    let reg = forge.register(&rr, id, &cfg.runner_labels(cpus)).await?;
    let runner_id = reg.runner_id;
    {
        let b = app.api_backoff.lock().unwrap().remove(&rr.forge);
        if let Some(b) = b.filter(|b| b.fails > 0) {
            tracing::info!("runner registration works again after {} failed attempt(s): launches resume", b.fails);
        }
    }
    // Recorded before anything else can fail, so cleanup deregisters it.
    let rec = update(app, id, |v| v.runner_id = Some(runner_id));
    let q = qemu_dir(dir);
    tokio::fs::create_dir_all(&q).await?;
    if let Some(r) = rec {
        persist(app, &r);
    }
    // Handed over as a file QEMU reads at start (fw_cfg on arm64, SMBIOS on x86: see job_args);
    // `path=`/`file=` keep it out of `ps`.
    // Gated forges also get the job timeout (minutes) for the runner's own config; the host's deadline is the backstop.
    let secret =
        if forge.gated() { format!("{}\nkiln.timeout={}", reg.guest_secret, cfg.job_timeout_mins) } else { reg.guest_secret.clone() };
    // One file per line: QEMU makes a whole file one SMBIOS OEM string, and the guest reads one `kiln.<name>=` per string.
    check_secret_lines(&secret)?;
    for (i, line) in secret.lines().enumerate() {
        write_secret(&q.join(secret_file(i)), line).await?;
    }

    let base = images(&app.data).join("base.qcow2");
    let disk = q.join("disk.qcow2");
    let out = Command::new(&app.qemu_img)
        .args(["create", "-q", "-f", "qcow2", "-F", "qcow2", "-b"])
        .arg(&base)
        .arg(&disk)
        .output()
        .await
        .context("qemu-img")?;
    if !out.status.success() {
        bail!("qemu-img create: {}", String::from_utf8_lossy(&out.stderr));
    }
    if tokio::time::timeout(Duration::ZERO, kill.notified()).await.is_ok() {
        kill_note(app, id);
        return Ok(State::Killed);
    }

    // Cache overlay (second disk, so root stays /dev/vda1) and the debug SSH forward.
    let cache_ov = if cfg.cache { setup_cache(app, id, repo, dir, cfg.cache_gb_for(repo)).await } else { None };
    let filtered = v.egress == "filtered";
    let mut ssh_host = None;
    let mut fwd = String::new();
    let publish = if !filtered {
        Publish::Monitor
    } else if platform::which("rootlessctl") {
        Publish::Rootless
    } else {
        Publish::Static
    };
    if cfg.debug_hold_mins > 0 && !cfg.debug_ssh_keys.is_empty() {
        let ip = bind_ip().await;
        if let Some(port) = pick_port(app, id, &ip) {
            // The port is only reserved here; it is published when the VM is held (publish_ssh),
            // so a running job cannot even connect to it.
            // Filtered: QEMU runs in a private netns, so its hostfwd binds there, not on the
            // host; rootlesskit's port driver publishes host <ip>:<port> into the netns, at hold
            // time via rootlessctl (QEMU listens on all netns addresses: the driver dials the
            // netns loopback). Without rootlessctl, `-p` publishes it from the start.
            // Open: hostfwd_add through the QEMU monitor at hold time.
            if filtered {
                fwd = format!(",hostfwd=tcp::{port}-:22");
            }
            write_secret(&q.join("ssh"), &format!("kiln.ssh={}", b64(cfg.debug_ssh_keys.join("\n").as_bytes()))).await?;
            ssh_host = Some((ip, port));
        } else {
            note(app, id, "no free ssh port (2200-2299): this VM will not be held");
        }
    }
    if filtered {
        fwd.push_str(",ipv6=off");
    }
    let mut cmd = qemu(&GUEST, cpus, mem_mb, &disk, &fwd);
    if let Some(ov) = &cache_ov {
        cmd.arg("-drive").arg(format!("file={},if=virtio,format=qcow2,cache=unsafe,discard=unmap", ov.display()));
    }
    // Direct kernel boot without initrd: virtio + ext4 are built into the
    // Ubuntu kernel, which brings boot-to-runner down to about 10 s.
    cmd.arg("-kernel").arg(images(&app.data).join("base.vmlinuz"));
    cmd.args(job_args(&GUEST, &q, ssh_host.is_some(), now_us()));
    if ssh_host.is_some() && publish == Publish::Monitor {
        cmd.arg("-monitor").arg(format!("unix:{},server=on,wait=off", q.join("mon.sock").display()));
    }
    // QEMU starts through `kiln __confine`: it writes only `q/`, reads the images directory
    // and its repo's cache disk, and sees nothing else of kiln's (token, keys, other jobs).
    let policy = crate::confine::Policy {
        rw: vec![q.clone()],
        ro: std::iter::once(images(&app.data)).chain(cache_ov.as_ref().map(|_| cache_file(&app.data, repo))).collect(),
    };
    let confined: Vec<String> = std::iter::once(exe.into_os_string())
        .chain(policy.args())
        .chain(std::iter::once(cmd.as_std().get_program().to_owned()))
        .chain(cmd.as_std().get_args().map(ToOwned::to_owned))
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    if filtered {
        tokio::fs::write(dir.join("egress.nft"), egress_nft(cfg.docker_mirror, &allow)).await?;
        let mut rk = Command::new("rootlesskit");
        let stat = ssh_host.as_ref().filter(|_| publish == Publish::Static);
        rk.args(rk_args(dir, stat.map(|(ip, p)| (ip.as_str(), *p)), &confined)).kill_on_drop(true);
        cmd = rk;
    } else {
        cmd = Command::new(&confined[0]);
        cmd.args(&confined[1..]).kill_on_drop(true);
    }
    // Its own cgroup, so memory pressure takes this VM and not kiln with every other job.
    cmd = crate::resil::in_scope(cmd, id, mem_mb).await;
    cmd.kill_on_drop(true);
    no_secrets(&mut cmd);
    // Out of kiln's process group: a Ctrl-C at a foreground `kiln serve` reaches kiln only,
    // which then gives the job its stop grace. Kills target the child's pid, never a group.
    cmd.process_group(0);
    if !crate::confine::ENFORCED.load(std::sync::atomic::Ordering::Relaxed) {
        note(app, id, "QEMU runs unconfined: no Landlock on this host (see Diagnostics)");
    }
    let console = tokio::fs::File::create(dir.join("console.log")).await?;
    if filtered {
        cmd.stderr(Stdio::piped());
    } else {
        cmd.stderr(console.into_std().await);
    }
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped());
    let steps = tokio::fs::File::create(dir.join("steps.log")).await?;
    let mut child =
        cmd.spawn().with_context(|| if filtered { "spawning rootlesskit".into() } else { format!("spawning {}", GUEST.qemu) })?;
    update(app, id, |v| v.pid = child.id());
    if let Some(err) = child.stderr.take() {
        // rootlesskit warns on every start that we keep host loopback; we do on purpose
        // (the mirror), and nft blocks every other loopback port. Keep the rest.
        let mut out = tokio::fs::OpenOptions::new().append(true).open(dir.join("console.log")).await?;
        tokio::spawn(async move {
            let mut lines = BufReader::new(err).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                if !l.contains("--disable-host-loopback is highly recommended") {
                    let _ = out.write_all(format!("{l}\n").as_bytes()).await;
                }
            }
        });
    }

    tokio::spawn(copy_steps(q.join("steps.sock"), steps));
    let mut log = tokio::fs::OpenOptions::new().append(true).open(dir.join("console.log")).await?;
    let mut stdin = child.stdin.take();
    let mut lines = BufReader::new(child.stdout.take().unwrap());
    let mut buf = Vec::new();
    let (mut first, mut logged, mut decided, mut cont) = (true, 0, false, false);
    // Only the guest's positive `kiln: cache scrub ok` lets a cache overlay be committed.
    let mut scrub_ok = false;
    // Gitea: the runner is unregistered and never exits by itself; the console said so.
    let mut dropped = false;
    // A job is root in its VM and can write anything to the console, so console lines
    // may shape the timeline but never extend the VM's life past this hard cap.
    let hard_cap = start_cap(&cfg, v.warm);
    // Verdicts of the host gate (gated forges only), written to the guest from this loop.
    let (verdicts, mut verdict_rx) = tokio::sync::mpsc::channel::<(String, crate::forge::Verdict)>(1);
    loop {
        // Idle VMs are reaped quickly; busy ones get the full job timeout.
        let v = update(app, id, |_| {}).context("vm vanished")?;
        let deadline = match (v.state, v.busy_since) {
            // The guest powers itself off at hold end; this is only the safety net.
            (State::Held, _) => v.hold_until.unwrap_or_else(now) + 60,
            (_, Some(t)) => t + cfg.job_timeout_mins * 60,
            // ponytail: an online warm VM waits warm_recycle_mins + 5 for the reaper's recycle first.
            _ if v.warm && v.online_at.is_some() => v.started + (cfg.warm_recycle_mins + 5) * 60,
            _ => v.started + cfg.idle_timeout_mins * 60,
        }
        .min(v.started + hard_cap);
        let left = Duration::from_secs(deadline.saturating_sub(now()));
        // `buf` is not cleared here: a line another branch cut off (cancelled mid-line) keeps its bytes in it, and the
        // next read appends the rest, so its tail is never parsed as a whole line.
        tokio::select! {
            r = read_capped(&mut lines, &mut buf) => {
                if r? == 0 {
                    break; // guest powered off, QEMU closed stdout
                }
                let buf = std::mem::take(&mut buf);
                if first {
                    // QEMU read the secret files at start, before the guest printed anything.
                    first = false;
                    for i in 0..MAX_SECRET_LINES {
                        let _ = tokio::fs::remove_file(q.join(secret_file(i))).await;
                    }
                    let _ = tokio::fs::remove_file(q.join("ssh")).await;
                }
                if logged < LOG_CAP {
                    log.write_all(&buf).await?;
                    logged += buf.len();
                }
                // A line cut at LINE_CAP and its remainder are never parsed: no marker hides in them.
                let was_cont = std::mem::replace(&mut cont, buf.len() as u64 >= LINE_CAP && !buf.ends_with(b"\n"));
                if was_cont || cont {
                    continue;
                }
                let text = String::from_utf8_lossy(&buf);
                observe(app, id, forge.kind(), &text);
                let parsed = if forge.gated() { crate::forge::console::parse_line(forge.kind(), &text) } else { None };
                match parsed {
                    // The guest's exec gate died before the verdict: nothing can be trusted to hold, end the VM now.
                    Some(crate::forge::console::Line::GateDead) => {
                        if let Some(v) = update(app, id, gate_died) {
                            persist(app, &v);
                        }
                        child.kill().await.ok();
                        return Ok(State::Killed);
                    }
                    // The server dropped this runner and the daemon would retry forever: stop waiting.
                    Some(crate::forge::console::Line::Unregistered) => {
                        dropped = true;
                        break;
                    }
                    _ => {}
                }
                if let Some(crate::forge::console::Line::JobStart(jid)) = parsed {
                    let mut b = Bound::Repeat;
                    if let Some(v) = update(app, id, |v| b = bind_job_id(v, &jid)) {
                        persist(app, &v);
                    }
                    match b {
                        Bound::Repeat => {}
                        Bound::Second => {
                            child.kill().await.ok();
                            return Ok(State::Killed);
                        }
                        Bound::First => {
                            let (forge, rr, tx) = (forge.clone(), rr.clone(), verdicts.clone());
                            tokio::spawn(async move {
                                let vd = crate::forge::gate(&jid, crate::forge::GATE_TIMEOUT, forge.pause(&rr, runner_id), forge.verdict_facts(&rr, &jid, runner_id)).await;
                                let _ = tx.send((jid, vd)).await;
                            });
                        }
                    }
                }
                // The guest's login-token scrub of the cache disk failed: the overlay must not be committed for later jobs.
                scrub_ok |= crate::forge::console::is_scrub_ok(&text);
                if crate::forge::console::is_scrub_failed(&text)
                    && let Some(v) = update(app, id, scrub_failed)
                {
                    persist(app, &v);
                }
                if crate::forge::console::is_decide(&text) && !std::mem::replace(&mut decided, true) {
                    let mut v = update(app, id, |_| {}).context("vm vanished")?;
                    // A gated forge prints no result: ask the API once, bounded (the guest waits 20 s). Unknown means release.
                    if let Some(r) = api_result(app, id, &forge, &rr, &v, Duration::from_secs(10)).await {
                        v = r;
                    }
                    let max_vms = app.cfg().max_vms;
                    let held = app.vms.lock().unwrap().iter().filter(|v| v.state == State::Held).count();
                    let mut hold = decide(cfg.debug_hold_mins, ssh_host.is_some(), v.job.is_some(), v.result.as_deref());
                    // Checked again when granting; this skips publishing a port for nothing.
                    if hold.is_some() && !hold_room(held, max_vms) {
                        note(app, id, NO_ROOM);
                        hold = None;
                    }
                    if let (Some(_), Some((ip, port))) = (hold, &ssh_host)
                        && let Err(e) = publish_ssh(dir, publish, ip, *port).await
                    {
                        // No way in after all: a hold nobody can reach is just a leak.
                        note(app, id, &format!("ssh forward failed, VM released instead of held: {e:#}"));
                        hold = None;
                    }
                    if let (Some(secs), Some((ip, port))) = (hold, &ssh_host) {
                        // Count and grant under one lock: two verdicts at once cannot both take the last free slot.
                        let v = {
                            let mut vms = app.vms.lock().unwrap();
                            let n = vms.iter().filter(|v| v.state == State::Held).count();
                            let room = hold_room(n, max_vms);
                            vms.iter_mut().find(|v| v.id == id).map(|v| {
                                if room {
                                    v.state = State::Held;
                                    v.hold_until = Some(now() + secs);
                                    v.ssh = Some(format!("ssh -p {port} runner@{ip}"));
                                    v.ssh_port = Some(*port);
                                } else {
                                    v.note = Some(NO_ROOM.into());
                                }
                                v.clone()
                            })
                        };
                        if let Some(v) = v {
                            persist(app, &v);
                            if v.state != State::Held {
                                hold = None;
                            }
                        }
                    }
                    send(&mut stdin, &decide_msg(hold)).await;
                }
            }
            Some((jid, vd)) = verdict_rx.recv() => {
                send(&mut stdin, &vd.line(&jid)).await;
                let refuse = vd.v == crate::forge::Call::Refuse;
                if let Some(v) = update(app, id, |v| apply_verdict(v, &jid, &vd)) {
                    persist(app, &v);
                }
                if refuse {
                    // The guest fails the job cleanly (kiln-exec exits 1) so the forge shows why; no job
                    // code can run before an `ok`, so waiting is safe. Bounded, then killed.
                    let _ = tokio::time::timeout(REFUSE_GRACE, child.wait()).await;
                    child.kill().await.ok();
                    return Ok(State::Killed);
                }
            }
            _ = release.notified() => send(&mut stdin, "release\n").await,
            _ = kill.notified() => {
                if update(app, id, |_| {}).is_some_and(|v| v.state == State::Held) {
                    // Ask nicely so the guest powers off cleanly; QEMU dies anyway after 5s.
                    send(&mut stdin, "release\n").await;
                    let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
                }
                child.kill().await.ok();
                kill_note(app, id);
                return Ok(State::Killed);
            }
            _ = tokio::time::sleep(left) => {
                child.kill().await.ok();
                // Silent until the deadline with a job started and no verdict: the same gate death.
                if forge.gated() && let Some(v) = update(app, id, |v| if verdictless(v) { gate_died(v) }) {
                    persist(app, &v);
                }
                if v.state == State::Held {
                    note(app, id, hold_expired_note(v.note.as_deref()));
                    return Ok(State::Killed);
                } else if v.busy_since.is_some() {
                    note(app, id, &format!("job timeout after {} min (kiln's job_timeout_mins){}", cfg.job_timeout_mins, crate::wfscan::asked_note(app, &v.repo, v.job.as_deref())));
                    return Ok(State::Killed);
                } else if v.online_at.is_some() {
                    note(app, id, "idle timeout: no job arrived");
                    return Ok(State::Killed);
                }
                note(app, id, "boot timeout: runner never came online");
                return Ok(State::Failed);
            }
        }
    }
    // A job that ran but whose guest never proved the token scrub (a failure, a lost line, a guest that died first)
    // leaves an overlay that must not be committed.
    if !scrub_ok && let Some(v) = update(app, id, unscrubbed) {
        persist(app, &v);
    }
    // A gated VM that ends between its job start and its verdict is a gate death, whether or not `kiln.gate=dead` made it
    // to the console (the guest powers off right after printing it); the line is only a hint.
    let mut lost = false;
    if forge.gated()
        && let Some(v) = update(app, id, |v| {
            if verdictless(v) {
                gate_died(v);
                lost = true;
            }
        })
        && lost
    {
        persist(app, &v);
        child.kill().await.ok();
        return Ok(State::Killed);
    }
    if dropped {
        child.kill().await.ok();
    }
    let status = child.wait().await?;
    if !status.success() && !dropped {
        use std::os::unix::process::ExitStatusExt;
        if let Ok(c) = tokio::fs::read_to_string(dir.join("console.log")).await
            && crate::resil::io_uring_exhausted(&c)
        {
            bail!("qemu: {}", crate::resil::IO_URING_FAIL);
        }
        if crate::resil::looks_oom_killed(status.code(), status.signal()) {
            note(app, id, crate::resil::OOM_NOTE);
            return Ok(State::Killed);
        }
        bail!("qemu exited with {status}; see console log");
    }
    let mut v = update(app, id, |_| {}).context("vm vanished")?;
    // GitLab never prints a result the host may believe: ask the job API (see `api_result`).
    if let Some(r) = api_result(app, id, &forge, &rr, &v, Duration::from_secs(60)).await {
        v = r;
    }
    if v.result.is_none() {
        let (state, why) = exit_without_result(v.online_at.is_some(), v.job.is_some());
        note(app, id, why);
        return Ok(state);
    }
    Ok(State::Done)
}

/// GitLab and Gitea: the result of the one job the console bound, from the job API, on a runner that started
/// exactly one, with a recorded ok or cold verdict for that id. Stored on the record and
/// returned; None when not applicable, unknown, or the API failed or took longer than `limit` (fail closed:
/// no result means no debug hold).
async fn api_result(app: &App, id: &str, forge: &crate::forge::Forge, rr: &RepoRef, v: &Vm, limit: Duration) -> Option<Vm> {
    if v.result.is_some() || !forge.gated() || v.starts != 1 {
        return None;
    }
    let (jid, rid) = (v.job_id.clone()?, v.runner_id?);
    if !v.verdict.as_ref().is_some_and(|(c, j)| *j == jid && (c == "ok" || c == "cold")) {
        return None;
    }
    match tokio::time::timeout(limit, forge.job_result(rr, &jid, rid)).await {
        Ok(Ok(Some(r))) => update(app, id, |v| {
            v.result = Some(r.into());
            v.done_at = Some(now());
        }),
        Ok(Ok(None)) => None,
        Ok(Err(e)) => {
            tracing::warn!("{id}: job result: {e:#}");
            None
        }
        Err(_) => {
            tracing::warn!("{id}: job result: no answer in {}s", limit.as_secs());
            None
        }
    }
}

async fn send(stdin: &mut Option<tokio::process::ChildStdin>, msg: &str) {
    if let Some(s) = stdin {
        let _ = s.write_all(msg.as_bytes()).await;
        let _ = s.flush().await;
    }
}

/// Seconds to hold the VM, if at all. Only a job that started and failed is worth
/// keeping, and only when there is a way in. A cancelled job (often `cancel-in-progress`
/// on a branch being pushed to) has nothing to inspect. "Abandoned" is the runner's
/// verdict when it lost the job. The guest asking early (no verdict yet) is answered
/// "release", so a job cannot force a hold by printing `kiln: decide` itself.
fn decide(hold_mins: u64, can_ssh: bool, job_started: bool, result: Option<&str>) -> Option<u64> {
    let failed = matches!(result, Some("Failed" | "Abandoned"));
    (hold_mins > 0 && can_ssh && job_started && failed).then_some(hold_mins * 60)
}

/// One more hold leaves a slot free: at most `max_vms - 1` VMs are held, so holds can
/// slow the queue but never stop it. With `max_vms` 1, nothing is held.
fn hold_room(held: usize, max_vms: usize) -> bool {
    held + 1 < max_vms
}

/// The hold to end early for a queued job: the one expiring first. A hold already
/// released (its `hold_until` passed) is powering off and is not picked again.
fn oldest_hold(vms: &[Vm], t: u64) -> Option<String> {
    vms.iter().filter(|v| v.state == State::Held && v.hold_until.is_some_and(|u| u > t)).min_by_key(|v| v.hold_until).map(|v| v.id.clone())
}

/// The hold to end for `waiting` queued jobs that found no free slot, if any. A released
/// hold stays Held until its guest powers off (up to the 60 s safety net): it is a slot
/// on its way, so each waiting job ends at most one hold, however many ticks pass.
fn hold_to_release(vms: &[Vm], t: u64, waiting: usize) -> Option<String> {
    let releasing = vms.iter().filter(|v| v.state == State::Held && v.hold_until.is_some_and(|u| u <= t)).count();
    if waiting > releasing { oldest_hold(vms, t) } else { None }
}

/// Ends the oldest debug hold if `waiting` queued jobs need more slots than holds already
/// on their way out. Returns true if one was.
pub fn release_oldest_hold(app: &App, waiting: usize) -> bool {
    let id = hold_to_release(&app.vms.lock().unwrap(), now(), waiting);
    id.is_some_and(|id| release_hold(app, &id, Some(EARLY_RELEASE)))
}

/// Ends a hold now: the guest is told to power off, and `hold_until` = now puts the run
/// loop's 60 s safety net on a guest that ignores it. Returns false if `id` is not held.
pub fn release_hold(app: &App, id: &str, why: Option<&str>) -> bool {
    let v = {
        let mut vms = app.vms.lock().unwrap();
        let Some(v) = vms.iter_mut().find(|v| v.id == id && v.state == State::Held) else { return false };
        end_hold(v, now(), why);
        v.clone()
    };
    persist(app, &v);
    tracing::info!("{}: {}", v.id, why.unwrap_or("hold released"));
    if let Some(n) = app.releases.lock().unwrap().get(&v.id) {
        n.notify_one();
    }
    true
}

fn end_hold(v: &mut Vm, t: u64, why: Option<&str>) {
    v.hold_until = Some(v.hold_until.map_or(t, |u| u.min(t)));
    if let Some(w) = why {
        v.note = Some(w.into());
    }
}

/// The note of a hold the safety net killed: an early release keeps saying why it ended.
fn hold_expired_note(note: Option<&str>) -> &str {
    match note {
        Some(EARLY_RELEASE) => EARLY_RELEASE,
        _ => "debug hold expired",
    }
}

const EARLY_RELEASE: &str = "hold released early: a queued job needed the slot";

/// How a held VM's SSH port reaches the host.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Publish {
    /// Open egress: `hostfwd_add` through the QEMU monitor.
    Monitor,
    /// Filtered: `rootlessctl add-ports` on the rootlesskit API.
    Rootless,
    /// Filtered without rootlessctl: `-p` at launch, so the port is open for the whole VM life.
    Static,
}

/// Open the SSH port on the host; Err = hold is pointless.
async fn publish_ssh(dir: &Path, how: Publish, ip: &str, port: u16) -> Result<()> {
    match how {
        Publish::Static => Ok(()),
        Publish::Rootless => {
            let o = Command::new("rootlessctl")
                .arg("--socket")
                .arg(rk_dir(dir).join("api.sock"))
                .arg("add-ports")
                .arg(format!("{ip}:{port}:127.0.0.1:{port}/tcp"))
                .output()
                .await
                .context("rootlessctl")?;
            if !o.status.success() {
                bail!("rootlessctl: {}", String::from_utf8_lossy(&o.stderr).trim());
            }
            Ok(())
        }
        Publish::Monitor => {
            let mut s = connect_own(&qemu_dir(dir).join("mon.sock")).await.context("qemu monitor")?;
            s.write_all(format!("hostfwd_add n0 tcp:{ip}:{port}-:22\n").as_bytes()).await?;
            // HMP is silent on success and prints the error otherwise; wait briefly for either.
            let mut out = Vec::new();
            let _ = tokio::time::timeout(Duration::from_secs(1), async {
                let mut b = [0u8; 512];
                while let Ok(n) = s.read(&mut b).await {
                    if n == 0 || out.len() > 4096 {
                        break;
                    }
                    out.extend_from_slice(&b[..n]);
                }
            })
            .await;
            let out = String::from_utf8_lossy(&out);
            if hmp_failed(&out) {
                bail!(
                    "hostfwd_add: {}",
                    out.lines().rev().find(|l| l.contains("Could not") || l.contains("rror")).unwrap_or("failed").trim()
                );
            }
            Ok(())
        }
    }
}

/// One line, at most LINE_CAP bytes (0 = EOF; hitting the cap returns >0 without a newline).
async fn read_capped(r: &mut (impl AsyncBufReadExt + Unpin), buf: &mut Vec<u8>) -> std::io::Result<usize> {
    r.take(LINE_CAP).read_until(b'\n', buf).await
}

fn hmp_failed(out: &str) -> bool {
    out.contains("Could not") || out.contains("rror")
}

/// Connect to a socket QEMU made in its `q/` directory. The confined QEMU can write there, so
/// the path could be a symlink to another VM's monitor: open it without following links, check
/// it is a socket, and connect through that very inode (`/proc/self/fd/N`), so no swap can race.
#[cfg(target_os = "linux")]
async fn connect_own(p: &Path) -> std::io::Result<tokio::net::UnixStream> {
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
    use std::os::unix::io::AsRawFd;
    let f = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_PATH | libc::O_NOFOLLOW).open(p)?;
    if !f.metadata()?.file_type().is_socket() {
        return Err(std::io::Error::other(format!("{} is not a socket", p.display())));
    }
    let s = tokio::net::UnixStream::connect(format!("/proc/self/fd/{}", f.as_raw_fd())).await;
    drop(f);
    s
}

/// macOS has no O_PATH or /proc, and QEMU is not confined there (no Landlock), so it could
/// do worse than plant a symlink: refuse one anyway, then connect by path.
#[cfg(not(target_os = "linux"))]
async fn connect_own(p: &Path) -> std::io::Result<tokio::net::UnixStream> {
    use std::os::unix::fs::FileTypeExt;
    if !std::fs::symlink_metadata(p)?.file_type().is_socket() {
        return Err(std::io::Error::other(format!("{} is not a socket", p.display())));
    }
    tokio::net::UnixStream::connect(p).await
}

/// Copy the guest's steps channel (ttyS1, or a virtio-serial port on arm64; QEMU serves it
/// on a unix socket) into steps.log, capped like console.log. Reads in 64 KiB chunks, so a flood costs disk up to LOG_CAP and no memory.
async fn copy_steps(sock: PathBuf, mut out: tokio::fs::File) {
    let mut s = None;
    // QEMU creates the socket at start; in filtered mode that is after rootlesskit's setup.
    for _ in 0..100 {
        if let Ok(c) = connect_own(&sock).await {
            s = Some(c);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let Some(mut s) = s else { return };
    let (mut buf, mut logged) = (vec![0u8; 64 << 10], 0);
    while let Ok(n @ 1..) = s.read(&mut buf).await {
        let k = room(logged, n);
        if k > 0 && out.write_all(&buf[..k]).await.is_err() {
            return;
        }
        logged += k;
    }
}

/// How many of `n` new bytes still fit under LOG_CAP.
fn room(logged: usize, n: usize) -> usize {
    n.min(LOG_CAP.saturating_sub(logged))
}

fn decide_msg(hold: Option<u64>) -> String {
    hold.map_or("release\n".into(), |s| format!("hold {s}\n"))
}

/// First free port of 2200..2300 that no active VM owns and the host can bind.
fn alloc_port(used: &[u16], bindable: impl Fn(u16) -> bool) -> Option<u16> {
    (2200..2300).find(|p| !used.contains(p) && bindable(*p))
}

/// Reserve a port for `id` under the `vms` lock, so concurrent launches get different ones.
fn pick_port(app: &App, id: &str, ip: &str) -> Option<u16> {
    let mut vms = app.vms.lock().unwrap();
    let used: Vec<u16> = vms.iter().filter(|v| v.state.is_active()).filter_map(|v| v.ssh_port).collect();
    let port = alloc_port(&used, |p| std::net::TcpListener::bind((ip, p)).is_ok())?;
    // Not Held yet, but taken: a later launch must not pick it.
    vms.iter_mut().find(|v| v.id == id)?.ssh_port = Some(port);
    Some(port)
}

/// The tailnet IP, so held VMs are not reachable from the LAN; loopback if unknown.
async fn bind_ip() -> String {
    tailnet_ip().await.unwrap_or("127.0.0.1".into())
}

async fn tailnet_ip() -> Option<String> {
    let out = output(platform::tailscale(), &["ip", "-4"]).await.unwrap_or_default();
    out.lines().next().map(str::trim).filter(|l| l.parse::<std::net::Ipv4Addr>().is_ok()).map(String::from)
}

/// Public keys only, but a guest-side authorized_keys line: one line, known type.
pub fn valid_ssh_key(k: &str) -> bool {
    let k = k.trim();
    ["ssh-", "ecdsa-", "sk-"].iter().any(|p| k.starts_with(p)) && k.contains(' ') && !k.chars().any(|c| c.is_control())
}

/// Standard base64; the guest decodes with `base64 -d`. (No crate for 10 lines.)
pub fn b64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    data.chunks(3)
        .flat_map(|c| {
            let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
            (0..4).map(move |i| if i <= c.len() { T[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' })
        })
        .collect()
}

// ---------------------------------------------------------------- repo cache
//
// Trusted writer, throwaway readers: every job VM gets a private qcow2 overlay
// of its repo's cache disk, so any job starts warm. Only a successful `push`
// to the default branch (or a configured cache branch) may merge its overlay back, so PRs and other branches
// read the cache but can never poison it (GitHub's branch-scope rule for
// actions/cache, kept on a disk).

pub fn cache_file(data: &Path, repo: &str) -> PathBuf {
    let stem = crate::forge::RepoRef::parse(repo).map_or_else(|_| repo.to_ascii_lowercase().replace('/', "__"), |r| r.cache_stem());
    data.join("cache").join(format!("{stem}.qcow2"))
}

/// Deletes every cache disk and parked overlay of a forge (`{id}~*`), for a removed or re-added id.
pub fn drop_forge_caches(data: &Path, id: &crate::forge::ForgeId) -> Result<()> {
    let prefix = format!("{}~", id.as_str());
    for e in std::fs::read_dir(data.join("cache")).into_iter().flatten().flatten() {
        if e.file_name().to_string_lossy().starts_with(&prefix) {
            std::fs::remove_file(e.path()).with_context(|| format!("deleting {}", e.path().display()))?;
        }
    }
    Ok(())
}

/// Bytes actually allocated (like `du`), not the virtual size.
fn disk_bytes(p: &Path) -> u64 {
    std::fs::metadata(p).map_or(0, |m| m.blocks() * 512)
}

/// Over 1.2x the configured size: reset instead of growing forever.
fn cache_too_big(bytes: u64, gb: u32) -> bool {
    bytes > gb as u64 * (6u64 << 30) / 5
}

pub fn cache_dir_mb(data: &Path) -> u64 {
    let d = std::fs::read_dir(data.join("cache")).into_iter().flatten().flatten();
    d.map(|e| disk_bytes(&e.path())).sum::<u64>() >> 20
}

/// `caches` of /api/state: {"o/n": {"size_mb", "updated"}} for repos that have one.
/// A stat per repo, so no throttling needed.
pub fn cache_stats(data: &Path, repos: &[String]) -> serde_json::Value {
    let mut m = serde_json::Map::new();
    for r in repos {
        let Ok(md) = std::fs::metadata(cache_file(data, r)) else { continue };
        m.insert(r.clone(), serde_json::json!({ "size_mb": (md.blocks() * 512) >> 20, "updated": u64::try_from(md.mtime()).ok() }));
    }
    m.into()
}

/// `gha_caches` of /api/state: the Actions cache's total bytes and {"o/n": {"entries", "bytes"}} per configured repo.
/// The store is walked at most once a minute (`ghacache::usage`).
pub fn gha_stats(app: &App) -> serde_json::Value {
    let cfg = app.cfg();
    let (bytes, per) = crate::ghacache::usage(&app.data.join("gha-cache"));
    let mut repos = serde_json::Map::new();
    for r in app.all_repos() {
        if let Some((n, b)) = per.get(&repo_identity(&cfg, &r)) {
            repos.insert(r, serde_json::json!({ "entries": n, "bytes": b }));
        }
    }
    serde_json::json!({ "bytes": bytes, "repos": repos })
}

/// Job id from `https://github.com/o/n/actions/runs/1/job/2`.
fn job_id(url: &str) -> Option<u64> {
    url.rsplit_once("/job/")?.1.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
}

/// Run id from `https://github.com/o/n/actions/runs/1/job/2`.
fn run_id(url: &str) -> Option<u64> {
    url.split_once("/actions/runs/")?.1.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
}

/// May this job's cache overlay be committed? Err = the reason it is not.
/// `trust` is (event, head branch, default branch, GitHub's job conclusion), or why it is
/// unknown. The console's result alone (the job controls it) never earns a commit.
/// `writers` are extra branches allowed to save besides the default.
fn cache_verdict(cache_on: bool, succeeded: bool, writers: &[String], trust: Result<(&str, &str, &str, &str), &str>) -> Result<(), String> {
    if !cache_on {
        return Err("cache disabled".into());
    }
    if !succeeded {
        return Err("job did not succeed".into());
    }
    let (event, branch, default, conclusion) = trust.map_err(|e| format!("could not verify the trigger ({e})"))?;
    if conclusion != "success" {
        return Err(format!("GitHub reports the job as {conclusion}"));
    }
    if event != "push" {
        return Err(format!("{event} event"));
    }
    if branch != default && !writers.iter().any(|w| w == branch) {
        let also = if writers.is_empty() { String::new() } else { format!(" or a cache branch ({})", writers.join(", ")) };
        return Err(format!("branch {branch} is not the default ({default}){also}"));
    }
    Ok(())
}

/// A trusted overlay parked until the repo's other jobs stop reading the cache.
fn pending_file(data: &Path, repo: &str) -> PathBuf {
    // "+" cannot be in a repo name, so repo `x` never parks onto the cache file of a repo `x.pending`.
    let c = cache_file(data, repo);
    c.with_file_name(format!("{}+pending.qcow2", c.file_stem().unwrap_or_default().to_string_lossy()))
}

async fn qemu_img(app: &App, args: &[&str]) -> Result<()> {
    let out = Command::new(&app.qemu_img).args(args).output().await.context("qemu-img")?;
    if !out.status.success() {
        bail!("qemu-img {}: {}", args[0], String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// Attach point for a job: flag the VM as a reader (under the `vms` lock, so a
/// commit or clear can't slip in), create the repo cache if missing, then the overlay.
async fn setup_cache(app: &App, id: &str, repo: &str, dir: &Path, gb: u32) -> Option<PathBuf> {
    static INIT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let key = repo.to_ascii_lowercase();
    {
        let mut vms = app.vms.lock().unwrap();
        let busy = app.committing.lock().unwrap().contains(&key);
        let v = vms.iter_mut().find(|v| v.id == id)?;
        if busy {
            v.cache_note = Some("cache busy (another job is saving it): this job runs cold".into());
            return None;
        }
        v.cache = CacheUse::Read;
    }
    let (backing, ov) = (cache_file(&app.data, repo), qemu_dir(dir).join("cache.qcow2"));
    let made = async {
        let _g = INIT.lock().await;
        if !backing.exists() {
            tokio::fs::create_dir_all(backing.parent().unwrap()).await?;
            // Unformatted: the guest runs mkfs on first use.
            qemu_img(app, &["create", "-q", "-f", "qcow2", &backing.display().to_string(), &format!("{gb}G")]).await?;
        }
        qemu_img(app, &["create", "-q", "-f", "qcow2", "-F", "qcow2", "-b", &backing.display().to_string(), &ov.display().to_string()])
            .await
    }
    .await;
    match made {
        Ok(()) => Some(ov),
        Err(e) => {
            tracing::warn!("{id}: cache: {e:#}");
            update(app, id, |v| {
                v.cache = CacheUse::None;
                v.cache_note = Some(format!("cache unavailable: {e:#}"));
            });
            None
        }
    }
}

/// After QEMU exited: commit the overlay into the repo cache if the job earned
/// it, else just drop it. The Actions cache entries the VM staged follow the same verdict: promoted when the
/// overlay would commit, deleted otherwise. Every VM end goes through here (`launch`, `io_uring_hit`).
async fn finish_cache(app: &App, id: &str, repo: &str, dir: &Path, done: bool) {
    let verdict = finish_cache_disk(app, id, repo, dir, done).await;
    gha_settle(app, id, verdict).await;
}

/// Promote or discard what VM `id` staged in the Actions cache, and record the outcome on the VM.
async fn gha_settle(app: &App, id: &str, verdict: Result<(), String>) {
    let (root, budget, vm) = (app.data.join("gha-cache"), app.cfg().gha_cache_gb << 30, id.to_string());
    let (restored, saved) = crate::ghacache::take_stats(id);
    // The filesystem work (moving, deleting, sizing entries) stays off the async runtime.
    let settled = tokio::task::spawn_blocking(move || match verdict {
        Ok(()) => match crate::ghacache::promote(&root, &vm, budget) {
            Ok((ok, dropped)) => ("promoted", format!("{ok} promoted, {dropped} dropped")),
            Err(e) => {
                tracing::warn!("{vm}: actions cache promotion failed: {e:#}");
                crate::ghacache::discard(&root, &vm);
                ("discarded", format!("promotion failed: {e}"))
            }
        },
        Err(why) => {
            crate::ghacache::discard(&root, &vm);
            ("discarded", why)
        }
    })
    .await;
    let (outcome, reason) = settled.unwrap_or(("discarded", "the settle task failed".into()));
    if restored + saved > 0 {
        update(app, id, |v| v.gha = Some(GhaUse { restored, saved, outcome: outcome.into(), reason }));
    }
}

/// The cache disk's half of `finish_cache`. Ok = the job earned the commit (and so the Actions cache promotion).
async fn finish_cache_disk(app: &App, id: &str, repo: &str, dir: &Path, done: bool) -> Result<(), String> {
    let ov = qemu_dir(dir).join("cache.qcow2");
    let Some(v) = update(app, id, |_| {}) else { return Err("VM gone".into()) };
    if v.cache != CacheUse::Read {
        let _ = tokio::fs::remove_file(&ov).await;
        return Err("no cache disk was attached".into());
    }
    // The disk's mtime is what Settings › Cache shows as "last used".
    if v.starts > 0
        && let Ok(f) = std::fs::OpenOptions::new().write(true).open(cache_file(&app.data, repo))
    {
        let _ = f.set_modified(std::time::SystemTime::now());
    }
    let cfg = app.cfg();
    let writers = cfg.cache_branches(repo);
    let succeeded = done && v.result.as_deref() == Some("Succeeded");
    // Fail closed on console evidence alone (no API poll): exactly one job start, and a bound id.
    let gated = forge_for(app, repo).is_ok_and(|(f, _)| f.gated());
    // A gated forge also needs the host's own ok for exactly the bound job: no verdict recorded (the gate never ran,
    // a restart) means no commit, whatever the guest did.
    let verdict_ok = v.job_id.as_ref().is_some_and(|j| v.verdict.as_ref().is_some_and(|(c, vj)| c == "ok" && vj == j));
    let console = match (v.starts, v.job_id.is_some() || v.job_url.is_some()) {
        (1, true) if gated && !verdict_ok => Err("the host recorded no ok verdict for this job"),
        (1, true) => Ok(()),
        (0, _) => Err("the console showed no job start"),
        (1, false) => Err("a job started but no job id is bound"),
        _ => Err("more than one job started on this runner"),
    };
    let trust = if succeeded && cfg.cache && console.is_ok() {
        // Records from before `job_id` carry only the job page.
        // A gated forge's id is the console's alone: the API-sourced job page never stands in for it.
        match v.job_id.clone().or_else(|| v.job_url.as_deref().filter(|_| !gated).and_then(job_id).map(|j| j.to_string())) {
            Some(id) => match forge_for(app, repo) {
                Ok((f, repo)) => f.cache_trust(&JobRef { repo, id }, &writers).await.map_err(|e| format!("{e:#}")),
                Err(e) => Err(format!("{e:#}")),
            },
            None => Err("no job page".into()),
        }
    } else {
        Err(String::new())
    };
    let t = trust.as_ref().map(|(a, b, c, d)| (a.as_str(), b.as_str(), c.as_str(), d.as_str())).map_err(String::as_str);
    // The plain reasons (no job, a failed job) come before the console evidence, so a reaped warm
    // VM says "no job ran", not "the console showed no job start".
    let verdict = if v.job.is_none() {
        Err("no job ran".to_string())
    } else if !succeeded {
        cache_verdict(cfg.cache, succeeded, &writers, t)
    } else if let Err(why) = console {
        Err(why.to_string())
    } else {
        cache_verdict(cfg.cache, succeeded, &writers, t)
    };
    // cache_trust awaited the forge: attach_jobs or the console may have flagged a second job
    // meanwhile. Re-read and refuse rather than commit on the stale snapshot.
    let verdict = match (verdict, update(app, id, |_| {})) {
        (Ok(()), Some(now)) if now.cache != CacheUse::Read || now.starts != v.starts => Err("a second job reached this runner".to_string()),
        (Ok(()), None) => Err("VM gone".to_string()),
        (verdict, _) => verdict,
    };
    // The overlay file was QEMU's to write: its header (backing file, external data file) is
    // the job's if QEMU was ever compromised, and `qemu-img commit` writes wherever it points.
    let verdict = match verdict {
        Ok(()) => overlay_header(app, &ov, &cache_file(&app.data, repo)).await,
        e => e,
    };
    let mut earned = verdict.clone();
    let (state, note) = match verdict {
        Err(why) => {
            let _ = tokio::fs::remove_file(&ov).await;
            (CacheUse::Discarded, Some(format!("cache not saved: {why}")))
        }
        Ok(()) => {
            // Every overlay alive right now shares the same backing state (commits only happen
            // with no readers), so a newer trusted overlay simply supersedes a parked one.
            let pending = pending_file(&app.data, repo);
            match tokio::fs::rename(&ov, &pending).await {
                Ok(()) => match commit_pending(app, repo, id).await {
                    Some(r) => r,
                    None => (CacheUse::Committed, Some("cache queued: saved when this repo's other jobs finish".into())),
                },
                // Nothing was queued: say so, rather than promise a save that will never happen.
                Err(e) => {
                    let _ = tokio::fs::remove_file(&ov).await;
                    tracing::warn!("{repo}: cache overlay not queued: {e}");
                    app.notice(&format!("cache:{}", repo.to_ascii_lowercase()), "cache", format!("cache not saved for {repo}: {e}"));
                    earned = Err(format!("could not queue the overlay: {e}"));
                    (CacheUse::Discarded, Some(format!("cache not saved: could not queue the overlay: {e}")))
                }
            }
        }
    };
    update(app, id, |v| {
        v.cache = state;
        v.cache_note = note;
    });
    // This VM may have been the last reader holding up an earlier job's parked commit.
    if let Some((_, Some(why))) = commit_pending(app, repo, id).await {
        tracing::info!("{repo}: parked cache commit: {why}");
    }
    earned
}

/// Commit the repo's parked trusted overlay if nothing else reads the cache.
/// None = nothing parked, or still readers (stays parked).
pub async fn commit_pending(app: &App, repo: &str, except: &str) -> Option<(CacheUse, Option<String>)> {
    let pending = pending_file(&app.data, repo);
    let key = repo.to_ascii_lowercase();
    {
        let vms = app.vms.lock().unwrap();
        let mut committing = app.committing.lock().unwrap();
        if !pending.exists() || cache_readers(&vms, repo, except) > 0 || committing.contains(&key) {
            return None;
        }
        committing.insert(key.clone());
    }
    let cfg = app.cfg();
    let backing = cache_file(&app.data, repo);
    let r = qemu_img(app, &["commit", "-q", &pending.display().to_string()]).await;
    // qemu-img takes the write lock before touching anything: a refusal means some QEMU
    // still has the cache open and nothing was written. Keep it parked; the tick retries.
    if let Err(e) = &r
        && is_lock_refusal(&format!("{e:#}"))
    {
        app.committing.lock().unwrap().remove(&key);
        return Some((CacheUse::Committed, Some("cache queued: still in use, saving shortly".into())));
    }
    if let Err(e) = tokio::fs::remove_file(&pending).await
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!("{repo}: parked cache overlay not removed: {e}");
    }
    let big = disk_bytes(&backing);
    let notice = format!("cache:{key}");
    let out = match r {
        Err(e) => {
            // A failed commit may leave the backing half-written: start over.
            let reset = reset_cache(app, repo, &backing).await;
            tracing::warn!("{repo}: cache commit failed, cache reset: {e:#}");
            // Surfaced until the next commit works.
            app.notice(&notice, "cache", format!("cache commit failed for {repo} (details in the VM's cache note and kiln's log)"));
            (CacheUse::Discarded, Some(format!("cache commit failed, cache reset: {e:#}{reset}")))
        }
        Ok(()) if cache_too_big(big, cfg.cache_gb_for(repo)) => {
            let gb = cfg.cache_gb_for(repo);
            let reset = reset_cache(app, repo, &backing).await;
            tracing::info!("cache for {repo} grew to {} MB, over {gb} GB x 1.2: reset", big >> 20);
            (CacheUse::Committed, Some(format!("cache saved, then reset: it grew past {} GB{reset}", gb as f64 * 1.2)))
        }
        Ok(()) => {
            app.clear_notice(&notice);
            (CacheUse::Committed, None)
        }
    };
    app.committing.lock().unwrap().remove(&key);
    Some(out)
}

/// Deletes a cache disk that must start over. A disk that stays (it may be half-written, and the next job would mount it)
/// is a health item for the repo and says so in the VM's note.
async fn reset_cache(app: &App, repo: &str, backing: &Path) -> String {
    match tokio::fs::remove_file(backing).await {
        Ok(()) => String::new(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            tracing::warn!("{repo}: cache disk not removed: {e}");
            app.notice(
                &format!("cache:{}", repo.to_ascii_lowercase()),
                "cache",
                format!("cache disk of {repo} could not be reset: {e}; clear it in the dashboard"),
            );
            format!(" (the cache disk could not be removed: {e})")
        }
    }
}

/// A parked cache commit nothing reads the cache for, waiting longer than this, is a health item: something else holds the
/// cache's lock (a stray QEMU) or every commit fails, and the repo's warm VMs wait for it.
const PARKED_ALERT_SECS: u64 = 15 * 60;

/// Raises or clears the health item for a repo's parked cache commit; called by the tick after it retries the commit.
pub fn check_parked(app: &App, repo: &str) {
    let key = format!("cache-parked:{}", repo.to_ascii_lowercase());
    let age = std::fs::metadata(pending_file(&app.data, repo))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .map_or(0, |d| d.as_secs());
    let readers = cache_readers(&app.vms.lock().unwrap(), repo, "");
    if age > PARKED_ALERT_SECS && readers == 0 {
        app.notice(
            &key,
            "cache",
            format!("cache save for {repo} has waited {} min: its lock is held by another process, or the commit keeps failing (warm VMs of the repo wait for it)", age / 60),
        );
    } else {
        app.clear_notice(&key);
    }
}

/// Is `ov` a plain qcow2 overlay of exactly `backing`? Err says why it may not be committed.
async fn overlay_header(app: &App, ov: &Path, backing: &Path) -> Result<(), String> {
    if !tokio::fs::symlink_metadata(ov).await.is_ok_and(|m| m.is_file()) {
        return Err("overlay is not a regular file".into());
    }
    let o = Command::new(&app.qemu_img)
        .args(["info", "--output=json", "-f", "qcow2"])
        .arg(ov)
        .output()
        .await
        .map_err(|e| format!("qemu-img: {e}"))?;
    let info: serde_json::Value = serde_json::from_slice(&o.stdout).map_err(|_| "unreadable overlay header".to_string())?;
    header_ok(&info, backing)
}

/// `qemu-img info --output=json` of an overlay: qcow2, backed by `backing` (as qcow2), no
/// external data file, not marked corrupt.
fn header_ok(info: &serde_json::Value, backing: &Path) -> Result<(), String> {
    let d = &info["format-specific"]["data"];
    if info["format"] != "qcow2" || info["format-specific"]["type"] != "qcow2" {
        return Err("overlay is not qcow2".into());
    }
    if info["backing-filename"].as_str() != backing.to_str() || info["backing-filename-format"] != "qcow2" {
        return Err(format!("overlay names another backing file ({})", info["backing-filename"]));
    }
    if !d["data-file"].is_null() || d["corrupt"] != false {
        return Err("overlay has an external data file or is corrupt".into());
    }
    Ok(())
}

fn is_lock_refusal(err: &str) -> bool {
    err.contains("Failed to get \"write\" lock") || err.contains("Failed to get shared \"write\" lock")
}

/// Active VMs of `repo` (other than `except`) with the cache attached.
fn cache_readers(vms: &[Vm], repo: &str, except: &str) -> usize {
    vms.iter().filter(|v| v.id != except && v.state.is_active() && v.cache == CacheUse::Read && v.repo.eq_ignore_ascii_case(repo)).count()
}

/// Dashboard "Clear": delete a repo's cache (recreated empty by the next job).
pub fn clear_cache(app: &App, repo: &str) -> Result<()> {
    if !app.all_repos().iter().any(|r| r.eq_ignore_ascii_case(repo)) {
        bail!("not a configured repo");
    }
    let root = app.data.join("gha-cache");
    {
        let vms = app.vms.lock().unwrap();
        if vms.iter().any(|v| v.state.is_active() && v.repo.eq_ignore_ascii_case(repo))
            || app.committing.lock().unwrap().contains(&repo.to_ascii_lowercase())
        {
            bail!("jobs of {repo} are running: clear the cache when they finish");
        }
        // A pending overlay left behind would be merged into the next cache: fail rather than clear half.
        match std::fs::remove_file(pending_file(&app.data, repo)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e).context("removing the pending cache overlay"),
            _ => {}
        }
        crate::ghacache::detach_repo(&root, &repo_identity(&app.cfg(), repo)).context("clearing the Actions cache")?;
        match std::fs::remove_file(cache_file(&app.data, repo)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    // A repo's entries can be hundreds of GB: deleted without holding the VM list.
    crate::ghacache::remove_detached(&root);
    Ok(())
}

// ---------------------------------------------------------------- Actions cache identity and policy

/// The canonical identity of a repo across forges: kind, host and full lowercase path. The Actions cache keys its
/// storage by the hash of this string and stores it in every entry, so no two repos can share or spoof a scope.
pub fn repo_identity(cfg: &crate::Config, repo: &str) -> String {
    let Ok(rr) = RepoRef::parse(repo) else { return format!("unparsed|{}", repo.to_ascii_lowercase()) };
    let fc = cfg.forges.iter().flatten().find(|f| f.id == rr.forge);
    // A forge removed while its VM runs must not fall back to github.com: `gl:acme/demo` is not GitHub's acme/demo.
    if fc.is_none() && rr.forge != crate::forge::ForgeId::github() {
        return format!("unparsed|{}", repo.to_ascii_lowercase());
    }
    let kind = fc.map_or(crate::forge::Kind::GitHub, |f| f.kind);
    let host = fc.and_then(|f| f.url.as_deref()).map_or("github.com".to_string(), |u| {
        reqwest::Url::parse(u)
            .ok()
            .and_then(|u| Some(format!("{}:{}", u.host_str()?, u.port_or_known_default()?)))
            .unwrap_or_else(|| u.to_ascii_lowercase())
    });
    format!("{}|{}|{}", format!("{kind:?}").to_ascii_lowercase(), host.to_ascii_lowercase(), rr.path.to_ascii_lowercase())
}

/// Per-VM policy of the Actions cache. Err = treat the caller as unidentified (proxied): the VM is not live, or the
/// request's JWT names another runner. `jwt_runner` is the unverified claim, a cross-check and never a scope.
fn gha_caller(cfg: &crate::Config, v: &Vm, image: Option<&str>, jwt_runner: Option<u64>) -> Result<crate::ghacache::Caller, &'static str> {
    if !matches!(v.state, State::Booting | State::Idle | State::Busy) {
        return Err("the VM is not live");
    }
    if jwt_runner.is_some_and(|r| Some(r) != v.runner_id) {
        return Err("the token names another runner");
    }
    // A cold run (tag, release, refusal) had its cache disk discarded and sets its own URL: the host serves it no local cache either.
    let cold = v.cache == CacheUse::Discarded || v.verdict.as_ref().is_some_and(|(c, _)| c != "ok");
    let local = cfg.gha_cache && cfg.cache && image == Some("patched") && !cold;
    // Only a job whose saves can be promoted may stage: one with the cache disk attached (promotion goes with the
    // disk's verdict), and not a pull request or another non-push run, whose saves would only take staging quota.
    let promotable = v.cache == CacheUse::Read && v.run.as_ref().is_none_or(|r| r.event == "push");
    Ok(crate::ghacache::Caller { vm_id: v.id.clone(), repo: repo_identity(cfg, &v.repo), local, can_write: local && promotable })
}

/// The listener's resolver: peer socket -> VM through the kernel, then the VM's policy. `server`: the listener's address.
pub fn gha_resolver(app: Arc<App>, server: std::net::SocketAddr) -> crate::ghacache::Resolver {
    gha_resolver_with(app, server, crate::resil::scopes_ok)
}

fn gha_resolver_with(app: Arc<App>, server: std::net::SocketAddr, scoped: fn() -> bool) -> crate::ghacache::Resolver {
    let peers = crate::ghapeer::Peers::default();
    Arc::new(move |peer, headers| {
        let tracked: Vec<_> = app.vms.lock().unwrap().iter().filter(|v| v.state.is_active()).map(|v| (v.id.clone(), v.pid)).collect();
        let Some(id) = peers.vm_for_peer(peer, server, &|pid| crate::ghapeer::vm_of_pid(pid, &tracked)) else {
            // Once: /proc/net/tcp unreadable, or a connection from something that is not a kiln VM (proxied as is).
            if peers.warned.lock().unwrap().insert("unresolved".into()) {
                tracing::warn!("actions cache: a connection from {peer} resolved to no VM (it is proxied to GitHub as is)");
            }
            return None;
        };
        let v = app.vms.lock().unwrap().iter().find(|v| v.id == id).cloned()?;
        let image =
            std::fs::read(images(&app.data).join("base.json")).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok());
        match gha_caller(&app.cfg(), &v, image.as_ref().and_then(image_gha_cache), crate::ghapeer::bearer_runner_id(headers)) {
            // Without working systemd scopes the VM was found by its pid (or an ancestor's), which a process the guest
            // cannot influence but a pid reuse could: that identifies proxy traffic, never staged writes.
            Ok(c) if !scoped() => {
                if c.local && peers.warned.lock().unwrap().insert("noscope".into()) {
                    tracing::warn!("actions cache: systemd scopes do not work, so jobs use GitHub's cache (see Diagnostics)");
                }
                Some(crate::ghacache::Caller { local: false, can_write: false, ..c })
            }
            Ok(c) => Some(c),
            Err(why) => {
                if why.contains("runner") && peers.warned.lock().unwrap().insert(id.clone()) {
                    tracing::warn!("{id}: actions cache request ignored: {why}");
                }
                None
            }
        }
    })
}

fn note(app: &App, id: &str, msg: &str) {
    update(app, id, |v| v.note = Some(msg.into()));
}

/// Keeps a more specific reason set by the reaper or by shutdown.
fn kill_note(app: &App, id: &str) {
    update(app, id, |v| {
        v.note.get_or_insert("killed from dashboard".into());
    });
}

/// Track runner lifecycle from its stdout, e.g.
/// `2026-10-06 10:00:01Z: Listening for Jobs`
/// `2026-10-06 10:00:05Z: Running job: build`
/// `2026-10-06 10:01:40Z: Job build completed with result: Succeeded`
fn observe(app: &App, id: &str, kind: crate::forge::Kind, line: &str) {
    let mut save = false;
    if let Some(v) = update(app, id, |v| save = apply_line(kind, v, line, now()))
        && save
    {
        persist(app, &v);
    }
}

/// Longest a VM may live, whatever its console says: idle + job + hold, plus slack.
fn start_cap(cfg: &crate::Config, warm: bool) -> u64 {
    let idle = if warm { cfg.idle_timeout_mins.max(cfg.warm_recycle_mins + 5) } else { cfg.idle_timeout_mins };
    (idle + cfg.job_timeout_mins + cfg.debug_hold_mins) * 60 + 300
}

/// Returns true when the change is worth persisting right away. Each lifecycle
/// step is accepted once and only forward: the job (root in the guest) can echo
/// these lines itself, and must not rewind the state or restart its timeout.
pub(crate) fn apply_line(kind: crate::forge::Kind, v: &mut Vm, line: &str, t: u64) -> bool {
    use crate::forge::console::{Line, parse_line};
    match parse_line(kind, line) {
        Some(Line::Hostkey(k)) => {
            if v.state != State::Held || v.ssh_hostkeys.len() >= 4 {
                return false;
            }
            v.ssh_hostkeys.push(k);
            true
        }
        Some(Line::Listening) => {
            if v.state != State::Booting {
                return false;
            }
            v.state = State::Idle;
            v.online_at.get_or_insert(t);
            true
        }
        // A gated forge's job start is a running job too; the run loop binds the id and starts the verdict (`bind_job_id`).
        Some(Line::Running(job) | Line::JobStart(job)) => {
            // Counted before the forward-only guard: an echoed or second start must be seen.
            // ponytail: a job with root can print extra lines (only ever a refusal, safe) but
            // cannot hide a start on GitHub (JIT is single-use). Later forges bind the console
            // job id in the verdict gate (V-1); this counter is not the guarantee there.
            v.starts = v.starts.saturating_add(1);
            if v.busy_since.is_some() || !matches!(v.state, State::Booting | State::Idle) {
                return v.starts == 2; // persist the evidence of a second start
            }
            v.state = State::Busy;
            v.warm = false;
            v.job = Some(job);
            v.busy_since = Some(t);
            true
        }
        Some(Line::Completed(result)) => {
            if v.result.is_none() && v.state == State::Busy {
                v.result = Some(result);
                v.done_at = Some(t);
            }
            false
        }
        Some(Line::RunnerUpdate) => {
            v.note = Some("runner self-updating (rebake to avoid)".into());
            false
        }
        // Acted on by the run loop, which owns the child.
        Some(Line::Unregistered | Line::GateDead) | None => false,
    }
}

/// The host's own record of a verdict. A refused or cold job never commits the cache, whatever the
/// guest does: a tag or release job may keep a mounted overlay.
fn apply_verdict(v: &mut Vm, jid: &str, vd: &crate::forge::Verdict) {
    use crate::forge::Call;
    if v.job_id.as_deref() == Some(jid) {
        v.verdict = Some((vd.v.name().to_string(), jid.to_string()));
    }
    if vd.v == Call::Refuse {
        v.note = Some(format!("refused: {}", vd.why));
        v.refuse_failure = vd.failure;
    }
    if vd.v != Call::Ok && v.cache == CacheUse::Read {
        v.cache = CacheUse::Discarded;
        v.cache_note = Some(if vd.v == Call::Refuse { "cache not saved: the job was refused" } else { "cache not saved: cold run" }.into());
    }
}

/// How long a refused job's VM may live on, so its runner reports the failure before QEMU dies.
const REFUSE_GRACE: Duration = Duration::from_secs(10);

/// The guest's exec gate died before the verdict (`kiln.gate=dead`): the VM is killed and its cache overlay is not kept.
fn gate_died(v: &mut Vm) {
    v.note = Some("killed: the guest's exec gate died".into());
    if v.cache == CacheUse::Read {
        v.cache = CacheUse::Discarded;
        v.cache_note = Some("cache not saved: the exec gate died".into());
    }
}

/// The guest could not scrub login tokens from the cache disk (`kiln: cache scrub failed`, or it never got that far).
fn scrub_failed(v: &mut Vm) {
    if v.cache == CacheUse::Read {
        v.cache = CacheUse::Discarded;
        v.cache_note = Some("cache not saved: the guest could not scrub login tokens from it".into());
    }
}

/// A VM that ran a job without proof of the scrub: its overlay is discarded.
fn unscrubbed(v: &mut Vm) {
    if v.job.is_some() {
        scrub_failed(v);
    }
}

/// A job started on this VM (the console bound its id) but the host recorded no verdict for it.
fn verdictless(v: &Vm) -> bool {
    v.job_id.is_some() && v.verdict.is_none()
}

/// What a console job-start line did to a VM's bound job id.
#[derive(PartialEq, Eq, Debug)]
enum Bound {
    /// The first id: it is now `v.job_id` and the verdict is due.
    First,
    Repeat,
    /// A different id: the runner took two jobs. The overlay is discarded; the caller kills the VM.
    Second,
}

/// Binds the console's job id once, forward only.
fn bind_job_id(v: &mut Vm, id: &str) -> Bound {
    match v.job_id.as_deref() {
        None => {
            v.job_id = Some(id.into());
            Bound::First
        }
        Some(j) if j == id => Bound::Repeat,
        Some(_) => {
            if v.cache == CacheUse::Read {
                v.cache = CacheUse::Discarded;
                v.cache_note = Some("cache not saved: a second job reached this runner".into());
            }
            v.note = Some("killed: a second job reached this runner".into());
            Bound::Second
        }
    }
}

async fn write_secret(path: &Path, s: &str) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
    std::io::Write::write_all(&mut f, s.as_bytes())?;
    Ok(())
}

/// What differs between x86_64 and arm64 guests. A guest always has the host's architecture.
struct Guest {
    /// Ubuntu's name for the architecture (cloud image files).
    ubuntu: &'static str,
    /// GitHub's and Node's name (runner label, runner and Node tarballs, tool cache).
    gh: &'static str,
    qemu: &'static str,
    machine: &'static str,
    /// The kernel console. It is QEMU's stdio, so its input is also the host->guest control channel.
    console: &'static str,
    /// Device the guest mirrors step logs to, and the QEMU flags that attach it to chardev `s1`.
    steps: &'static str,
    steps_args: &'static [&'static str],
    /// SMBIOS OEM strings reach the guest (x86 only: arm64 `virt` has no SMBIOS without UEFI).
    smbios: bool,
    /// The guest kernel reads a real-time clock at boot. x86's rtc_cmos is built in; arm64's
    /// PL031 driver is a module the cloud image lacks (and rtc-efi needs UEFI), so an arm64 guest
    /// would start at systemd's build time, months behind, and apt rejects the archive's Release
    /// files as "not valid yet". Guests without one get the host's time on the kernel command line.
    rtc: bool,
}

const X64: Guest = Guest {
    ubuntu: "amd64",
    gh: "x64",
    qemu: "qemu-system-x86_64",
    machine: "q35",
    console: "ttyS0",
    steps: "/dev/ttyS1",
    steps_args: &["-serial", "chardev:s1"],
    smbios: true,
    rtc: true,
};

/// Apple Silicon (HVF) or aarch64 Linux (KVM). `virt` has a single UART (PL011, ttyAMA0), so
/// steps go over a virtio-serial port. GICv3: GICv2 stops at 8 vCPUs.
const ARM64: Guest = Guest {
    ubuntu: "arm64",
    gh: "arm64",
    qemu: "qemu-system-aarch64",
    machine: "virt,gic-version=3",
    console: "ttyAMA0",
    steps: "/dev/virtio-ports/kiln.steps",
    steps_args: &["-device", "virtio-serial-pci", "-device", "virtserialport,chardev=s1,name=kiln.steps"],
    smbios: false,
    rtc: false,
};

const GUEST: Guest = if platform::ARM64 { ARM64 } else { X64 };

/// Kernel command line: `base`, plus `systemd.clock_usec` (the host's time, which systemd sets
/// early in boot) on guests without an RTC. `now_us` is microseconds since the epoch.
fn cmdline(g: &Guest, base: &str, now_us: u128) -> String {
    if g.rtc { base.into() } else { format!("{base} systemd.clock_usec={now_us}") }
}

fn now_us() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_micros())
}

/// Secret lines a job VM can be given (`kiln.forge`, `kiln.url`, `kiln.cred`, `kiln.timeout`, ...).
const MAX_SECRET_LINES: usize = 8;

/// More lines than `MAX_SECRET_LINES` would leave `jit.N` files that are neither passed to QEMU nor deleted.
fn check_secret_lines(secret: &str) -> Result<()> {
    let n = secret.lines().count();
    if n > MAX_SECRET_LINES {
        bail!("{n} guest secret lines, at most {MAX_SECRET_LINES} fit");
    }
    Ok(())
}

/// The file holding line `i` of the guest's secrets: `jit`, then `jit.1`, `jit.2`, ...
fn secret_file(i: usize) -> String {
    if i == 0 { "jit".into() } else { format!("jit.{i}") }
}

/// Job VM flags after the kernel: its command line, the secrets (JIT config, debug SSH
/// keys) and the serial channels. Secrets go in as fw_cfg files on arm64 (bakes install the
/// qemu_fw_cfg module) and as SMBIOS OEM strings on x86 (its command line is unchanged); `path=`/`file=` keep them out of `ps`.
/// panic=1 + -no-reboot make a kernel panic end the VM instead of hanging until the timeout.
fn job_args(g: &Guest, dir: &Path, ssh: bool, now_us: u128) -> Vec<String> {
    let base = format!("root=/dev/vda1 rootfstype=ext4 ro console={} quiet panic=1", g.console);
    let mut a = vec!["-append".into(), cmdline(g, &base, now_us)];
    // Further secret lines exist only for the forges that have several; each is its own OEM string.
    let extra: Vec<String> = (1..MAX_SECRET_LINES).map(secret_file).filter(|f| dir.join(f).exists()).collect();
    let names = ["jit"].into_iter().map(String::from).chain(extra).chain(ssh.then_some("ssh".to_string()));
    for s in names {
        let f = dir.join(&s).display().to_string();
        if g.smbios {
            a.extend(["-smbios".into(), format!("type=11,path={f}")]);
        } else {
            a.extend(["-fw_cfg".into(), format!("name=opt/kiln/{s},file={f}")]);
        }
    }
    // stdio is the guest's console: its input is the host->guest control channel (hold/release).
    a.extend(["-serial".into(), "stdio".into()]);
    // Steps: a unix socket kiln copies into a capped steps.log.
    a.extend(["-chardev".into(), format!("socket,id=s1,path={},server=on,wait=off", dir.join("steps.sock").display())]);
    a.extend(g.steps_args.iter().map(|s| s.to_string()));
    a
}

/// The only variables QEMU and its helpers (rootlesskit, slirp4netns) inherit from kiln: no
/// token, no forge credential, nothing kiln was started with by accident.
const VM_ENV: [&str; 10] = ["PATH", "HOME", "USER", "LOGNAME", "LANG", "LC_ALL", "LC_CTYPE", "TMPDIR", "XDG_RUNTIME_DIR", "RUST_LOG"];

/// Clear `c`'s environment, then pass on the `VM_ENV` entries of `vars` (kiln's own environment).
fn clean_env<I: IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>>(c: &mut Command, vars: I) -> &mut Command {
    c.env_clear();
    for (k, v) in vars {
        if k.to_str().is_some_and(|k| VM_ENV.contains(&k)) {
            c.env(k, v);
        }
    }
    c
}

/// Drop everything but `VM_ENV` from a VM process's environment: kiln may have read its tokens
/// from there, and Landlock does not stop QEMU reading `/proc/self/environ`.
fn no_secrets(c: &mut Command) -> &mut Command {
    clean_env(c, std::env::vars_os())
}

/// QEMU's `-sandbox` setting for every VM kiln starts.
const SANDBOX: &str = "on,obsolete=deny,elevateprivileges=deny,spawn=deny,resourcecontrol=deny";

/// Common QEMU flags for both bake and job VMs.
/// `netdev_extra`: more `-netdev user` options, e.g. `,hostfwd=...`.
fn qemu(g: &Guest, cpus: u32, mem_mb: u32, disk: &Path, netdev_extra: &str) -> Command {
    let mut c = Command::new(g.qemu);
    c.args([
        "-machine",
        &format!("{},accel={}", g.machine, platform::ACCEL),
        "-cpu",
        "host",
        "-nodefaults",
        "-display",
        "none",
        "-no-reboot",
    ]);
    // libvirt's seccomp policy: no exec, no setuid, no obsolete syscalls, no scheduler or
    // CPU-affinity changes. A QEMU built without seccomp refuses this: the VM fails closed.
    // seccomp is Linux-only; macOS QEMU has no `-sandbox`.
    if !platform::MACOS {
        c.args(["-sandbox", SANDBOX]);
    }
    c.args(["-smp", &cpus.to_string(), "-m", &mem_mb.to_string()])
        // cache=unsafe: the overlay is discarded after the job anyway, so skip fsyncs.
        .arg("-drive")
        .arg(format!("file={},if=virtio,format=qcow2,cache=unsafe,discard=unmap", disk.display()))
        .args(["-netdev", &format!("user,id=n0{netdev_extra}"), "-device", "virtio-net-pci,netdev=n0"])
        .args(["-device", "virtio-rng-pci"])
        .kill_on_drop(true);
    c
}

/// nftables ruleset (the mirror's DNAT and accept only when `mirror`) loaded inside a filtered job VM's network namespace.
/// Guest traffic leaves QEMU's slirp as ordinary sockets of the qemu process, so it
/// hits this OUTPUT chain. The guest's 10.0.2.2 is the namespace loopback; the DNAT
/// rewrites the mirror's port (5000) and the Actions cache's (5001) to slirp4netns's host-loopback alias 10.0.2.2, which
/// reaches the host's 127.0.0.1:5000 and :5001. Every other host loopback port, the LAN, the
/// tailnet, metadata and the host's own IPs are dropped; IPv6 is off entirely and
/// outbound SMTP is dropped. Replies to the debug-SSH port driver are `ct established`.
///
/// `forge`: the resolved `ip:port` of the VM's private forge (an IP literal, see `net::resolve_forge`), accepted
/// ahead of the private-range drop. Nothing else private opens. Opening an address opens every
/// site behind it (a reverse proxy's vhosts).
fn egress_nft(mirror: bool, forge: &[std::net::SocketAddr]) -> String {
    let forge: String = forge.iter().map(|a| format!("\n    ip daddr {} tcp dport {} accept", a.ip(), a.port())).collect();
    // Port 5001 (kiln's Actions cache listener) is always open: the listener is always on.
    let (dnat, accept) = if mirror {
        ("ip daddr 127.0.0.1 tcp dport 5000 dnat to 10.0.2.2:5000; ", "\n    ip daddr 10.0.2.2 tcp dport 5000 accept")
    } else {
        ("", "")
    };
    format!(
        r#"table ip kilnnat {{
  chain out  {{ type nat hook output priority -100; {dnat}ip daddr 127.0.0.1 tcp dport 5001 dnat to 10.0.2.2:5001; }}
  chain post {{ type nat hook postrouting priority 100; oifname "tap0" masquerade; }}
}}
table inet kiln {{
  chain out {{
    type filter hook output priority 0; policy drop;
    ct state established,related accept
    oifname "lo" accept
    ip daddr 10.0.2.3 meta l4proto {{ tcp, udp }} th dport 53 accept{accept}
    ip daddr 10.0.2.2 tcp dport 5001 accept{forge}
    ip daddr {{ 0.0.0.0/8, 10.0.0.0/8, 100.64.0.0/10, 127.0.0.0/8, 169.254.0.0/16,
               172.16.0.0/12, 192.0.0.0/24, 192.168.0.0/16, 198.18.0.0/15, 224.0.0.0/3 }} drop
    tcp dport 25 drop
    oifname "tap0" meta nfproto ipv4 accept
  }}
}}
"#
    )
}

/// Drops every capability QEMU could use in the namespace once nft is loaded (fails closed if setpriv is missing).
const DROP_CAPS: &str = "setpriv --bounding-set=-all --inh-caps=-all --ambient-caps=-all --no-new-privs";

/// Namespace setup shared by jobs and the doctor: `$1` is the nft file.
const RK_SETUP: &str = "sysctl -qw net.ipv4.conf.all.route_localnet=1; nft -f \"$1\"";

/// The part of a VM's directory its confined QEMU may write: disks, JIT secret, sockets.
/// kiln's own files (meta.json, logs, the nft rules) sit one level up, where QEMU can't
/// plant a symlink for kiln to write through.
fn qemu_dir(vm_dir: &Path) -> PathBuf {
    vm_dir.join("q")
}

/// rootlesskit's state (its API socket can publish ports) for the VM in `vm_dir`:
/// `<data>/rk/<id>`, outside the VM directory the confined QEMU may use.
fn rk_dir(vm_dir: &Path) -> PathBuf {
    let id = vm_dir.file_name().unwrap_or_default();
    vm_dir.parent().and_then(Path::parent).map_or_else(|| vm_dir.join("rk"), |data| data.join("rk").join(id))
}

fn rk_base(state: &Path) -> Vec<String> {
    ["--state-dir", &state.display().to_string(), "--net=slirp4netns", "--copy-up=/etc"].map(String::from).into()
}

/// rootlesskit argv that runs `qemu` (program + args) in a filtered namespace.
/// `sh -e` fails closed: if sysctl or nft fail, QEMU never starts. QEMU's args are
/// positional parameters, never spliced into the script. `publish`: host (ip, port)
/// forwarded to the same port in the namespace, for the debug-SSH hostfwd.
fn rk_args(dir: &Path, publish: Option<(&str, u16)>, qemu: &[String]) -> Vec<String> {
    let mut a = rk_base(&rk_dir(dir));
    a.extend(["--mtu=65520", "--slirp4netns-sandbox=auto", "--slirp4netns-seccomp=auto"].map(String::from));
    if let Some((ip, port)) = publish {
        // Child IP 127.0.0.1: by default the port driver dials the namespace's tap
        // address, which the egress filter drops (10.0.0.0/8); loopback is allowed.
        a.extend(["--port-driver=builtin".into(), "-p".into(), format!("{ip}:{port}:127.0.0.1:{port}/tcp")]);
    }
    a.extend([
        "/bin/sh".into(),
        "-ec".into(),
        format!("{RK_SETUP}; shift; exec {DROP_CAPS} \"$@\""),
        "sh".into(),
        dir.join("egress.nft").display().to_string(),
    ]);
    a.extend_from_slice(qemu);
    a
}

/// The `ip:port` a filtered VM of `forge` may reach besides the internet: its address
/// when the forge is `network: internal`, nothing otherwise. Errors when its url is not a permitted IPv4 literal.
fn forge_allow(forges: &[crate::forge::ForgeCfg], forge: &crate::forge::ForgeId) -> Result<Vec<std::net::SocketAddr>> {
    match forges.iter().find(|f| &f.id == forge) {
        Some(f) if f.network == Some(crate::forge::Network::Internal) => {
            let url = f.url.as_deref().context("forge has no url")?;
            crate::forge::net::resolve_forge(url, crate::forge::Network::Internal)
        }
        _ => Ok(vec![]),
    }
}

/// One reachability check of the probe: a label for the failure message, the URL (any HTTP
/// response counts unless `strict`) and whether it must also return a success status.
type Target = (String, String, bool);

/// What the probe must reach: each public forge's origin (GitHub keeps `api.github.com`), a neutral
/// public URL when there is none, and each `internal` forge's own origin.
/// The host name whose resolution says the network is up: where the probe's first target lives.
pub fn probe_host(cfg: &crate::Config) -> String {
    let t = probe_targets(&crate::forge::effective(&cfg.forges, &cfg.repos));
    t.first()
        .and_then(|t| reqwest::Url::parse(&t.1).ok())
        .and_then(|u| u.host_str().map(String::from))
        .unwrap_or_else(|| "github.com".into())
}

fn probe_targets(forges: &[crate::forge::ForgeCfg]) -> Vec<Target> {
    use crate::forge::{Kind, Network};
    let origin = |f: &crate::forge::ForgeCfg| format!("{}/", f.url.as_deref().unwrap_or_default().trim_end_matches('/'));
    let mut t: Vec<Target> = vec![];
    for f in forges {
        match (f.kind, f.network.unwrap_or(Network::Public)) {
            (Kind::GitHub, _) => t.push(("internet".into(), "https://api.github.com/".into(), true)),
            (_, Network::Public) => t.push(("internet".into(), origin(f), false)),
            (_, Network::Internal) => t.push((format!("forge {}", f.id.as_str()), origin(f), false)),
        }
    }
    if !forges.iter().any(|f| f.kind == Kind::GitHub || f.network.unwrap_or(Network::Public) == Network::Public) {
        t.insert(0, ("internet".into(), "https://github.com/".into(), false));
    }
    t
}

/// Script for the doctor's probe namespace. `$1` nft file, `$2` dashboard port, `$3` tailnet IP,
/// `$4...` the `targets` URLs.
fn egress_script(mirror: bool, tailnet: bool, targets: &[Target]) -> String {
    let step = |cond: &str, msg: &str| format!("{cond} && {{ echo 'step: {msg}'; exit 1; }}\n");
    let mut s = String::from("sysctl -qw net.ipv4.conf.all.route_localnet=1 || { echo 'step: sysctl'; exit 1; }\n");
    s += "nft -f \"$1\" || { echo 'step: loading nft rules'; exit 1; }\n";
    if mirror {
        s += &step("! curl -sf -m5 -o /dev/null http://127.0.0.1:5000/v2/", "docker mirror unreachable");
    }
    s += &step("curl -s -m3 -o /dev/null \"http://10.0.2.2:$2/\"", "dashboard port reachable from jobs");
    if tailnet {
        s += &step("curl -s -m3 -o /dev/null \"http://$3:$2/\"", "tailnet address reachable from jobs");
    }
    // Each check is `cond && fail`, so a passing last check leaves status 1: end explicitly.
    for (i, (label, _, strict)) in targets.iter().enumerate() {
        s += &step(
            &format!("! curl -s{} -m8 -o /dev/null \"${{{}}}\"", if *strict { "f" } else { "" }, i + 4),
            &format!("{label} unreachable"),
        );
    }
    s + "exit 0\n"
}

pub const FILTERED_LINUX_ONLY: &str = "filtered egress needs Linux (rootlesskit, slirp4netns and nftables): \
     not available on macOS, where jobs run with open egress (set egress to \"open\")";

/// A probe: (unix time, consecutive failures, result).
type Probe = (u64, u32, Result<(), String>);
/// The last probe. Held across the probe so callers share one run.
static EGRESS: tokio::sync::Mutex<Option<Probe>> = tokio::sync::Mutex::const_new(None);
const EGRESS_TTL: u64 = 600;

/// A pass stands `EGRESS_TTL`. A failure is retried after 5 s, doubling per consecutive
/// failure up to 2 minutes, so a probe that ran before the network was up passes soon after.
fn fresh(at: u64, fails: u32, t: u64) -> bool {
    let wait = match fails {
        0 => EGRESS_TTL,
        n => (5u64 << (n - 1).min(5)).min(120),
    };
    t < at + wait
}

/// Consecutive failures after a probe; a forced one (settings change, doctor) restarts the backoff.
fn next_fails(ok: bool, prev: Option<u32>, force: bool) -> u32 {
    match (ok, prev) {
        (true, _) => 0,
        (false, Some(f)) if !force => f + 1,
        _ => 1,
    }
}

/// The probe's failure while name resolution is down: no namespace is started for it, and it is
/// retried every 5 s however often it failed before, so it runs a few seconds after DNS is back.
pub const NET_WAIT: &str = "waiting for the network";

/// Whether a config save can change the probe's result, so it must run again now.
pub fn egress_reprobe(old: &crate::Config, new: &crate::Config) -> bool {
    new.egress == "filtered"
        && (old.egress != new.egress
            || old.listen != new.listen
            || old.docker_mirror != new.docker_mirror
            || old.forges != new.forges
            || old.repos != new.repos)
}

/// Result of the filtered-egress probe, cached (see `fresh`) unless `force`.
pub async fn egress_ready(app: &App, force: bool) -> Result<(), String> {
    let mut g = EGRESS.lock().await;
    if let Some((at, fails, r)) = &*g
        && !force
        && fresh(*at, *fails, now())
    {
        return r.clone();
    }
    let r = egress_probe(app).await.map_err(|e| format!("{e:#}"));
    let waiting = r.as_ref().is_err_and(|e| e.starts_with(NET_WAIT));
    let fails = if waiting { 1 } else { next_fails(r.is_ok(), g.as_ref().map(|p| p.1), force) };
    if r.is_ok() && g.as_ref().is_some_and(|p| p.1 > 0) {
        tracing::info!("filtered egress is available");
    }
    *g = Some((now(), fails, r.clone()));
    r
}

async fn egress_probe(app: &App) -> Result<()> {
    if platform::MACOS {
        bail!("{FILTERED_LINUX_ONLY}");
    }
    for bin in ["rootlesskit", "slirp4netns", "nft", "setpriv"] {
        if !platform::which(bin) {
            bail!("{bin} not found; install: sudo apt install rootlesskit slirp4netns nftables uidmap util-linux");
        }
    }
    let cfg = app.cfg();
    let port = cfg.listen.parse::<std::net::SocketAddr>()?.port();
    let mirror = cfg.docker_mirror && app.mirror.lock().unwrap().running;
    let ts = tailnet_ip().await;
    let dir = app.data.join("egress-check");
    let _ = tokio::fs::remove_dir_all(&dir).await;
    tokio::fs::create_dir_all(&dir).await?;
    let nft = dir.join("egress.nft");
    // Every private forge that resolves is opened for the probe; one that does not is refused at its own launches.
    let forges = crate::forge::effective(&cfg.forges, &cfg.repos);
    // A refused forge is left out of both the rule and the checks (its own launches fail).
    let (mut allow, mut forges, mut dropped) = (vec![], forges, vec![]);
    forges.retain(|f| {
        if f.network != Some(crate::forge::Network::Internal) {
            return true;
        }
        let ok = f.url.as_deref().map(|a| crate::forge::net::resolve_forge(a, crate::forge::Network::Internal));
        let kept = ok.is_some_and(|r| r.map(|a| allow.extend(a)).is_ok());
        if !kept {
            dropped.push(f.id.as_str().to_string());
        }
        kept
    });
    // Its jobs fail at launch; "filtered egress OK" must not be the whole story.
    if dropped.is_empty() {
        app.clear_notice("egress-forge");
    } else {
        app.notice(
            "egress-forge",
            "egress_forge",
            format!("forge(s) {} could not be resolved for the egress rule: their jobs fail at launch", dropped.join(", ")),
        );
    }
    let targets = probe_targets(&forges);
    // The namespace resolves through the host: with the host's DNS down the probe can only fail,
    // after `curl -m8` per target. Not started then (boot, before the network is up).
    for (_, url, _) in &targets {
        if let Some(h) = reqwest::Url::parse(url).ok().and_then(|u| u.host_str().map(String::from))
            && !crate::boot::dns_ok(&h).await
        {
            let _ = tokio::fs::remove_dir_all(&dir).await;
            bail!("{NET_WAIT}: {h} does not resolve yet");
        }
    }
    tokio::fs::write(&nft, egress_nft(cfg.docker_mirror, &allow)).await?;
    let mut cmd = Command::new("rootlesskit");
    cmd.args(rk_base(&dir.join("rk")))
        .args(["/bin/sh", "-c", &egress_script(mirror, ts.is_some(), &targets), "sh"])
        .arg(&nft)
        .arg(port.to_string())
        .arg(ts.unwrap_or_default())
        .args(targets.iter().map(|t| &t.1))
        .kill_on_drop(true);
    no_secrets(&mut cmd);
    let o = tokio::time::timeout(Duration::from_secs(60), cmd.output()).await;
    let _ = tokio::fs::remove_dir_all(&dir).await;
    let o = o.context("probe timed out")?.context("running rootlesskit")?;
    if o.status.success() {
        return Ok(());
    }
    let (out, err) = (String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    let why = out
        .lines()
        .find(|l| l.starts_with("step:"))
        .map(String::from)
        .or_else(|| err.lines().rev().find(|l| !l.trim().is_empty()).map(|l| l.trim().to_string()));
    bail!("{}", why.unwrap_or_else(|| format!("rootlesskit exited with {}", o.status)))
}

/// Mint-failure records kept: during an outage they say the same thing, one per backoff step.
const KEEP_MINT_FAILURES: usize = 5;

/// Drop all but the latest `KEEP_MINT_FAILURES` mint failures (`vms` is oldest first),
/// so an outage never pushes real job history out of `KEEP_HISTORY`.
fn cap_mint_failures(vms: &mut Vec<Vm>) {
    let mut extra = vms.iter().filter(|v| v.mint_failed).count().saturating_sub(KEEP_MINT_FAILURES);
    vms.retain(|v| {
        let drop = extra > 0 && v.mint_failed;
        extra -= drop as usize;
        !drop
    });
}

fn prune(app: &App) {
    let mut vms = app.vms.lock().unwrap();
    cap_mint_failures(&mut vms);
    while vms.len() > KEEP_HISTORY {
        let Some(pos) = vms.iter().position(|v| !v.state.is_active()) else { break };
        let old = vms.remove(pos);
        let _ = std::fs::remove_dir_all(app.data.join("vms").join(&old.id));
    }
}

// ---------------------------------------------------------------- bake

const CLOUD: &str = "https://cloud-images.ubuntu.com/noble/current";
/// Disk image plus its matching kernel/initrd. They must come from the same
/// build (the kernel has to match /lib/modules inside the image), so they are
/// always downloaded together.
fn cloud_files(g: &Guest) -> [String; 3] {
    let u = g.ubuntu;
    [
        format!("noble-server-cloudimg-{u}.img"),
        format!("unpacked/noble-server-cloudimg-{u}-vmlinuz-generic"),
        format!("unpacked/noble-server-cloudimg-{u}-initrd-generic"),
    ]
}

/// Build images/base.qcow2: Ubuntu cloud image + cloud-init recipe
/// (guest/user-data.yaml) booted once, then frozen.
pub async fn bake(app: Arc<App>) -> Result<()> {
    use std::sync::atomic::Ordering;
    if app.baking.swap(true, Ordering::SeqCst) {
        bail!("a bake is already running");
    }
    // Checked after claiming `baking` (SeqCst): a drain that saw `baking` false has set
    // `draining` before, so no bake slips in between a finished drain and the re-exec.
    if let Some(why) = bake_refused(app.draining.load(Ordering::SeqCst), app.stopping.load(Ordering::SeqCst)) {
        app.baking.store(false, Ordering::SeqCst);
        bail!("{why}");
    }
    // Held until the bake ends; also keeps a second kiln process out.
    let lock = std::fs::OpenOptions::new().create(true).append(true).open(images(&app.data).join("bake.lock"));
    let lock = lock.map_err(anyhow::Error::from).and_then(|f| match f.try_lock() {
        Ok(()) => Ok(f),
        Err(_) => Err(anyhow::anyhow!("a bake is already running (another kiln process)")),
    });
    let lock = match lock {
        Ok(f) => f,
        Err(e) => {
            app.baking.store(false, Ordering::SeqCst);
            return Err(e);
        }
    };
    let r = bake_inner(&app).await;
    drop(lock);
    if let Err(e) = &r {
        let _ = append(&images(&app.data).join("bake.log"), &format!("\nkiln: bake failed: {e:#}\n")).await;
    }
    app.baking.store(false, Ordering::SeqCst);
    r
}

/// Why a bake may not start now: an update drains (and re-execs) or kiln stops.
pub fn bake_refused(draining: bool, stopping: bool) -> Option<&'static str> {
    if stopping {
        Some("kiln is stopping")
    } else if draining {
        Some("kiln is updating")
    } else {
        None
    }
}

async fn append(path: &Path, s: &str) -> Result<()> {
    let mut f = tokio::fs::OpenOptions::new().create(true).append(true).open(path).await?;
    f.write_all(s.as_bytes()).await?;
    Ok(())
}

async fn sh(log: &Path, cmd: &mut Command) -> Result<()> {
    let f = std::fs::OpenOptions::new().append(true).open(log)?;
    let status = cmd.stdout(f.try_clone()?).stderr(f).status().await?;
    if !status.success() {
        bail!("{cmd:?} failed: {status}");
    }
    Ok(())
}

async fn bake_inner(app: &App) -> Result<()> {
    let cfg = app.cfg();
    // config.json may be hand-edited and is only validated on dashboard saves; apt
    // names and Node versions reach the bake's root shell, so check them here too.
    cfg.validate().context("config.json is invalid, not baking")?;
    let img = images(&app.data);
    let log = img.join("bake.log");
    tokio::fs::write(&log, "").await?;
    let say = |m: String| {
        let log = log.clone();
        async move {
            tracing::info!("bake: {}", m.trim());
            append(&log, &format!("kiln: {m}\n")).await
        }
    };

    let local = |f: &str| img.join(f.rsplit('/').next().unwrap());
    let part = |f: &str| img.join(format!("{}.part", f.rsplit('/').next().unwrap()));
    // -z: skip files that haven't changed, but pick up a moved "current".
    // Parts are renamed only once all three arrived, so image and kernel stay a matched set.
    let files = cloud_files(&GUEST);
    for f in &files {
        say(format!("fetching {CLOUD}/{f}")).await?;
        let _ = tokio::fs::remove_file(part(f)).await;
        let mut curl = Command::new("curl");
        curl.args(["-fLR", "--no-progress-meter", "--speed-limit", "1024", "--speed-time", "60", "-z"])
            .arg(local(f))
            .arg("-o")
            .arg(part(f))
            .arg(format!("{CLOUD}/{f}"));
        sh(&log, &mut curl).await?;
    }
    for f in &files {
        if part(f).exists() {
            tokio::fs::rename(part(f), local(f)).await?;
        }
    }
    let [cloud, kernel, initrd] = files.map(|f| local(&f));

    let rel = app.gh.raw(reqwest::Method::GET, "repos/actions/runner/releases/latest", None).await?;
    let tag: serde_json::Value = serde_json::from_slice(&rel.body)?;
    let version = runner_version(tag["tag_name"].as_str().context("runner release tag")?)?;
    // Pins reach the bake's root shell: same strict check as the GitHub tag.
    runner_version(GITLAB_RUNNER.version)?;
    runner_version(GITEA_RUNNER.version)?;
    say(format!("actions runner {version}, gitlab-runner {}, gitea-runner {}", GITLAB_RUNNER.version, GITEA_RUNNER.version)).await?;

    let work = img.join("bake");
    let _ = tokio::fs::remove_dir_all(&work).await;
    tokio::fs::create_dir_all(work.join("seed")).await?;
    let index: serde_json::Value = reqwest::Client::builder()
        .user_agent("kiln-ci")
        .timeout(Duration::from_secs(60))
        .build()?
        .get("https://nodejs.org/dist/index.json")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await
        .context("nodejs.org release index")?;
    let node = resolve_node(&index, &cfg.bake_node_versions)?;
    say(format!("node {}", node.join(" "))).await?;
    let user_data = recipe(&GUEST, &version, &node.join(" "), &cfg.bake_apt_packages.join(" "));
    tokio::fs::write(work.join("seed/user-data"), user_data).await?;
    tokio::fs::write(work.join("seed/meta-data"), "instance-id: kiln-bake\nlocal-hostname: kiln\n").await?;
    let seed = work.join("seed.iso");
    sh(
        &log,
        Command::new("xorriso")
            .args(["-as", "mkisofs", "-quiet", "-volid", "cidata", "-joliet", "-rock", "-o"])
            .arg(&seed)
            .arg(work.join("seed")),
    )
    .await?;

    let disk = work.join("base.qcow2");
    sh(&log, Command::new("qemu-img").args(["convert", "-O", "qcow2"]).arg(&cloud).arg(&disk)).await?;
    sh(&log, Command::new("qemu-img").arg("resize").arg(&disk).arg(format!("{}G", cfg.vm_disk_gb))).await?;

    say("booting bake VM (installs packages + runner, takes a few minutes)".into()).await?;
    let mut cmd = qemu(&GUEST, cfg.vm_cpus, cfg.vm_mem_mb.max(4096), &disk, "");
    cmd.arg("-kernel").arg(&kernel).arg("-initrd").arg(&initrd);
    cmd.arg("-append").arg(cmdline(&GUEST, &format!("root=LABEL=cloudimg-rootfs ro console={}", GUEST.console), now_us()));
    cmd.arg("-drive").arg(format!("file={},if=virtio,format=raw,readonly=on", seed.display()));
    cmd.arg("-serial").arg(format!("file:{}", work.join("console.log").display()));
    let qemu_err = std::fs::OpenOptions::new().append(true).open(&log)?;
    let mut child = no_secrets(&mut cmd).stdin(Stdio::null()).stdout(Stdio::null()).stderr(qemu_err).spawn()?;
    // Mirror the guest console into bake.log as it grows, so the dashboard can follow along.
    let console = work.join("console.log");
    let mut off = 0;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30 * 60);
    let status = loop {
        let done = tokio::select! {
            s = child.wait() => Some(s?),
            _ = tokio::time::sleep(Duration::from_secs(1)) => None,
        };
        if done.is_none() && tokio::time::Instant::now() > deadline {
            child.kill().await.ok();
            bail!("bake VM timed out after 30 minutes");
        }
        copy_new(&console, &log, &mut off).await;
        if let Some(s) = done {
            break s;
        }
    };
    let console_text = tokio::fs::read_to_string(&console).await.unwrap_or_default();
    if !status.success() || !console_text.contains("KILN_BAKE_OK") {
        bail!("bake VM did not finish cleanly ({status}); see log above");
    }

    // Running job VMs keep their open handle on the old base; new ones get this.
    // Kernel and image are swapped by rename, so a job never sees a half-copied kernel.
    let new_kernel = img.join("base.vmlinuz.new");
    tokio::fs::copy(&kernel, &new_kernel).await?;
    tokio::fs::rename(&disk, img.join("base.qcow2")).await?;
    tokio::fs::rename(&new_kernel, img.join("base.vmlinuz")).await?;
    let meta = serde_json::json!({
        "recipe": RECIPE,
        "baked_at": now(),
        "runner_version": version,
        "gitlab_runner_version": GITLAB_RUNNER.version,
        "gitea_runner_version": GITEA_RUNNER.version,
        "node_versions": node,
        "node_wanted": cfg.bake_node_versions,
        "apt_wanted": cfg.bake_apt_packages,
        "gha_cache": gha_cache_fact(&console_text),
    });
    tokio::fs::write(img.join("base.json.tmp"), meta.to_string()).await?;
    tokio::fs::rename(img.join("base.json.tmp"), img.join("base.json")).await?;
    let _ = tokio::fs::remove_dir_all(&work).await;
    say("base image ready".into()).await?;
    Ok(())
}

/// The bake's `kiln: gha-cache patched|unsupported <version> <detail>` line (kiln-patch-runner) as the image metadata
/// value: "patched", or "unsupported: <reason>" (also when the line is missing). Console trace lines start with "+ ";
/// cloud-init output reaches the console as `[  187.03] cloud-init[1062]: kiln: gha-cache ...`.
fn gha_cache_fact(console: &str) -> String {
    let line = console.lines().rev().find_map(|l| {
        let l = l.trim();
        let l = if l.starts_with('[') { l.split_once("]: ").map_or(l, |(_, r)| r) } else { l };
        l.strip_prefix("kiln: gha-cache ")
    });
    match line.map(|l| l.splitn(3, ' ').collect::<Vec<_>>()).as_deref() {
        Some(["patched", ..]) => "patched".into(),
        Some(["unsupported", _, why]) => format!("unsupported: {why}"),
        _ => "unsupported: no report from the bake".into(),
    }
}

/// Whether the image at `base` (base.json) has the patched runner, so kiln's Actions cache can serve its jobs.
/// `None` is an image baked before the patch existed. For the launch gates and doctor (C-5).
pub fn image_gha_cache(base: &serde_json::Value) -> Option<&str> {
    base["gha_cache"].as_str()
}

/// The actions/runner version in a release tag ("v2.338.0"). It is templated into the
/// bake's root shell, so anything but N.N.N is refused.
fn runner_version(tag: &str) -> Result<String> {
    let v = tag.strip_prefix('v').unwrap_or(tag);
    let parts: Vec<&str> = v.split('.').collect();
    if parts.len() != 3 || !parts.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())) {
        bail!("unexpected actions/runner release tag {tag:?}");
    }
    Ok(v.to_string())
}

/// Version of the guest recipe (guest/user-data.yaml) that the host relies on.
/// Bump it when an image baked from an older recipe lacks something kiln
/// depends on; such images are stale (and rebaked by auto_rebake).
/// 2: fork-refusal job hook, apt archives on the cache disk, bake_node_versions.
/// 3: the hook also refuses workflow_run from forks; Node tarballs checked against SHASUMS256.txt.
/// 4: skipped (an unmerged arm64 build used it for what is now 6, so its images count as stale).
/// 5: tag and release jobs run without the repo cache; login tokens are scrubbed from it after a job.
/// 6: secrets also read from fw_cfg; console and steps devices per architecture (arm64 guests).
/// 7: GitLab and Gitea runners (pinned below), Docker and guest checks.
/// 8: kiln-exec, the GitLab custom executor.
/// 9: kiln-job runs GitLab jobs (`run_gitlab`).
/// 10: kiln-exec binds the verdict to the server job id and is one-shot.
/// 11: kiln-job runs Gitea jobs under the exec gate (`run_gitea`, `kiln-gate`); dockerd waits for the verdict there.
/// 12: dockerd is not started at boot (each forge's path starts it after its trust step), the cache's container
/// records are deleted at mount, cold Gitea waits for the detach, gate hardening, arm64 reads every fw_cfg secret file.
/// 13: the cache's Docker state is an allow-list (image, overlay2, volumes, buildkit), GitHub no longer starts
/// dockerd before the prejob hook, the cache disk mounts as ext4 with nosuid,nodev, planted symlinks on it are removed.
/// 14: the guest prints `kiln: cache scrub ok` after scrubbing login tokens off the cache disk; the host
///     commits the cache only after that line.
/// 15: the bake patches Runner.Worker.dll (`kiln-patch-runner`) and the job hook points the Results/cache URLs at kiln's
///     Actions cache listener (10.0.2.2:5001); the bake reports `kiln: gha-cache ...`.
const RECIPE: u64 = 15;

/// A runner release baked into the image: version (strict N.N.N) and the SHA-256 of each
/// architecture's binary. Pinned here, bumped with kiln releases; never "latest".
struct Pin {
    version: &'static str,
    amd64: &'static str,
    arm64: &'static str,
}

const GITLAB_RUNNER: Pin = Pin {
    version: "19.4.1",
    amd64: "5a159b36c5ff54fda9248e00bb0cdfb62c1112ab3741f5282c04a41e94da1306",
    arm64: "9763a63f7bc2319119f80de41d1d414465b5268d072bcd55266020b989e93ee9",
};
const GITEA_RUNNER: Pin = Pin {
    version: "5.0.0",
    amd64: "3201f520b48abd353261b723c1e6b9bb3a82a56cabd4063e58d1fa191bbc50b2",
    arm64: "50de585f1c557aa271b8ea1aad2e1ef31797e2b58c0223d89591c8dc17d900c9",
};

impl Pin {
    fn sha256(&self, g: &Guest) -> &'static str {
        if g.ubuntu == "arm64" { self.arm64 } else { self.amd64 }
    }
}

/// guest/user-data.yaml with kiln's values filled in.
fn recipe(g: &Guest, runner: &str, node: &str, apt: &str) -> String {
    include_str!("../guest/user-data.yaml")
        .replace("{{GITLAB_RUNNER_VERSION}}", GITLAB_RUNNER.version)
        .replace("{{GITLAB_RUNNER_SHA256}}", GITLAB_RUNNER.sha256(g))
        .replace("{{GITEA_RUNNER_VERSION}}", GITEA_RUNNER.version)
        .replace("{{GITEA_RUNNER_SHA256}}", GITEA_RUNNER.sha256(g))
        .replace("{{DEB_ARCH}}", g.ubuntu)
        .replace("{{RUNNER_VERSION}}", runner)
        .replace("{{NODE_VERSIONS}}", node)
        .replace("{{APT_PACKAGES}}", apt)
        .replace("{{ARCH}}", g.gh)
        .replace("{{CONSOLE}}", g.console)
        .replace("{{STEPS}}", g.steps)
}

/// Was the image at `base` (base.json) baked from the current recipe? kiln launches
/// nothing on an older one: it may lack the current job hooks (fork refusal, cold release
/// builds). No marker = recipe 1.
pub fn image_recipe_ok(base: &serde_json::Value) -> bool {
    base["recipe"].as_u64().unwrap_or(1) >= RECIPE
}

/// Why the image at `base` (base.json) must be rebaked for the current config, if so.
/// Images from before `node_wanted` was recorded carried Node 24 only, and no extra apt packages.
fn rebake_reason(base: &serde_json::Value, node: &[String], apt: &[String]) -> Option<String> {
    if !image_recipe_ok(base) {
        return Some("baked by an older kiln: rebake for the current job hooks".into());
    }
    let set = |v: &[String]| v.iter().cloned().collect::<std::collections::BTreeSet<_>>();
    let baked = |k: &str, old: &[&str]| -> Vec<String> {
        serde_json::from_value(base[k].clone()).unwrap_or_else(|_| old.iter().map(|s| s.to_string()).collect())
    };
    if set(&baked("node_wanted", &["24"])) != set(node) {
        return Some("bake_node_versions changed since this bake".into());
    }
    (set(&baked("apt_wanted", &[])) != set(apt)).then(|| "bake_apt_packages changed since this bake".into())
}

/// Exact Node versions to bake for `wanted` (majors like "20" or exact "20.19.5"),
/// looked up in nodejs.org's dist/index.json (newest first, "version": "v24.21.0").
/// Returned oldest to newest, without duplicates: the bake loop symlinks the last
/// one as the bare `node`. Unknown versions are an error, so a typo fails the bake.
fn resolve_node(index: &serde_json::Value, wanted: &[String]) -> Result<Vec<String>> {
    // Only plain x.y.z strings: they end up in the bake's shell script.
    let releases: Vec<&str> = index
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| r["version"].as_str()?.strip_prefix('v'))
        .filter(|v| v.split('.').count() == 3 && v.split('.').all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())))
        .collect();
    let key = |v: &str| v.split('.').map(|p| p.parse::<u32>().unwrap_or(0)).collect::<Vec<_>>();
    let mut out = wanted
        .iter()
        .map(|w| {
            // "20" means the 20.x line ("20." prefix, so "2" never matches 20.x); exact otherwise.
            let hit = if w.contains('.') {
                releases.iter().find(|r| *r == w)
            } else {
                releases.iter().filter(|r| r.strip_prefix(w.as_str()).is_some_and(|t| t.starts_with('.'))).max_by_key(|r| key(r))
            };
            hit.map(|r| r.to_string()).with_context(|| format!("node {w}: no such release on nodejs.org"))
        })
        .collect::<Result<Vec<_>>>()?;
    out.sort_by_key(|v| key(v));
    out.dedup();
    Ok(out)
}

/// Append whatever `src` gained since offset `off`.
async fn copy_new(src: &Path, dst: &Path, off: &mut usize) {
    // ponytail: rereads the whole console each second; fine for a few-MB bake log.
    let Ok(data) = tokio::fs::read(src).await else { return };
    if data.len() > *off && append(dst, &String::from_utf8_lossy(&data[*off..])).await.is_ok() {
        *off = data.len();
    }
}

// ---------------------------------------------------------------- host checks

/// Doctor's memory line. MemAvailable already excludes what kiln's running VMs hold
/// (`held`), so that is added back: otherwise every busy slot counts twice and a full
/// box always looks short.
fn memory_check(avail: u64, held: u64, max_vms: usize, vm_mem: u32) -> (bool, String) {
    let total = avail + held;
    let want = max_vms as u64 * vm_mem as u64;
    let note = if total < want { "; not enough for all slots at once" } else { "" };
    let running = if held > 0 { format!(" (+{held} MB in running VMs)") } else { String::new() };
    (total >= vm_mem as u64, format!("{avail} MB available{running}, {max_vms} x {vm_mem} MB wanted{note}"))
}

/// Available KB column of `df -Pk` (header line, then one data line).
fn parse_df_kb(out: &str) -> Option<u64> {
    out.lines().nth(1)?.split_whitespace().nth(3)?.parse().ok()
}

pub async fn disk_free_gb(dir: &Path) -> Option<u64> {
    let out = Command::new("df").arg("-Pk").arg(dir).output().await.ok()?;
    Some(parse_df_kb(&String::from_utf8_lossy(&out.stdout))? / (1024 * 1024))
}

const MIN_DISK_GB: u64 = 15;

/// Why no VM may start right now, if so. The mirror cache is the usual
/// reclaimable disk hog, so a low-disk message names its size.
pub fn launch_gate(
    mem_avail_mb: u64,
    vm_mem_mb: u32,
    disk_free_gb: Option<u64>,
    mirror_mb: Option<u64>,
    cache_mb: Option<u64>,
) -> Option<String> {
    if mem_avail_mb < vm_mem_mb as u64 + 1024 {
        return Some(format!("not enough memory: {mem_avail_mb} MB free"));
    }
    disk_free_gb.filter(|&g| g < MIN_DISK_GB).map(|g| {
        let gb = |m: u64| m as f64 / 1024.0;
        let parts: Vec<String> =
            [mirror_mb.map(|m| format!("docker mirror cache {:.1} GB", gb(m))), cache_mb.map(|m| format!("repo caches {:.1} GB", gb(m)))]
                .into_iter()
                .flatten()
                .collect();
        let m = if parts.is_empty() { String::new() } else { format!(" ({})", parts.join(", ")) };
        format!("low disk: {g} GB free{m}")
    })
}

/// Memory and vCPUs still available for new VMs in one tick. QEMU allocates
/// guest RAM lazily, so MemAvailable alone says nothing about what running VMs
/// will still claim: budget against what is committed instead.
pub struct Budget {
    mem_mb: u64,
    cpus: u64,
    total_mb: u64,
    committed_mb: u64,
    committed_cpus: u64,
    max_cpus: u64,
}

impl Budget {
    pub fn new(total_mb: u64, committed_mb: u64, committed_cpus: u64, host_threads: u32) -> Self {
        // CI is bursty (builds spike, then idle), so vCPUs may oversubscribe threads by 1.5x.
        let max_cpus = host_threads as u64 * 3 / 2;
        Self {
            mem_mb: total_mb.saturating_sub(committed_mb).saturating_sub(2048),
            cpus: max_cpus.saturating_sub(committed_cpus),
            total_mb,
            committed_mb,
            committed_cpus,
            max_cpus,
        }
    }

    /// Grants up to `want` VMs of this size and reserves them; the reason when it grants fewer.
    pub fn take(&mut self, want: usize, mem_mb: u32, cpus: u32) -> (usize, Option<String>) {
        let (by_mem, by_cpu) = (self.mem_mb / mem_mb.max(1) as u64, self.cpus / cpus.max(1) as u64);
        let n = want.min(by_mem.min(by_cpu) as usize);
        self.mem_mb -= n as u64 * mem_mb as u64;
        self.cpus -= n as u64 * cpus as u64;
        let why = (n < want).then(|| {
            if by_mem <= by_cpu {
                format!("memory budget: {} GB committed of {} GB", self.committed_mb / 1024, self.total_mb / 1024)
            } else {
                format!("cpu budget: {} vCPUs committed of {}", self.committed_cpus, self.max_cpus)
            }
        });
        (n, why)
    }
}

/// Age and staleness against a runner release (GitHub stops serving runners ~30 days old).
fn image_age(baked_at: u64, version: &str, latest: Option<&str>, t: u64) -> (u64, bool) {
    let age = t.saturating_sub(baked_at) / 86400;
    (age, age > 25 || latest.is_some_and(|l| l != version))
}

/// images/base.json plus runner_latest, age_days, rebake (reason or null) and stale; null when
/// never baked. `cfg` supplies the bake settings (see `rebake_reason`).
pub fn image_info(data: &Path, latest: Option<String>, cfg: &crate::Config) -> serde_json::Value {
    let Some(mut v) = std::fs::read(images(data).join("base.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .filter(|v| v.is_object())
    else {
        return serde_json::Value::Null;
    };
    let (age, mut stale) =
        image_age(v["baked_at"].as_u64().unwrap_or(0), v["runner_version"].as_str().unwrap_or(""), latest.as_deref(), now());
    // The GitHub runner expires with its release; the GitLab and Gitea runners are pinned and never stale by age.
    stale &= crate::forge::effective(&cfg.forges, &cfg.repos).iter().any(|f| f.kind == crate::forge::Kind::GitHub);
    let rebake = rebake_reason(&v, &cfg.bake_node_versions, &cfg.bake_apt_packages);
    v["runner_latest"] = latest.into();
    v["age_days"] = age.into();
    v["stale"] = (stale || rebake.is_some()).into();
    v["rebake"] = rebake.into();
    v
}

#[derive(Serialize)]
pub struct Check {
    pub name: String,
    pub ok: bool,
    pub detail: String,
    /// The failure only means something is not up yet (set by whoever knows), so `soften` may hide it while starting.
    /// A credential, a scope, a hash mismatch or an unsafe `tailscale serve` is never soft.
    #[serde(skip)]
    soft: bool,
}

fn check(name: &str, ok: bool, detail: impl Into<String>) -> Check {
    Check { name: name.into(), ok, detail: detail.into(), soft: false }
}

/// `check`, whose failure (if any) is soft.
fn soft_check(name: &str, ok: bool, detail: impl Into<String>) -> Check {
    Check { soft: true, ..check(name, ok, detail) }
}

/// Whether a failure text says the network (DNS, a connection, a timeout) is not up, as opposed to a refusal
/// by a server that answered (a revoked token, a missing scope) or a local fault.
fn net_down(detail: &str) -> bool {
    let d = detail.to_ascii_lowercase();
    ["dns error", "failed to lookup", "resolve", "error sending request", "connection", "timed out", "timeout", "waiting for the network"]
        .iter()
        .any(|k| d.contains(k))
}

/// While kiln is starting, a failing soft check that only waits for something (the network, tailscaled)
/// is reported as "starting: waiting for `what`: ..." and passes. After the grace period it fails
/// with its own text; any other failing check never softens.
fn soften(checks: &mut [Check], starting: bool, what: &str) {
    if starting {
        for c in checks.iter_mut().filter(|c| !c.ok && c.soft) {
            (c.ok, c.detail) = (true, crate::boot::waiting_for(what, &c.detail));
        }
    }
}

async fn output(bin: &str, args: &[&str]) -> Result<String> {
    // Every tailscale call is bounded: the CLI can wait forever on a wedged tailscaled.
    let o = if bin == platform::tailscale() {
        crate::web::tailscale(args).await?
    } else {
        Command::new(bin).args(args).output().await.with_context(|| format!("running {bin}"))?
    };
    if !o.status.success() {
        bail!("{bin} exited with {}", o.status);
    }
    Ok(String::from_utf8_lossy(&o.stdout).to_string())
}

/// The GitHub forge's doctor checks.
async fn doctor_github(app: &App, gh: &crate::github::Gh, out: &mut Vec<Check>) {
    let src = gh.source();
    if let Some(a) = gh.app() {
        if let Err(e) = gh.discover().await {
            out.push(check("app discovery", false, format!("{e:#}")));
        }
        out.push(match gh.app_info(&a).await {
            Ok(v) => check("github app", true, format!("{} (id {})", v["slug"].as_str().unwrap_or("?"), a.id)),
            Err(e) => check("github app", false, format!("{e:#}")),
        });
        let n = a.names.read().unwrap().len();
        out.push(if n > 0 {
            check("app installations", true, format!("{n} repo(s)"))
        } else {
            check("app installations", false, format!("installed on no repo: {}/installations/new", a.html_url))
        });
    } else {
        out.push(match (gh.has_token(), src) {
            (false, _) => check("token", false, "no token: set one in the dashboard, KILN_GITHUB_TOKEN, or `gh auth login`"),
            (true, "gh") => check(
                "token",
                true,
                "from `gh auth token`; a keyring may be locked after a headless reboot, save it from the dashboard instead",
            ),
            (true, s) => check("token", true, format!("source: {s}")),
        });
    }
    // A read per permission kiln needs; 403/404 on one names the missing permission
    // (fine-grained tokens) instead of a generic API failure.
    const NEEDS: [(&str, &str); 3] = [
        ("actions/runners?per_page=1", "Administration: write (register runners)"),
        ("actions/runs?per_page=1", "Actions: read and write (find queued jobs)"),
        ("commits?per_page=1", "Contents: read (verify cache-writer pushes)"),
    ];
    for repo in &app.repos() {
        let (mut missing, mut errs) = (vec![], vec![]);
        for (path, perm) in NEEDS {
            match gh.raw(reqwest::Method::GET, &format!("repos/{repo}/{path}"), None).await {
                // 409: commits of an empty repo; the permission is there.
                Ok(r) if r.status == 200 || r.status == 409 => {}
                Ok(r) if matches!(r.status, 403 | 404) => missing.push(perm),
                Ok(r) => errs.push(format!("{path} returned {}", r.status)),
                Err(e) => errs.push(format!("{path}: {e:#}")),
            }
        }
        let mut why = vec![];
        if !missing.is_empty() {
            why.push(format!("token lacks {} (or the repo is not visible to it)", missing.join(", ")));
        }
        why.extend(errs);
        // Reads can pass while GitHub refuses to register runners: exercise the write path too.
        let (reg_ok, reg) = gh.registration_probe(repo).await;
        if !reg_ok {
            why.push(reg.clone());
        }
        out.push(if why.is_empty() {
            check(&format!("repo {repo}"), true, format!("runners, actions and contents reachable; {reg}"))
        } else {
            check(&format!("repo {repo}"), false, why.join("; "))
        });
    }
    if let Some(t) = *gh.expires.lock().unwrap() {
        let days = t.saturating_sub(now()) / 86400;
        let detail =
            if t <= now() { "expired".to_string() } else { format!("{}expires in {days} days", if days < 14 { "warning: " } else { "" }) };
        out.push(check("token expiry", days >= 7, detail));
    }
}

/// Host prerequisites, for `kiln doctor` and GET /api/doctor.
/// `cli`: run from `kiln doctor`, where a `kiln serve` may be running next to us.
pub async fn doctor(app: &App, cli: bool) -> Vec<Check> {
    let cfg = app.cfg();
    let mut out = vec![];

    let (ok, detail) = platform::hypervisor();
    out.push(check(if platform::MACOS { "hvf" } else { "kvm" }, ok, detail));

    // `kiln doctor` runs without app.notify filled, so read the file the service reads.
    out.push(match crate::notify::load(&app.data) {
        Ok(d) if d.is_empty() => {
            check("notifications", true, "warning: no destinations: nobody is told when a job fails (Settings › Notifications)")
        }
        Ok(d) => check("notifications", true, format!("{} destination(s)", d.len())),
        Err(e) => check("notifications", false, e),
    });

    for bin in [GUEST.qemu, "qemu-img", "xorriso", "curl", platform::tailscale()] {
        // The macOS app's CLI is .../Tailscale.app/Contents/MacOS/Tailscale.
        let name = bin.rsplit('/').next().unwrap_or(bin).to_ascii_lowercase();
        out.push(match output(bin, &["--version"]).await {
            Ok(v) => check(&name, true, v.lines().next().unwrap_or("").to_string()),
            Err(e) => check(&name, false, format!("{e:#}")),
        });
    }

    // `-version` exits right after the options are parsed, and a QEMU without seccomp
    // rejects `-sandbox` while parsing.
    // seccomp is Linux-only: macOS QEMU runs without `-sandbox` (see vm::qemu).
    if !platform::MACOS {
        out.push(match output(GUEST.qemu, &["-sandbox", SANDBOX, "-version"]).await {
            Ok(_) => check("qemu sandbox", true, "seccomp: no exec, setuid or obsolete syscalls in job VMs"),
            Err(e) => check("qemu sandbox", false, format!("QEMU rejects -sandbox (built without seccomp?), so VMs fail to start: {e:#}")),
        });
    }
    let (ok, detail) = crate::confine::probe();
    out.push(check("landlock", ok, detail));

    let disk = disk_free_gb(&app.data).await;
    out.push(match disk {
        Some(g) => check("disk", g >= MIN_DISK_GB, format!("{g} GB free (need {MIN_DISK_GB})")),
        None => check("disk", false, "df failed"),
    });

    let (ok, detail) = memory_check(platform::mem_avail_mb(), crate::host::vms_mb(), cfg.max_vms, cfg.vm_mem_mb);
    out.push(check("memory", ok, detail));
    let psi = crate::resil::memory_psi();
    let held = crate::resil::pressure_gate("memory", psi, crate::resil::PSI_HOLD_PCT);
    out.push(match (psi, held) {
        (_, Some(m)) => check("memory pressure", false, m),
        (Some(p), None) => check(
            "memory pressure",
            true,
            format!("{p:.0}% of the last 10 s stalled on memory (launches hold above {:.0}%)", crate::resil::PSI_HOLD_PCT),
        ),
        (None, None) => check("memory pressure", true, "not measured (no /proc/pressure/memory)"),
    });
    let running = app.vms.lock().unwrap().iter().filter(|v| v.state == State::Busy).count();
    for (res, limit) in [("cpu", cfg.psi_hold_cpu), ("io", cfg.psi_hold_io)] {
        let name = format!("{res} pressure");
        let p = crate::resil::psi(res);
        out.push(match (limit, p) {
            (0, _) => check(&name, true, format!("hold off (psi_hold_{res} = 0)")),
            (_, None) => check(&name, true, format!("not measured (no /proc/pressure/{res})")),
            (l, Some(p)) => match crate::resil::load_gate(res, Some(p), l, running) {
                Some(m) => check(&name, false, m),
                None => check(&name, true, format!("{p:.0}% of the last 10 s stalled (launches hold above {l}% while a VM runs)")),
            },
        });
    }
    let (ok, detail) = crate::resil::io_uring_check();
    out.push(check("io_uring", ok, detail));
    if !platform::MACOS {
        let (ok, detail) = crate::resil::scope_check().await;
        out.push(check("vm cgroups", ok, detail));
    }

    app.gh.refresh_latest().await;
    let info = image_info(&app.data, app.gh.latest_cached(), &cfg);
    out.push(if !image_ready(&app.data) {
        check("image", false, "not baked: run `kiln bake`")
    } else {
        let node = info["node_versions"]
            .as_array()
            .map_or("24 (older image)".into(), |a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(", "));
        let facts = format!("runner {}, node {node}, {} days old", info["runner_version"], info["age_days"]);
        if let Some(why) = info["rebake"].as_str() {
            check("image", false, format!("rebake needed: {why} ({facts})"))
        } else if info["stale"] == true {
            check("image", true, format!("warning: stale: {facts} (runner latest {})", info["runner_latest"]))
        } else {
            check("image", true, facts)
        }
    });

    // While the box is starting and the network is not up, what needs the network is "starting", not failed.
    let waiting_net =
        if cli { crate::boot::starting() && !crate::boot::dns_ok(&probe_host(&cfg)).await } else { crate::boot::waiting_for_network() };
    let net_from = out.len();
    // Credential, permissions and expiry, per configured forge.
    for f in app.forges.all() {
        match &*f {
            crate::forge::Forge::GitHub(g) => doctor_github(app, &g.gh, &mut out).await,
            crate::forge::Forge::Gitea(g) => {
                let cfgs = crate::forge::effective(&cfg.forges, &cfg.repos);
                let repos = cfgs.iter().find(|c| c.id == g.id()).map(|c| g.repos(c)).unwrap_or_default();
                out.extend(g.doctor(&repos).await.into_iter().map(|(n, ok, d)| check(&n, ok, d)));
            }
            crate::forge::Forge::GitLab(g) => {
                let cfgs = crate::forge::effective(&cfg.forges, &cfg.repos);
                let repos = cfgs.iter().find(|c| c.id == g.id()).map(|c| g.repos(c)).unwrap_or_default();
                out.extend(g.doctor(&repos).await.into_iter().map(|(n, ok, d)| check(&n, ok, d)));
            }
        }
    }

    // Only a failure that reads as "the network is not up" may soften: a revoked token or a missing scope stays red.
    out[net_from..].iter_mut().for_each(|c| c.soft = net_down(&c.detail));
    soften(&mut out[net_from..], waiting_net, "the network");

    let (ok, detail) = crate::mirror::check(app).await;
    // Not started yet, or waiting for DNS, is "starting"; a bad download hash or a busy port is not.
    let mirror_soft = detail.starts_with("not running") || net_down(&detail);
    out.push(Check { soft: mirror_soft, ..check("docker mirror", ok, detail) });
    let last = out.len() - 1;
    soften(&mut out[last..], crate::boot::starting(), "the docker mirror");

    if !platform::MACOS {
        out.push(gha_doctor_row(&cfg, &info).await);
        let last = out.len() - 1;
        soften(&mut out[last..], crate::boot::starting(), "the Actions cache");
    }

    // Cached unless run from the CLI; a failure only matters when jobs are filtered.
    out.push(match egress_ready(app, cli).await {
        Ok(()) => check("filtered egress", true, "jobs reach the internet and the mirror only"),
        // Retried by the scheduler: only "waiting for the network" is not a failure while kiln is still starting.
        Err(e) if cfg.egress == "filtered" => Check { soft: e.starts_with(NET_WAIT), ..check("filtered egress", false, e) },
        Err(e) => check("filtered egress", true, format!("unavailable (jobs run with open egress): {e}")),
    });
    let last = out.len() - 1;
    soften(&mut out[last..], crate::boot::starting(), "filtered egress");

    let ts_from = out.len();
    let mut no_certs = false;
    out.push(match crate::web::tailscale(&["status", "--json"]).await {
        Ok(o) if o.status.success() => {
            let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap_or_default();
            no_certs = crate::web::no_certs(&v);
            let st = v["BackendState"].as_str().unwrap_or("unknown");
            soft_check("tailscale up", st == "Running", format!("BackendState {st}"))
        }
        Ok(o) => soft_check("tailscale up", false, format!("tailscale exited with {}", o.status)),
        Err(e) => soft_check("tailscale up", false, format!("{e:#}")),
    });
    // An unsafe serve config always shows (never soft); an unreadable one is soft only while tailscaled may not be up yet.
    // Otherwise a tailnet without certs says so, as "not served" would read as merely not set up.
    match crate::web::serve_doctor(&app.data).await {
        (false, detail, soft) => out.push(Check { soft, ..check("tailscale serve", false, detail) }),
        _ if no_certs => out.push(check("tailscale HTTPS", true, "unavailable on this tailnet (DNS › HTTPS Certificates is off)")),
        (ok, detail, _) => out.push(check("tailscale serve", ok, detail)),
    }
    // tailscaled starts in parallel with kiln and needs a moment before it reports Running.
    soften(&mut out[ts_from..], crate::boot::starting(), "tailscaled");

    // An old unit (TimeoutStopSec=30) would SIGKILL kiln mid-cleanup: the grace is clamped.
    if let Some(t) = crate::unit_stop_timeout().await {
        out.push(match crate::unit_timeout_problem(cfg.stop_grace_secs, Some(t)) {
            Some(p) => check("kiln.service", false, p),
            None if t == u64::MAX => check("kiln.service", true, "TimeoutStopSec=infinity"),
            None => {
                check("kiln.service", true, format!("TimeoutStopSec={t}s fits stop_grace_secs ({} s) and cleanup", cfg.stop_grace_secs))
            }
        });
    }

    // QEMU processes of ours that no VM record accounts for (e.g. after a crash).
    let vms_dir = format!("{}/", app.data.join("vms").display());
    let active: Vec<String> = app.vms.lock().unwrap().iter().filter(|v| v.state.is_active()).map(|v| v.id.clone()).collect();
    let (qemus, stray) = count_qemus(&platform::process_cmdlines(), &vms_dir, &active);
    let serving =
        cli && tokio::time::timeout(Duration::from_secs(1), tokio::net::TcpStream::connect(&cfg.listen)).await.is_ok_and(|r| r.is_ok());
    out.push(if qemus > 0 && serving {
        check("stray qemu", true, format!("{qemus} qemu process(es) owned by running kiln serve"))
    } else if stray > 0 {
        check(
            "stray qemu",
            false,
            format!(
                "{stray} qemu process(es) running from {vms_dir} that no active VM owns (expected only if another kiln serve is running jobs)"
            ),
        )
    } else {
        check("stray qemu", true, "none")
    });
    out
}

/// (ok, detail) of the doctor's `actions cache` row. `image` is base.json's `gha_cache` (None: no image, or a hand-made one);
/// an unsupported image is a warning, not a failure: jobs on it use GitHub's cache as before.
fn gha_doctor(on: bool, listening: bool, image: Option<&str>, runner: &str) -> (bool, String) {
    // The listener is also the Results proxy of every patched image (artifacts), so it matters with the cache off too.
    if !listening {
        return (
            false,
            format!("nothing answers on 127.0.0.1:{} (starts with `kiln serve`; patched images' artifacts need it)", crate::ghacache::PORT),
        );
    }
    let l = format!("listener on 127.0.0.1:{} answering", crate::ghacache::PORT);
    if !on {
        return (true, format!("{l}; local cache off (jobs use GitHub's cache)"));
    }
    match image {
        Some("patched") => (true, format!("{l}; image patched for runner {runner}")),
        Some(why) => (true, format!("warning: {l}, but the image is {why}: jobs use GitHub's cache")),
        None => (true, format!("warning: {l}, but the image does not record a runner patch: rebake it (jobs use GitHub's cache)")),
    }
}

async fn gha_doctor_row(cfg: &crate::Config, info: &serde_json::Value) -> Check {
    let listening = {
        let url = format!("http://127.0.0.1:{}/_kiln/ping", crate::ghacache::PORT);
        let c = reqwest::Client::builder().timeout(Duration::from_secs(2)).build();
        match c {
            Ok(c) => c.get(url).send().await.is_ok_and(|r| r.status() == reqwest::StatusCode::NO_CONTENT),
            Err(_) => false,
        }
    };
    let runner = info["runner_version"].as_str().unwrap_or("?");
    let (ok, detail) = gha_doctor(cfg.gha_cache, listening, image_gha_cache(info), runner);
    // Not up yet while kiln starts: soft, like the docker mirror.
    Check { soft: !ok, ..check("actions cache", ok, detail) }
}

/// Does a QEMU process still run from VM `id`'s directory (see `count_qemus`)?
fn qemu_alive(cmdlines: &[String], vms_dir: &str, id: &str) -> bool {
    let mine = format!("{vms_dir}{id}/q/");
    cmdlines
        .iter()
        .any(|c| c.split(['\0', ' ']).next().unwrap_or("").rsplit('/').next().unwrap_or("").starts_with("qemu-system") && c.contains(&mine))
}

/// (qemu processes under `vms_dir`, those whose `<id>/q/` path is no active VM's). Only argv[0]
/// `qemu-system*` counts: rootlesskit and its `/proc/self/exe` helper carry QEMU's command line as arguments.
fn count_qemus(cmdlines: &[String], vms_dir: &str, active: &[String]) -> (usize, usize) {
    let ours: Vec<&String> = cmdlines
        .iter()
        .filter(|c| {
            let argv0 = c.split(['\0', ' ']).next().unwrap_or("");
            argv0.rsplit('/').next().unwrap_or("").starts_with("qemu-system") && c.contains(vms_dir)
        })
        .collect();
    let owned = |c: &str| c.split(vms_dir).skip(1).any(|r| r.split_once("/q/").is_some_and(|(id, _)| active.iter().any(|a| a == id)));
    (ours.len(), ours.iter().filter(|c| !owned(c)).count())
}

#[cfg(test)]
mod tests {
    #[test]
    fn stray_qemu_counts_only_unowned_qemu_processes() {
        let d = "/data/vms/";
        let q = |id: &str| format!("/usr/bin/qemu-system-x86_64\0-drive\0file={d}{id}/q/disk.qcow2");
        let wrap = |p: &str, id: &str| format!("{p}\0--\0{}", q(id).replace('\0', " "));
        let active = vec!["kiln-1".to_string()];
        let one_vm = [wrap("rootlesskit", "kiln-1"), wrap("/proc/self/exe", "kiln-1"), q("kiln-1")];
        assert_eq!(count_qemus(&one_vm, d, &active), (1, 0));
        let orphan = [one_vm[2].clone(), q("kiln-9")];
        assert_eq!(count_qemus(&orphan, d, &active), (2, 1));
        let foreign = ["qemu-system-x86_64\0-drive\0file=/home/u/vm/q/disk".to_string()];
        assert_eq!(count_qemus(&foreign, d, &active), (0, 0));
    }

    #[tokio::test]
    async fn cancelling_a_gitlab_pipeline_kills_its_active_vms() {
        let app = crate::test_app("kill-pipeline");
        let vm = |id: &str, pipeline: u64, state: &str| -> Vm {
            let mut v: Vm = serde_json::from_value(serde_json::json!({
                "id": id, "repo": "gitlab:acme/demo", "runner_id": 1, "state": state, "job": "t", "result": null,
                "started": 1, "busy_since": 2, "ended": null, "note": null
            }))
            .unwrap();
            let mut run = Run::default();
            run.links.run = Some(format!("https://gl.example.org/acme/demo/-/pipelines/{pipeline}"));
            v.run = Some(run);
            v
        };
        let kill = Arc::new(tokio::sync::Notify::new());
        let other = Arc::new(tokio::sync::Notify::new());
        app.kills.lock().unwrap().insert("kiln-1-0".into(), kill.clone());
        app.kills.lock().unwrap().insert("kiln-1-1".into(), other.clone());
        let late = Arc::new(tokio::sync::Notify::new());
        app.kills.lock().unwrap().insert("kiln-1-2".into(), late.clone());
        let mut started_late = vm("kiln-1-2", 0, "busy");
        (started_late.run, started_late.job_id) = (None, Some("555".into()));
        app.vms.lock().unwrap().extend([vm("kiln-1-0", 127, "busy"), vm("kiln-1-1", 1270, "busy"), started_late]);
        assert_eq!(kill_pipeline(&app, "gitlab:acme/demo", 127, &["555".into()]), 2, "127 is not 1270; 555 started since the last poll");
        assert!(tokio::time::timeout(Duration::from_millis(50), late.notified()).await.is_ok());
        assert!(tokio::time::timeout(Duration::from_millis(50), kill.notified()).await.is_ok());
        assert!(tokio::time::timeout(Duration::from_millis(50), other.notified()).await.is_err());
    }

    /// A `qemu-img` that logs its argv and answers per the files next to it: `mode` (ok | fail | lock) for any command,
    /// `info.json` for `info`. No process-global state, so tests run side by side.
    fn fake_qemu(dir: &Path) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let bin = dir.join("qemu-img");
        std::fs::write(
            &bin,
            "#!/bin/sh\nd=$(dirname \"$0\"); echo \"$@\" >> \"$d/argv\"\n[ \"$1\" = info ] && { cat \"$d/info.json\"; exit 0; }\n\
             case $(cat \"$d/mode\" 2>/dev/null) in\n fail) echo 'Could not write to the backing file' >&2; exit 1;;\n \
             lock) echo 'qemu-img: Failed to get \"write\" lock' >&2; exit 1;;\nesac\nexit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        std::fs::write(dir.join("mode"), "ok").unwrap();
        bin
    }

    /// An app whose `qemu-img` is the fake, serving acme/demo; returns the fake's directory.
    fn cache_app(name: &str) -> (Arc<App>, PathBuf) {
        let d = std::env::temp_dir().join(format!("kiln-test-cache-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let cfg = crate::Config { repos: vec!["acme/demo".into()], cache_gb: 1, ..crate::Config::default() };
        let mut app = App::for_tests();
        let a = Arc::get_mut(&mut app).unwrap();
        a.qemu_img = fake_qemu(&d);
        *a.cfg.write().unwrap() = cfg;
        std::fs::create_dir_all(app.data.join("cache")).unwrap();
        (app, d)
    }

    fn mode(d: &Path, m: &str) {
        std::fs::write(d.join("mode"), m).unwrap();
    }

    #[tokio::test]
    async fn commit_pending_commits_resets_or_keeps_parked() {
        let (app, d) = cache_app("commit");
        let (pending, backing) = (pending_file(&app.data, "acme/demo"), cache_file(&app.data, "acme/demo"));
        let park = || {
            std::fs::write(&pending, "overlay").unwrap();
            std::fs::write(&backing, "cache").unwrap();
        };
        let committing = || app.committing.lock().unwrap().len();
        // 1. success
        park();
        assert_eq!(commit_pending(&app, "acme/demo", "").await, Some((CacheUse::Committed, None)));
        assert!(!pending.exists() && backing.exists() && committing() == 0);
        assert!(std::fs::read_to_string(d.join("argv")).unwrap().contains(&format!("commit -q {}", pending.display())));
        // 2. a failed commit resets the cache and surfaces it
        park();
        mode(&d, "fail");
        let (c, n) = commit_pending(&app, "acme/demo", "").await.unwrap();
        assert_eq!(c, CacheUse::Discarded);
        assert!(n.unwrap().starts_with("cache commit failed, cache reset: "));
        assert!(!pending.exists() && !backing.exists() && committing() == 0);
        assert!(app.notices.lock().unwrap().values().any(|(k, m)| *k == "cache" && m.contains("cache commit failed for acme/demo")));
        // 3. a lock refusal keeps the overlay parked, and a later commit works (and clears the notice)
        park();
        mode(&d, "lock");
        let (c, n) = commit_pending(&app, "acme/demo", "").await.unwrap();
        assert_eq!((c, n.as_deref()), (CacheUse::Committed, Some("cache queued: still in use, saving shortly")));
        assert!(pending.exists() && backing.exists() && committing() == 0);
        mode(&d, "ok");
        assert_eq!(commit_pending(&app, "acme/demo", "").await, Some((CacheUse::Committed, None)));
        assert!(app.notices.lock().unwrap().is_empty());
        // 4. a reader of the same repo (any case) holds the commit back; its own id does not
        park();
        app.vms.lock().unwrap().push(Vm { repo: "ACME/Demo".into(), cache: CacheUse::Read, ..vm("rd", State::Busy, None) });
        assert_eq!(commit_pending(&app, "acme/demo", "").await, None);
        assert!(pending.exists());
        assert_eq!(commit_pending(&app, "acme/demo", "rd").await, Some((CacheUse::Committed, None)));
        // 5. while a commit runs (the key is held): nothing else starts, attaches or clears
        park();
        app.committing.lock().unwrap().insert("acme/demo".into());
        assert_eq!(commit_pending(&app, "acme/demo", "").await, None);
        app.vms.lock().unwrap().push(vm("late", State::Booting, None));
        assert_eq!(setup_cache(&app, "late", "acme/demo", &d.join("late"), 1).await, None);
        assert!(app.vms.lock().unwrap().iter().find(|v| v.id == "late").unwrap().cache_note.as_deref().unwrap().starts_with("cache busy"));
        assert!(clear_cache(&app, "acme/demo").is_err());
        app.committing.lock().unwrap().clear();
        app.vms.lock().unwrap().clear();
        // 6b. a parked overlay that cannot be removed (here a non-empty directory) fails the clear
        std::fs::remove_file(pending_file(&app.data, "acme/demo")).ok();
        std::fs::create_dir_all(pending_file(&app.data, "acme/demo").join("x")).unwrap();
        std::fs::write(cache_file(&app.data, "acme/demo"), b"c").unwrap();
        assert!(clear_cache(&app, "acme/demo").is_err());
        assert!(cache_file(&app.data, "acme/demo").exists(), "nothing is cleared half way");
        std::fs::remove_dir_all(pending_file(&app.data, "acme/demo")).unwrap();
        assert!(clear_cache(&app, "acme/demo").is_ok());
        // 7. repo `x` and repo `x.pending` never share a parked file
        assert_ne!(pending_file(&app.data, "acme/x"), pending_file(&app.data, "acme/x.pending"));
        assert_ne!(pending_file(&app.data, "acme/x.pending"), cache_file(&app.data, "acme/x.pending"));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 6. A cache that grew past 1.2x its size is reset after a good commit.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_cache_that_grew_too_big_is_reset_after_the_commit() {
        let (app, d) = cache_app("grew");
        let (pending, backing) = (pending_file(&app.data, "acme/demo"), cache_file(&app.data, "acme/demo"));
        std::fs::write(&pending, "overlay").unwrap();
        let f = std::fs::File::create(&backing).unwrap();
        let len = (1.3 * (1u64 << 30) as f64) as i64;
        assert_eq!(unsafe { libc::posix_fallocate(std::os::unix::io::AsRawFd::as_raw_fd(&f), 0, len) }, 0);
        let (c, n) = commit_pending(&app, "acme/demo", "").await.unwrap();
        assert_eq!(c, CacheUse::Committed);
        assert!(n.unwrap().contains("grew past"));
        assert!(!backing.exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A trusted job ends `Committed` through the real header check; the same job under a cold verdict leaves no file.
    #[tokio::test]
    async fn finish_cache_commits_through_the_header_check_on_a_gated_forge() {
        use crate::forge::{Forge, ForgeCfg, ForgeId, Kind};
        let (gh, gl) = (Mock::github().await, Mock::start().await);
        let (mut app, d) = cache_app("gated-commit");
        let _ = &gh;
        let a = Arc::get_mut(&mut app).unwrap();
        let cfg = ForgeCfg {
            id: ForgeId::new("gl").unwrap(),
            kind: Kind::GitLab,
            url: Some("https://gitlab.example.org".into()),
            credential: None,
            network: None,
            repos: vec![],
            extra: Default::default(),
        };
        let g = crate::forge::gitlab::GitLab::for_mock(&cfg, &a.data, &gl.base, "tok");
        a.forges.insert(cfg, Forge::GitLab(Box::new(g)));
        gl.route("GET", "/api/v4/projects/acme%2Fdemo", 200, crate::forge_test_mock::fixture_in("gitlab", "project.json"));
        gl.route("GET", "/api/v4/projects/1/repository/branches/ci", 200, crate::forge_test_mock::fixture_in("gitlab", "branch_ci.json"));
        let mut job = (1..=4)
            .flat_map(|n| {
                serde_json::from_str::<Vec<serde_json::Value>>(&crate::forge_test_mock::fixture_in("gitlab", &format!("jobs_p{n}.json")))
                    .unwrap()
            })
            .find(|j| j["id"] == 215)
            .unwrap();
        job["id"] = 42.into();
        job["status"] = "success".into();
        job["ref"] = "main".into();
        job["tag"] = false.into();
        job["pipeline"]["source"] = "push".into();
        gl.route("GET", "/api/v4/projects/1/repository/branches/main", 200, crate::forge_test_mock::fixture_in("gitlab", "branch_ci.json"));
        gl.route("GET", "/api/v4/projects/1/jobs/42", 200, job.to_string());
        let backing = cache_file(&app.data, "gl:acme/demo");
        std::fs::create_dir_all(backing.parent().unwrap()).unwrap();
        std::fs::write(
            d.join("info.json"),
            serde_json::json!({"format": "qcow2", "format-specific": {"type": "qcow2", "data": {"corrupt": false}},
            "backing-filename": backing.to_str(), "backing-filename-format": "qcow2"})
            .to_string(),
        )
        .unwrap();
        let ran = |id: &str, verdict: &str, jid: &str| {
            let dir = app.data.join("vms").join(id);
            std::fs::create_dir_all(qemu_dir(&dir)).unwrap();
            std::fs::write(qemu_dir(&dir).join("cache.qcow2"), "overlay").unwrap();
            app.vms.lock().unwrap().push(Vm {
                repo: "gl:acme/demo".into(),
                job: Some("build".into()),
                result: Some("Succeeded".into()),
                job_id: Some("42".into()),
                verdict: Some((verdict.into(), jid.into())),
                starts: 1,
                cache: CacheUse::Read,
                ..vm(id, State::Done, None)
            });
            dir
        };
        for (id, verdict, jid, want) in [
            ("ok", "ok", "42", CacheUse::Committed),
            ("cold", "cold", "42", CacheUse::Discarded),
            ("other", "ok", "41", CacheUse::Discarded),
        ] {
            let dir = ran(id, verdict, jid);
            finish_cache(&app, id, "gl:acme/demo", &dir, true).await;
            let v = app.vms.lock().unwrap().iter().find(|v| v.id == id).cloned().unwrap();
            assert_eq!(v.cache, want, "{id}: {:?}", v.cache_note);
            assert!(!qemu_dir(&dir).join("cache.qcow2").exists(), "{id}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_failed_token_scrub_discards_the_overlay_on_the_host() {
        let mut v = Vm { cache: CacheUse::Read, ..vm("kiln-5-0", State::Busy, None) };
        scrub_failed(&mut v);
        assert_eq!(v.cache, CacheUse::Discarded);
        assert!(v.cache_note.as_deref().unwrap().contains("scrub"));
        // No proof of a scrub after a job: discarded; a VM that never ran a job is left alone.
        let mut v = Vm { cache: CacheUse::Read, job: Some("t".into()), ..vm("kiln-5-2", State::Done, None) };
        unscrubbed(&mut v);
        assert_eq!(v.cache, CacheUse::Discarded);
        let mut v = Vm { cache: CacheUse::Read, job: None, ..vm("kiln-5-3", State::Done, None) };
        unscrubbed(&mut v);
        assert_eq!(v.cache, CacheUse::Read);
        // Nothing to discard without an overlay: the record stays as it was.
        let mut v = Vm { cache: CacheUse::None, ..vm("kiln-5-1", State::Busy, None) };
        scrub_failed(&mut v);
        assert_eq!((v.cache, v.cache_note), (CacheUse::None, None));
    }

    #[test]
    fn a_cold_or_refused_verdict_discards_the_overlay_on_the_host() {
        use crate::forge::{Call, Verdict};
        let vm = || -> Vm {
            serde_json::from_value(serde_json::json!({
                "id": "kiln-5-0", "repo": "acme/kiln", "runner_id": 1, "state": "busy", "job": "t", "result": null,
                "started": 1, "busy_since": 2, "ended": null, "note": null, "cache": "read"
            }))
            .unwrap()
        };
        let say = |v, why: &str| Verdict { v, why: why.into(), failure: false };
        let mut ok = vm();
        ok.job_id = Some("7".into());
        apply_verdict(&mut ok, "7", &say(Call::Ok, ""));
        assert_eq!((ok.cache, ok.note), (CacheUse::Read, None));
        assert_eq!(ok.verdict, Some(("ok".into(), "7".into())));
        // A verdict for another id than the bound one is not recorded.
        let mut other = vm();
        other.job_id = Some("8".into());
        apply_verdict(&mut other, "7", &say(Call::Ok, ""));
        assert_eq!(other.verdict, None);
        let mut cold = vm();
        apply_verdict(&mut cold, "7", &say(Call::Cold, "tag or release"));
        assert_eq!((cold.cache, cold.cache_note.as_deref(), cold.note), (CacheUse::Discarded, Some("cache not saved: cold run"), None));
        let mut no = vm();
        apply_verdict(&mut no, "7", &say(Call::Refuse, "unknown job source"));
        assert_eq!((no.cache, no.note.as_deref()), (CacheUse::Discarded, Some("refused: unknown job source")));
        assert!(no.refused() && !no.refused_by_failure(), "a policy refusal stays silent");
        let mut bad = vm();
        bad.job_id = Some("7".into());
        apply_verdict(&mut bad, "7", &Verdict { failure: true, ..say(Call::Refuse, "verdict timed out") });
        assert!(bad.refused_by_failure(), "a timeout is kiln failing closed");
    }

    #[test]
    fn a_vms_own_qemu_is_found_by_its_directory() {
        let d = "/data/vms/";
        let c = |s: &str| vec![s.to_string()];
        assert!(qemu_alive(&c("/usr/bin/qemu-system-x86_64 -drive file=/data/vms/kiln-1-0/q/disk.qcow2"), d, "kiln-1-0"));
        assert!(!qemu_alive(&c("/usr/bin/qemu-system-x86_64 -drive file=/data/vms/kiln-1-00/q/disk.qcow2"), d, "kiln-1-0"));
        assert!(!qemu_alive(&c("rootlesskit /usr/bin/qemu-system-x86_64 /data/vms/kiln-1-0/q/disk"), d, "kiln-1-0"));
        assert!(!qemu_alive(&[], d, "kiln-1-0"));
    }

    #[test]
    fn only_a_job_kiln_itself_ended_is_lost() {
        let url = "https://github.com/o/n/actions/runs/12/job/34";
        assert_eq!((run_id(url), job_id(url)), (Some(12), Some(34)));
        assert_eq!(run_id("https://github.com/o/n/actions/runs/x"), None);
        let mut v = vm("a", State::Lost, None);
        assert!(lost_when(&v).is_some());
        v.result = Some("success".into());
        assert!(lost_when(&v).is_none(), "the runner reported a result");
        for (note, lost) in [
            ("job timeout after 60 min", false),
            ("kiln shutting down", true),
            ("kiln shutting down; kiln force-cancelled run 1: x", true),
            ("killed from dashboard", true),
            ("killed: the pipeline was cancelled", false),
            ("idle timeout: no job arrived", false),
        ] {
            let mut v = vm("a", State::Killed, None);
            v.note = Some(note.into());
            assert_eq!(lost_when(&v).is_some(), lost, "{note}");
        }
        assert!(lost_when(&vm("a", State::Failed, None)).is_none());
    }

    #[test]
    fn job_id_binds_once_and_a_second_id_discards_the_overlay() {
        let mut v: Vm = serde_json::from_value(serde_json::json!({
            "id": "kiln-5-0", "repo": "acme/kiln", "runner_id": 1, "state": "busy", "job": "t", "result": null,
            "started": 1, "busy_since": 2, "ended": null, "note": null, "cache": "read"
        }))
        .unwrap();
        assert_eq!(bind_job_id(&mut v, "7"), Bound::First);
        assert_eq!(bind_job_id(&mut v, "7"), Bound::Repeat);
        assert_eq!((v.job_id.as_deref(), v.cache), (Some("7"), CacheUse::Read));
        assert_eq!(bind_job_id(&mut v, "8"), Bound::Second);
        assert_eq!((v.job_id.as_deref(), v.cache), (Some("7"), CacheUse::Discarded), "the first id stays");
        assert_eq!(v.note.as_deref(), Some("killed: a second job reached this runner"));
    }

    #[test]
    fn registration_backoff_is_keyed_by_the_vms_forge() {
        assert_eq!(super::forge_id("acme/demo").as_str(), "github");
        assert_eq!(super::forge_id("gl:acme/demo").as_str(), "gl");
    }

    #[test]
    fn memory_check_counts_running_vms_once() {
        // Both slots busy on a 32 GB box: 8 GB free plus 16 GB in the two VMs is enough.
        let (ok, d) = super::memory_check(7941, 16_850, 2, 8192);
        assert!(ok && !d.contains("not enough"), "{d}");
        assert!(d.contains("+16850 MB in running VMs"), "{d}");
        // Idle box that can't fit every slot: warned, still ok while one VM fits.
        let (ok, d) = super::memory_check(12_000, 0, 2, 8192);
        assert!(ok && d.ends_with("not enough for all slots at once"), "{d}");
        // Not even one VM fits.
        assert!(!super::memory_check(4000, 0, 2, 8192).0);
    }

    use super::*;

    #[test]
    fn usage_is_seeded_once_and_corrupt_ledgers_are_kept() {
        let d = std::env::temp_dir().join(format!("kiln-test-usage_is_seeded_once_and_corrupt_ledgers_are_kept-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let day = 20_000 * 86400;
        std::fs::create_dir_all(d.join("vms/kiln-1-0")).unwrap();
        let v = Vm {
            id: "kiln-1-0".into(),
            busy_since: Some(day),
            done_at: Some(day + 90),
            ended: Some(day + 95),
            ..vm("x", State::Done, None)
        };
        write_meta(&d, &v);
        load_history(&d);
        load_history(&d); // a restart must not count the history again
        assert_eq!(usage_since(&d, 0), vec![[20_000, 4, 1, 2]]);
        // A job that was running when kiln died is counted once, at startup.
        std::fs::create_dir_all(d.join("vms/kiln-2-0")).unwrap();
        write_meta(&d, &Vm { id: "kiln-2-0".into(), busy_since: Some(day), ..vm("x", State::Busy, None) });
        load_history(&d);
        load_history(&d);
        assert_eq!(usage_since(&d, 0), vec![[20_000, 4, 2, 3]]);
        std::fs::write(d.join("usage.json"), "{oops").unwrap();
        record_usage(&d, &v);
        assert_eq!(std::fs::read_to_string(d.join("usage.json.corrupt")).unwrap(), "{oops");
        assert_eq!(usage_since(&d, 0), vec![[20_000, 4, 1, 2]]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_gitlab_only_ledger_is_seeded_once() {
        let d = std::env::temp_dir().join(format!("kiln-test-gl_only_ledger-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let day = 20_000 * 86400;
        std::fs::create_dir_all(d.join("vms/kiln-1-0")).unwrap();
        let v = Vm {
            id: "kiln-1-0".into(),
            repo: "gl:g/p".into(),
            busy_since: Some(day),
            done_at: Some(day + 90),
            ended: Some(day + 95),
            ..vm("x", State::Done, None)
        };
        write_meta(&d, &v);
        for _ in 0..3 {
            load_history(&d);
        }
        assert_eq!(usage_other_since(&d, 0), vec![(20_000, "gl".to_string(), 1, 2)]);
        assert!(!d.join("usage.json").exists(), "a GitLab-only kiln writes no GitHub ledger");
        // A job lost in a crash is counted once, and a mixed dir keeps both ledgers right.
        std::fs::create_dir_all(d.join("vms/kiln-2-0")).unwrap();
        write_meta(&d, &Vm { id: "kiln-2-0".into(), repo: "gl:g/p".into(), busy_since: Some(day), ..vm("x", State::Busy, None) });
        load_history(&d);
        load_history(&d);
        assert_eq!(usage_other_since(&d, 0), vec![(20_000, "gl".to_string(), 2, 3)]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn sockets_in_q_are_never_followed() {
        let d = std::env::temp_dir().join(format!("kiln-sq-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let _l = std::os::unix::net::UnixListener::bind(d.join("mon.sock")).unwrap();
        assert!(connect_own(&d.join("mon.sock")).await.is_ok());
        std::os::unix::fs::symlink(d.join("mon.sock"), d.join("planted.sock")).unwrap();
        assert!(connect_own(&d.join("planted.sock")).await.is_err(), "a symlink to another VM's socket");
        std::fs::write(d.join("file"), "").unwrap();
        assert!(connect_own(&d.join("file")).await.is_err());
        // A planted overlay symlink is refused before qemu-img ever reads it.
        std::os::unix::fs::symlink(d.join("file"), d.join("cache.qcow2")).unwrap();
        assert_eq!(
            overlay_header(&crate::App::for_tests(), &d.join("cache.qcow2"), &d.join("file")).await,
            Err("overlay is not a regular file".into())
        );
        // QEMU's whole environment is the allow list: run `env` through the same scrubbing.
        let os = |s: &str| std::ffi::OsString::from(s);
        let mut c = Command::new("env");
        let vars = [
            ("PATH", "/usr/bin:/bin"),
            ("HOME", "/h"),
            ("KILN_GITHUB_TOKEN", "t1"),
            ("GITLAB_TOKEN", "t2"),
            ("AWS_SECRET_ACCESS_KEY", "t3"),
        ];
        clean_env(&mut c, vars.map(|(k, v)| (os(k), os(v))));
        let out = c.output().await.unwrap().stdout;
        let mut seen: Vec<_> = String::from_utf8(out).unwrap().lines().map(String::from).collect();
        seen.sort();
        assert_eq!(seen, ["HOME=/h", "PATH=/usr/bin:/bin"], "only the allow list reaches QEMU");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn job_history_appends_prunes_skips_corrupt_lines_and_backfills_once() {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("kiln-test-job-history-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let now = crate::now();
        let job = |id: &str, repo: &str, ago: u64, secs: u64| Vm {
            id: id.into(),
            repo: repo.into(),
            cpus: 4,
            job: Some("build".into()),
            note: Some("branch main, a secret title".into()),
            job_url: Some("https://forge.example/x".into()),
            started: now - ago - 20,
            busy_since: Some(now - ago),
            done_at: Some(now - ago + secs),
            ended: Some(now - ago + secs + 3),
            ..vm(id, State::Done, None)
        };
        crate::history::append(&d, &job("a", "acme/demo", 100, 60));
        crate::history::append(&d, &job("b", "gl:g/p", 50, 30));
        let raw = std::fs::read_to_string(d.join("jobs.jsonl")).unwrap();
        assert_eq!(raw.lines().count(), 2);
        assert!(!raw.contains("forge.example") && !raw.contains("secret"), "no URLs, notes or titles: {raw}");
        assert_eq!(std::fs::metadata(d.join("jobs.jsonl")).unwrap().permissions().mode() & 0o777, 0o600);
        // A torn line, garbage and a blank line are skipped; the rest still reads.
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().append(true).open(d.join("jobs.jsonl")).unwrap();
        f.write_all(b"{\"id\":\"torn\n\nnot json\n").unwrap();
        crate::history::append(&d, &job("c", "acme/demo", 10, 5));
        let ids = |since| crate::history::read(&d, since).into_iter().map(|r| r.id).collect::<Vec<_>>();
        assert_eq!(ids(0), ["a", "b", "c"]);
        assert_eq!(ids(now - 30), ["b", "c"], "window by end time");
        // Prune: older than 90 days goes, and so does the garbage once the file is rewritten.
        crate::history::append(&d, &job("old", "acme/demo", 91 * 86400, 5));
        crate::history::prune_locked(&d, now);
        assert_eq!(ids(0), ["a", "b", "c"]);
        assert_eq!(std::fs::read_to_string(d.join("jobs.jsonl")).unwrap().lines().count(), 3);
        // A VM that never ran a job, or has not ended, is not a history row.
        crate::history::append(&d, &Vm { busy_since: None, ..job("n", "acme/demo", 1, 1) });
        crate::history::append(&d, &Vm { done_at: None, ended: None, ..job("n", "acme/demo", 1, 1) });
        assert_eq!(ids(0).len(), 3);
        // Backfill: every record on disk, none twice (a, b are already there).
        std::fs::create_dir_all(d.join("vms")).unwrap();
        for v in ["a", "b", "z"] {
            std::fs::create_dir_all(d.join("vms").join(v)).unwrap();
            write_meta(&d, &job(v, "acme/demo", 500, 5));
        }
        crate::history::backfill(&d, &load_history(&d));
        assert_eq!(ids(0), ["z", "a", "b", "c"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn job_history_is_seeded_from_every_record_on_first_start_only() {
        let d = std::env::temp_dir().join(format!("kiln-test-job-history-seed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let now = crate::now();
        for i in 0..150 {
            let id = format!("kiln-{i}-0");
            std::fs::create_dir_all(d.join("vms").join(&id)).unwrap();
            write_meta(
                &d,
                &Vm {
                    busy_since: Some(now - 1000 + i),
                    done_at: Some(now - 990 + i),
                    ended: Some(now - 980 + i),
                    cpus: 4,
                    ..vm(&id, State::Done, None)
                },
            );
        }
        load_history(&d);
        assert_eq!(crate::history::read(&d, 0).len(), 150, "all of them, not the newest 100");
        load_history(&d);
        assert_eq!(crate::history::read(&d, 0).len(), 150, "a restart adds nothing");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn other_forges_are_counted_in_their_own_file_and_never_touch_the_github_ledger() {
        let d = std::env::temp_dir().join(format!("kiln-test-usage-other-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let day = 20_000 * 86400;
        let job = |repo: &str, secs: u64| Vm {
            repo: repo.into(),
            cpus: 4,
            busy_since: Some(day),
            done_at: Some(day + secs),
            ..vm("x", State::Done, None)
        };
        record_usage(&d, &job("acme/demo", 61));
        let github = std::fs::read(d.join("usage.json")).unwrap();
        record_usage(&d, &job("gl:g/p", 61));
        record_usage(&d, &job("gl:g/p", 5));
        record_usage(&d, &job("ge:o/n", 600));
        assert_eq!(std::fs::read(d.join("usage.json")).unwrap(), github, "an older binary's ledger is untouched");
        assert_eq!(usage_since(&d, 0), vec![[20_000, 4, 1, 2]]);
        assert_eq!(usage_other_since(&d, 0), vec![(20_000, "ge".to_string(), 1, 10), (20_000, "gl".to_string(), 2, 3)]);
        assert!(usage_other_since(&d, 20_001).is_empty());
    }

    #[test]
    fn mixed_forges_split_usage_and_github_stays_byte_compatible() {
        let base = std::env::temp_dir().join(format!("kiln-test-usage-mixed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (alone, mixed) = (base.join("alone"), base.join("mixed"));
        for d in [&alone, &mixed] {
            std::fs::create_dir_all(d).unwrap();
        }
        let day = 20_000 * 86400;
        let job =
            |repo: &str| Vm { repo: repo.into(), cpus: 2, busy_since: Some(day), done_at: Some(day + 90), ..vm("x", State::Done, None) };
        record_usage(&alone, &job("acme/demo"));
        for repo in ["acme/demo", "gl:acme/demo", "ge:acme/demo"] {
            record_usage(&mixed, &job(repo));
        }
        assert_eq!(std::fs::read(mixed.join("usage.json")).unwrap(), std::fs::read(alone.join("usage.json")).unwrap());
        assert!(!alone.join("usage-other.json").exists(), "a GitHub-only kiln writes no new file");
        assert_eq!(usage_since(&mixed, 0), vec![[20_000, 2, 1, 2]]);
        assert_eq!(usage_other_since(&mixed, 0), vec![(20_000, "ge".to_string(), 1, 2), (20_000, "gl".to_string(), 1, 2)]);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn usage_counts_job_minutes_as_github_bills_them() {
        let d = std::env::temp_dir().join(format!("kiln-test-usage_counts_job_minutes_as_github_bills_them-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let day = 20_000 * 86400;
        let job = |busy, done, ended, cpus| Vm { busy_since: busy, done_at: done, ended, cpus, ..vm("a", State::Done, None) };
        record_usage(&d, &job(Some(day), Some(day + 61), Some(day + 3600), 4)); // held an hour after: 2 min
        record_usage(&d, &job(Some(day), None, Some(day + 5), 4)); // killed, no result: up to the end, at least 1
        record_usage(&d, &job(Some(day), Some(day + 600), Some(day + 610), 8));
        record_usage(&d, &job(None, None, Some(day + 9), 4)); // never ran a job: free
        assert_eq!(usage_since(&d, 20_000), vec![[20_000, 4, 2, 3], [20_000, 8, 1, 10]]);
        assert!(usage_since(&d, 20_001).is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn history_trusts_only_records_naming_their_own_directory() {
        let d =
            std::env::temp_dir().join(format!("kiln-test-history_trusts_only_records_naming_their_own_directory-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let rec = |dir: &str, id: &str| {
            std::fs::create_dir_all(d.join("vms").join(dir).join("q")).unwrap();
            std::fs::write(d.join("vms").join(dir).join("meta.json"), serde_json::to_vec(&vm(id, State::Busy, None)).unwrap()).unwrap();
        };
        // a QEMU that rewrote its record to point at another VM, or out of vms/
        rec("kiln-1-0", "kiln-2-0");
        rec("kiln-3-0", "..");
        rec("kiln-2-0", "kiln-2-0");
        std::fs::write(d.join("vms/kiln-2-0/q/disk.qcow2"), "x").unwrap();
        std::fs::write(d.join("keep"), "x").unwrap();
        let h = load_history(&d);
        assert_eq!(h.iter().map(|v| v.id.as_str()).collect::<Vec<_>>(), ["kiln-2-0"]);
        assert_eq!(h[0].state, State::Lost, "an active record is marked lost");
        assert!(!d.join("vms/kiln-2-0/q").exists(), "its QEMU files are cleaned up");
        assert!(d.join("keep").exists() && d.join("vms/kiln-1-0/meta.json").exists(), "forged ids delete nothing else");
        let m: Vm = serde_json::from_slice(&std::fs::read(d.join("vms/kiln-2-0/meta.json")).unwrap()).unwrap();
        assert_eq!(m.state, State::Lost);
        assert!(!d.join("vms/kiln-2-0/meta.json.tmp").exists());
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// A reboot kills every QEMU and rootlesskit without any cleanup: at the next start nothing of
    /// the VMs may be left, whatever state their records were in, and the records say what happened.
    #[test]
    fn a_reboot_leaves_no_secret_disk_or_namespace_state() {
        let d = std::env::temp_dir().join(format!("kiln-test-reboot_leftovers-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        for (id, state) in [("kiln-1-0", State::Busy), ("kiln-1-1", State::Idle), ("kiln-1-2", State::Done)] {
            let dir = d.join("vms").join(id);
            std::fs::create_dir_all(dir.join("q")).unwrap();
            std::fs::create_dir_all(d.join("rk").join(id)).unwrap();
            std::fs::write(d.join("rk").join(id).join("api.sock"), "").unwrap();
            // The SMBIOS secret files, the disk and an overlay.
            for f in ["jit", "jit.1", "disk.qcow2", "cache.qcow2"] {
                std::fs::write(dir.join("q").join(f), "secret").unwrap();
            }
            std::fs::write(dir.join("console.log"), "log").unwrap();
            std::fs::write(dir.join("meta.json"), serde_json::to_vec(&vm(id, state, None)).unwrap()).unwrap();
        }
        // rootlesskit state of a VM whose directory was pruned, and an interrupted probe.
        std::fs::create_dir_all(d.join("rk/kiln-0-9")).unwrap();
        std::fs::create_dir_all(d.join("egress-check/rk")).unwrap();
        let h = load_history(&d);
        let state = |id: &str| h.iter().find(|v| v.id == id).unwrap().state;
        assert_eq!([state("kiln-1-0"), state("kiln-1-1"), state("kiln-1-2")], [State::Lost, State::Lost, State::Done]);
        for id in ["kiln-1-0", "kiln-1-1", "kiln-1-2"] {
            assert!(!d.join("vms").join(id).join("q").exists(), "{id}: disks and secrets are gone");
            assert!(d.join("vms").join(id).join("console.log").exists(), "{id}: the log stays");
        }
        assert!(!d.join("rk").exists() && !d.join("egress-check").exists());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn tampered_overlays_never_commit() {
        let b = Path::new("/d/cache/o__n.qcow2");
        let ok = serde_json::json!({ "format": "qcow2", "backing-filename": "/d/cache/o__n.qcow2", "backing-filename-format": "qcow2",
            "format-specific": { "type": "qcow2", "data": { "corrupt": false } } });
        assert!(header_ok(&ok, b).is_ok());
        let bad = |f: &dyn Fn(&mut serde_json::Value)| {
            let mut v = ok.clone();
            f(&mut v);
            header_ok(&v, b).is_err()
        };
        assert!(bad(&|v| v["backing-filename"] = "/d/token".into()), "another backing file");
        assert!(bad(&|v| v["backing-filename"] = "/d/cache/other__repo.qcow2".into()), "another repo's cache");
        assert!(bad(&|v| v["backing-filename-format"] = "raw".into()));
        assert!(bad(&|v| v["format-specific"]["data"]["data-file"] = "/d/config.json".into()), "external data file");
        assert!(bad(&|v| v["format-specific"]["data"]["corrupt"] = true.into()));
        assert!(bad(&|v| v["format"] = "raw".into()));
        assert!(bad(&|v| *v = serde_json::Value::Null));
    }

    #[test]
    fn qemu_writes_nothing_kiln_trusts() {
        let dir = Path::new("/d/vms/kiln-1-0");
        // rootlesskit's API and kiln's own files are outside what the confined QEMU may write
        assert!(!rk_dir(dir).starts_with(qemu_dir(dir)) && !rk_dir(dir).starts_with(dir));
        assert!(qemu_dir(dir).starts_with(dir) && qemu_dir(dir) != dir);
    }

    #[test]
    fn unknown_states_from_newer_versions_load_as_ended() {
        let s: State = serde_json::from_str("\"frozen\"").unwrap();
        assert_eq!(s, State::Unknown);
        assert!(!s.is_active() && !s.is_waiting());
        let s: State = serde_json::from_str("\"unneeded\"").unwrap();
        assert_eq!(s, State::Unneeded);
    }

    #[test]
    fn failures_are_counted_by_cause() {
        let vm = |state, result: Option<&str>, note: Option<&str>| Vm {
            result: result.map(String::from),
            note: note.map(String::from),
            ..vm("c", state, None)
        };
        let c = |v: &Vm| v.fail_cause();
        assert_eq!(c(&vm(State::Done, Some("Succeeded"), None)), None);
        assert_eq!(c(&vm(State::Done, Some("Failed"), None)), Some("failed"));
        assert_eq!(c(&vm(State::Done, Some("Cancelled"), None)), Some("cancelled"));
        assert_eq!(c(&vm(State::Done, Some("Skipped"), None)), Some("other"));
        assert_eq!(c(&vm(State::Lost, None, None)), Some("lost"));
        assert_eq!(c(&vm(State::Killed, None, Some("job timeout after 360 min"))), Some("timeout"));
        assert_eq!(c(&vm(State::Killed, None, Some("killed from dashboard"))), Some("killed"));
        assert_eq!(c(&vm(State::Killed, None, Some("kiln shutting down"))), Some("killed"));
        assert_eq!(c(&vm(State::Killed, None, Some(crate::resil::OOM_NOTE))), Some("oom"));
        assert_eq!(c(&vm(State::Killed, None, Some("killed: the pipeline was cancelled"))), Some("cancelled"));
        assert_eq!(c(&vm(State::Failed, None, Some("runner exited without a result"))), Some("no_result"));
        // A refused job reports Failed from the guest: still a refusal.
        let policy = vm(State::Killed, Some("Failed"), Some("refused: pull request from a fork"));
        assert_eq!(c(&policy), Some("refused_policy"));
        assert_eq!(c(&Vm { refuse_failure: true, ..policy }), Some("refused_failure"));
    }

    fn vm(id: &str, state: State, online_at: Option<u64>) -> Vm {
        Vm {
            id: id.into(),
            repo: "o/n".into(),
            runner_id: Some(7),
            state,
            job: None,
            result: None,
            job_url: None,
            job_id: None,
            verdict: None,
            refuse_failure: false,
            starts: 0,
            queued_at: None,
            started: 0,
            online_at,
            busy_since: None,
            done_at: None,
            ended: None,
            note: None,
            cpus: 4,
            mem_mb: 8192,
            cache: CacheUse::None,
            cache_note: None,
            ssh: None,
            ssh_port: None,
            hold_until: None,
            ssh_hostkeys: vec![],
            egress: String::new(),
            policy: String::new(),
            warm: false,
            mint_failed: false,
            run: None,
            fork: false,
            pid: None,
            gha: None,
            failure: None,
        }
    }

    #[test]
    fn mint_failures_keep_only_the_latest() {
        let m = |id: &str| Vm { mint_failed: true, ..vm(id, State::Failed, None) };
        let mut vms = vec![vm("a", State::Done, None), m("m1"), m("m2"), vm("b", State::Done, None)];
        vms.extend((3..=KEEP_MINT_FAILURES + 2).map(|i| m(&format!("m{i}"))));
        cap_mint_failures(&mut vms);
        let ids: Vec<&str> = vms.iter().map(|v| v.id.as_str()).collect();
        assert_eq!(ids.len(), KEEP_MINT_FAILURES + 2);
        assert_eq!(&ids[..2], ["a", "b"]);
        assert_eq!(ids[2], "m3");
    }

    #[test]
    fn egress_wrapping() {
        let q: Vec<String> = ["qemu-system-x86_64", "-drive", "file=/a b/disk.qcow2"].map(String::from).into();
        let a = rk_args(Path::new("/d/vms/vm 1"), Some(("100.1.2.3", 2201)), &q);
        let at = |x: &str| a.iter().position(|v| v == x).unwrap();
        // rootlesskit's state (API socket) lives outside the VM directory QEMU can write
        assert!(a.contains(&"--state-dir".into()) && a.contains(&"/d/rk/vm 1".into()));
        assert!(!a.iter().any(|v| v == "--disable-host-loopback"));
        assert_eq!(a[at("-p") + 1], "100.1.2.3:2201:127.0.0.1:2201/tcp");
        assert!(a.contains(&"--port-driver=builtin".into()));
        // qemu args follow the script and nft path as separate argv entries
        assert_eq!(&a[a.len() - 3..], &q[..]);
        assert_eq!(a[a.len() - 4], "/d/vms/vm 1/egress.nft");
        assert!(
            a[at("-ec") + 1].ends_with("--no-new-privs \"$@\"") && a[at("-ec") + 1].contains("; shift; exec setpriv --bounding-set=-all")
        );
        assert!(!rk_args(Path::new("/d"), None, &q).contains(&"-p".into()));
        let on = egress_nft(true, &[]);
        assert!(on.contains("ct state established,related accept") && on.contains("tcp dport 25 drop"));
        assert!(on.contains("dnat to 10.0.2.2:5000") && on.contains("ip daddr 10.0.2.2 tcp dport 5000 accept"));
        assert!(on.contains("dnat to 10.0.2.2:5001") && on.contains("ip daddr 10.0.2.2 tcp dport 5001 accept"));
        let off = egress_nft(false, &[]);
        assert!(
            off.contains("dnat to 10.0.2.2:5001") && off.contains("ip daddr 10.0.2.2 tcp dport 5001 accept"),
            "cache port is unconditional"
        );
        assert!(!off.contains("5000") && off.contains("tcp dport 25 drop") && off.contains("masquerade"));
    }

    #[test]
    fn egress_probe_script() {
        let gh = probe_targets(&forges(r#"[{"id":"github","kind":"github"}]"#));
        let s = egress_script(true, true, &gh);
        assert!(
            s.contains("mirror")
                && s.contains("tailnet")
                && s.contains("curl -sf -m8 -o /dev/null \"${4}\"")
                && s.contains("internet unreachable")
        );
        let s = egress_script(false, false, &gh);
        assert!(!s.contains("mirror") && !s.contains("$3") && s.contains("dashboard port"));
        assert!(fresh(100, 0, 699) && !fresh(100, 0, 700));
    }

    fn forges(json: &str) -> Vec<crate::forge::ForgeCfg> {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn probe_targets_follow_the_configured_forges() {
        let t = |j: &str| probe_targets(&forges(j)).into_iter().map(|t| (t.0, t.1, t.2)).collect::<Vec<_>>();
        let s = |a: &str, b: &str, c| (a.to_string(), b.to_string(), c);
        // GitHub only: exactly today's single check
        assert_eq!(t(r#"[{"id":"github","kind":"github"}]"#), [s("internet", "https://api.github.com/", true)]);
        // a private-only box checks the forge and one neutral public URL
        let p = r#"[{"id":"gl","kind":"gitlab","url":"http://100.64.0.7:8080","network":"internal"}]"#;
        assert_eq!(t(p), [s("internet", "https://github.com/", false), s("forge gl", "http://100.64.0.7:8080/", false)]);
        // a public GitLab is its own internet check; no neutral URL
        let g = r#"[{"id":"gl","kind":"gitlab","url":"https://gitlab.example.org/"}]"#;
        assert_eq!(t(g), [s("internet", "https://gitlab.example.org/", false)]);
    }

    #[test]
    fn nft_opens_only_the_forge_address() {
        let a: std::net::SocketAddr = "100.64.0.7:8080".parse().unwrap();
        let n = egress_nft(false, &[a, "192.168.1.5:443".parse().unwrap()]);
        let accept = n.find("ip daddr 100.64.0.7 tcp dport 8080 accept").unwrap();
        assert!(n.contains("ip daddr 192.168.1.5 tcp dport 443 accept"));
        // before the private-range drop, so it wins; the drop itself stays
        assert!(accept < n.find("100.64.0.0/10").unwrap() && n.contains("192.168.0.0/16"));
        assert!(!egress_nft(false, &[]).contains("100.64.0.7"));
    }

    #[test]
    fn forge_allow_resolves_internal_forges_only() {
        let fs = forges(
            r#"[{"id":"github","kind":"github"},{"id":"gl","kind":"gitlab","url":"http://100.64.0.7:8080","network":"internal"},
                {"id":"pub","kind":"gitlab","url":"https://gitlab.example.org"}]"#,
        );
        let id = |s: &str| crate::forge::ForgeId::new(s).unwrap();
        assert_eq!(forge_allow(&fs, &id("gl")).unwrap(), ["100.64.0.7:8080".parse().unwrap()]);
        // an internal forge written as a name is refused (never resolved), also for the probe's own launches
        let named = forges(r#"[{"id":"gl","kind":"gitlab","url":"http://gl.example.org","network":"internal"}]"#);
        assert!(forge_allow(&named, &id("gl")).is_err());
        assert!(forge_allow(&fs, &id("pub")).unwrap().is_empty() && forge_allow(&fs, &id("github")).unwrap().is_empty());
    }

    #[test]
    fn resolve_forge_is_ip_literal_and_refuses_host_reaching_addresses() {
        use crate::forge::{Network::Internal, net::resolve_forge};
        let no = |u: &str| assert!(resolve_forge(u, Internal).is_err(), "{u}");
        // loopback, unspecified, link-local/metadata, service addresses
        for u in ["http://127.0.0.1:3000", "http://0.0.0.0:3000", "http://169.254.169.254", "http://100.100.100.200", "http://[::1]:3000"] {
            no(u);
        }
        // slirp4netns's own network: 10.0.2.2 is the host's loopback, 10.0.2.3 the DNS, any port
        for u in ["http://10.0.2.2:5000", "http://10.0.2.2:8080", "http://10.0.2.3:53", "http://10.0.2.15:22", "http://10.0.2.1"] {
            no(u);
        }
        // IPv6 and IPv4-mapped forms, names (never resolved), SMTP
        for u in [
            "http://[::ffff:10.0.2.2]:80",
            "http://[fd00::5]:80",
            "http://localhost:3000",
            "http://gl.example.org",
            "http://192.168.7.7:25",
        ] {
            no(u);
        }
        let own = crate::forge::net::own_addrs().unwrap().into_iter().find(|a| a.is_ipv4() && !a.is_loopback());
        if let Some(ip) = own {
            no(&format!("http://{ip}:3000"));
        }
        assert_eq!(resolve_forge("http://192.168.7.7:8080", Internal).unwrap(), ["192.168.7.7:8080".parse().unwrap()]);
        assert_eq!(resolve_forge("http://10.0.3.2", Internal).unwrap(), ["10.0.3.2:80".parse().unwrap()]);
    }

    /// Whatever the guest resolves the forge name to, the rule is by IP: nothing but the checked
    /// `ip:port` is opened, and the private-range drop still follows it.
    #[test]
    fn nft_rule_is_by_address_only() {
        let n = egress_nft(true, &["192.168.7.7:8080".parse().unwrap()]);
        assert_eq!(n.matches("accept").count(), egress_nft(true, &[]).matches("accept").count() + 1);
        assert!(!n.contains("saddr") && n.contains("ip daddr 192.168.7.7 tcp dport 8080 accept") && n.contains("10.0.0.0/8"));
    }

    #[test]
    fn a_starting_box_does_not_fail_the_doctor() {
        let mk = || vec![check("a", true, "fine"), soft_check("b", false, "dns error: no")];
        let mut c = mk();
        soften(&mut c, false, "the network");
        assert!(!c[1].ok && c[1].detail == "dns error: no", "after the grace period the failure shows");
        soften(&mut c, true, "the network");
        assert!(c[1].ok && c[1].detail == "starting: waiting for the network (dns error: no)");
        assert!(c[0].ok && c[0].detail == "fine", "passing checks are left alone");
    }

    /// Credentials, scopes, hash mismatches and an unsafe `tailscale serve` are never "starting".
    #[test]
    fn soften_never_hides_a_credential_or_an_unsafe_serve() {
        let mut c = vec![
            check("gitlab token", false, "Forge answered 401: token revoked"),
            check("gitlab scopes", false, "token lacks api"),
            check("docker mirror", false, "registry.tgz sha256 mismatch"),
            check("tailscale serve", false, "tailscale serve config exposes kiln's socket unsafely: funnel"),
            soft_check("tailscale up", false, "BackendState Starting"),
        ];
        soften(&mut c, true, "tailscaled");
        assert_eq!(c.iter().map(|c| c.ok).collect::<Vec<_>>(), [false, false, false, false, true]);
        // What reads as a network failure is soft; an answer from the server is not.
        assert!(net_down("error sending request for url (https://x): dns error: failed to lookup address"));
        assert!(net_down("waiting for the network: x does not resolve yet") && net_down("operation timed out"));
        assert!(
            !net_down("Forge answered 401: bad credentials") && !net_down("no token for GitLab forge gl: put one in /d/forges/gl.token")
        );
    }

    #[test]
    fn egress_waiting_for_dns_is_a_start_message() {
        assert!(
            crate::boot::waiting_msg(&format!("{NET_WAIT}: api.github.com does not resolve yet"))
                .starts_with("starting: waiting for the network: api")
        );
        assert!(!"step: internet unreachable".starts_with(NET_WAIT));
    }

    #[test]
    fn egress_retry_backoff() {
        // A failure retries after 5, 10, 20, 40, 80 s, then every 120 s.
        let waits: Vec<u64> = (1..=8).map(|f| (100..).find(|&t| !fresh(100, f, t)).unwrap() - 100).collect();
        assert_eq!(waits, [5, 10, 20, 40, 80, 120, 120, 120]);
        assert_eq!(next_fails(false, None, false), 1);
        assert_eq!(next_fails(false, Some(3), false), 4);
        assert_eq!(next_fails(false, Some(3), true), 1, "a forced probe restarts the backoff");
        assert_eq!(next_fails(true, Some(3), false), 0);
        let open = crate::Config::default();
        let filtered = crate::Config { egress: "filtered".into(), ..Default::default() };
        assert!(egress_reprobe(&open, &filtered));
        assert!(!egress_reprobe(&filtered, &open) && !egress_reprobe(&filtered, &filtered));
        assert!(egress_reprobe(&filtered, &crate::Config { docker_mirror: !filtered.docker_mirror, ..filtered.clone() }));
        assert!(egress_reprobe(&filtered, &crate::Config { listen: "127.0.0.1:1".into(), ..filtered.clone() }));
        assert!(!egress_reprobe(&filtered, &crate::Config { max_vms: filtered.max_vms + 1, ..filtered.clone() }));
    }

    /// Runs the real probe script with stubbed tools: a correctly filtered
    /// namespace must exit 0, a leaky one must name the failing step.
    #[test]
    fn egress_probe_script_runs() {
        let gh = probe_targets(&forges(r#"[{"id":"github","kind":"github"}]"#));
        let run = |leaky: bool| {
            let curl = if leaky { "return 0" } else { r#"case "$*" in *5000*|*github*) return 0;; *) return 7;; esac"# };
            let script = format!("sysctl(){{ :; }}; nft(){{ :; }}; curl(){{ {curl}; }}\n{}", egress_script(true, true, &gh));
            std::process::Command::new("sh").args(["-c", &script, "sh", "x.nft", "7878", "100.1.2.3", &gh[0].1]).output().unwrap()
        };
        assert!(run(false).status.success());
        let leaky = run(true);
        assert!(!leaky.status.success() && String::from_utf8_lossy(&leaky.stdout).contains("step: dashboard port reachable"));
    }

    /// Runs the guest's job-started hook (kiln-prejob.sh, cut out of the recipe)
    /// against event payloads. Skipped where bash or jq is missing.
    #[test]
    fn prejob_hook_refuses_forks() {
        // The guest's bash is 5.x; macOS ships 3.2, which lacks ${x,,}.
        let bash4 = || std::process::Command::new("bash").args(["-c", "((BASH_VERSINFO[0] >= 4))"]).status().is_ok_and(|s| s.success());
        if !need(&["bash", "jq"]) {
            return;
        }
        if !bash4() {
            assert!(std::env::var_os("KILN_REQUIRE_GUEST_TESTS").is_none(), "KILN_REQUIRE_GUEST_TESTS is set but bash is older than 4");
            eprintln!("skipping: bash 4+ needed");
            return;
        }
        let yaml = include_str!("../guest/user-data.yaml");
        let body = yaml.split("path: /usr/local/sbin/kiln-prejob.sh").nth(1).unwrap().split_once("content: |\n").unwrap().1;
        let script: String = body
            .lines()
            .take_while(|l| l.is_empty() || l.starts_with("      "))
            .map(|l| format!("{}\n", l.get(6..).unwrap_or("")))
            .collect();
        assert!(script.starts_with("#!/bin/bash"));
        let dir = std::env::temp_dir().join(format!("kiln-test-prejob_hook_refuses_forks-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let run = |payload: Option<serde_json::Value>| {
            let p = dir.join("event.json");
            let _ = std::fs::remove_file(&p);
            if let Some(v) = payload {
                std::fs::write(&p, v.to_string()).unwrap();
            }
            std::process::Command::new("bash")
                .args(["-c", &script])
                .env("GITHUB_EVENT_PATH", &p)
                .env("GITHUB_REPOSITORY", "Acme/kiln")
                .output()
                .unwrap()
                .status
                .success()
        };
        let pr = |head: serde_json::Value| serde_json::json!({ "pull_request": { "head": { "repo": head } } });
        assert!(run(Some(pr(serde_json::json!({ "full_name": "acme/KILN" })))), "same-repo PR");
        assert!(!run(Some(pr(serde_json::json!({ "full_name": "evil/kiln" })))), "fork PR");
        assert!(!run(Some(pr(serde_json::Value::Null))), "deleted fork");
        assert!(run(Some(serde_json::json!({ "ref": "refs/heads/main", "head_commit": {} }))), "push");
        let wr = |head: serde_json::Value| serde_json::json!({ "workflow_run": { "head_repository": head } });
        assert!(!run(Some(wr(serde_json::json!({ "full_name": "evil/kiln" })))), "workflow_run from a fork");
        assert!(run(Some(wr(serde_json::json!({ "full_name": "Acme/kiln" })))), "workflow_run same repo");
        assert!(!run(Some(serde_json::json!({ "workflow_run": {} }))), "workflow_run, head repo missing");
        // The same events as GitHub sends them (fixtures of the forge characterization tests).
        let ev = |f: &str| Some(serde_json::from_str(&crate::forge_test_mock::fixture(f)).unwrap());
        assert!(!run(ev("event_workflow_run_fork.json")), "recorded workflow_run from a fork");
        assert!(!run(None), "missing payload");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn history_rows_carry_the_actions_cache_outcome() {
        let g = GhaUse { restored: 2, saved: 1, outcome: "promoted".into(), reason: "1 promoted, 0 dropped".into() };
        let v = Vm { busy_since: Some(5), ended: Some(9), gha: Some(g.clone()), ..vm("h1", State::Done, None) };
        let row = crate::history::Row::of(&v).unwrap();
        assert_eq!(row.gha, Some(g));
        assert!(serde_json::to_string(&row).unwrap().contains("\"gha\""));
        let plain = crate::history::Row::of(&Vm { gha: None, ..v }).unwrap();
        assert!(!serde_json::to_string(&plain).unwrap().contains("gha"), "absent when the cache was not used");
    }

    #[test]
    fn gha_doctor_row_text() {
        let (ok, d) = gha_doctor(false, false, None, "2.338.2");
        assert!(!ok && d.contains("127.0.0.1:5001"), "the listener is checked with the cache off too: {d}");
        let (ok, d) = gha_doctor(false, true, None, "2.338.2");
        assert!(ok && d.contains("local cache off"), "{d}");
        let (ok, d) = gha_doctor(true, false, Some("patched"), "2.338.2");
        assert!(!ok && d.contains("127.0.0.1:5001"), "{d}");
        let (ok, d) = gha_doctor(true, true, Some("patched"), "2.338.2");
        assert!(ok && d.contains("image patched for runner 2.338.2") && !d.starts_with("warning"), "{d}");
        let (ok, d) = gha_doctor(true, true, Some("unsupported: CacheServerUrl x2"), "2.340.0");
        assert!(ok && d.starts_with("warning:") && d.contains("unsupported: CacheServerUrl x2") && d.contains("GitHub's cache"), "{d}");
        let (ok, d) = gha_doctor(true, true, None, "2.320.0");
        assert!(ok && d.starts_with("warning:") && d.contains("rebake"), "{d}");
    }

    #[test]
    fn gha_cache_bake_fact() {
        let c = "+ echo x\nkiln: gha-cache patched 2.338.2 abc\n";
        assert_eq!(gha_cache_fact(c), "patched");
        // As the real bake console shows it (2.338.2 on Ubuntu 24.04).
        assert_eq!(gha_cache_fact("[  187.034349] cloud-init[1062]: kiln: gha-cache patched 2.338.2 24e4\n"), "patched");
        assert!(gha_cache_fact("[  1.0] cloud-init[1]: + echo 'kiln: gha-cache patched 1 x'\n").starts_with("unsupported"));
        let u = "kiln: gha-cache unsupported 2.340.0 CacheServerUrl utf-16-le x2, ResultsServiceUrl utf-8 x1\n";
        assert_eq!(gha_cache_fact(u), "unsupported: CacheServerUrl utf-16-le x2, ResultsServiceUrl utf-8 x1");
        assert!(gha_cache_fact("+ echo 'kiln: gha-cache patched 1 x'\n").starts_with("unsupported"));
        assert_eq!(image_gha_cache(&serde_json::json!({ "gha_cache": "patched" })), Some("patched"));
        assert_eq!(image_gha_cache(&serde_json::json!({ "recipe": 14 })), None);
    }

    /// kiln-patch-runner against fake Runner.Worker.dll files. Skipped without python3.
    #[test]
    fn patch_runner_is_exact_or_untouched() {
        if !need(&["python3"]) {
            return;
        }
        let dir = crate::forge_test_mock::scratch("patch-runner");
        let marker = dir.join("gha-cache");
        let script = guest_script("/usr/local/sbin/kiln-patch-runner", &dir)
            .replace("/etc/kiln/gha-cache", &marker.to_string_lossy())
            .replace("os.makedirs('/etc/kiln', exist_ok=True)", "pass")
            .replace("#!/usr/bin/python3 -I", "");
        let sp = dir.join("patch.py");
        std::fs::write(&sp, script).unwrap();
        let u16 = |s: &str| s.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<u8>>();
        let dll = |parts: &[Vec<u8>]| [b"MZ\0junk".to_vec(), parts.concat(), b"\0tail".to_vec()].concat();
        let (rs, ca) = (u16("ResultsServiceUrl"), u16("CacheServerUrl"));
        let run = |bytes: &[u8]| {
            std::fs::create_dir_all(dir.join("bin")).unwrap();
            std::fs::write(dir.join("bin/Runner.Worker.dll"), bytes).unwrap();
            let o = std::process::Command::new("python3").arg("-I").arg(&sp).arg(&dir).arg("2.338.2").output().unwrap();
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
            (
                std::fs::read(dir.join("bin/Runner.Worker.dll")).unwrap(),
                std::fs::read_to_string(&marker).unwrap(),
                String::from_utf8(o.stdout).unwrap(),
            )
        };
        let ok = dll(&[rs.clone(), ca.clone()]);
        let (after, m, out) = run(&ok);
        assert_eq!(after.len(), ok.len());
        assert_eq!(after, dll(&[u16("ResultsServiceUrX"), u16("CacheServerUrX")]));
        assert!(m.starts_with("patched 2.338.2 ") && out == format!("kiln: gha-cache {m}"), "{m}");
        // A second run on the patched file reports patched (same hash), not "unsupported x0".
        let (again, m2, _) = run(&after);
        assert_eq!((again, m2.as_str()), (after.clone(), m.as_str()));
        for (name, bytes, why) in [
            ("twice", dll(&[rs.clone(), rs.clone(), ca.clone()]), "ResultsServiceUrl utf-16-le x2"),
            ("missing", dll(std::slice::from_ref(&rs)), "CacheServerUrl utf-16-le x0"),
            ("utf8", dll(&[rs.clone(), ca.clone(), b"CacheServerUrl".to_vec()]), "CacheServerUrl utf-8 x1"),
        ] {
            let (after, m, _) = run(&bytes);
            assert_eq!(after, bytes, "{name}: file untouched");
            assert!(m.starts_with("unsupported 2.338.2 ") && m.contains(why), "{name}: {m}");
        }
        // An exception names itself and its cause.
        std::fs::remove_file(dir.join("bin/Runner.Worker.dll")).unwrap();
        let o = std::process::Command::new("python3").arg("-I").arg(&sp).arg(&dir).arg("2.338.2").output().unwrap();
        let m = std::fs::read_to_string(&marker).unwrap();
        assert!(o.status.success() && m.starts_with("unsupported 2.338.2 FileNotFoundError: ") && m.contains("Runner.Worker.dll"), "{m}");
        assert_eq!(m.trim_end().lines().count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The Actions-cache half of kiln-prejob.sh: fake curl, marker file and $GITHUB_ENV.
    #[test]
    fn prejob_hook_points_a_patched_runner_at_kiln() {
        let bash4 = || std::process::Command::new("bash").args(["-c", "((BASH_VERSINFO[0] >= 4))"]).status().is_ok_and(|s| s.success());
        if !need(&["bash", "jq"]) || !bash4() {
            return;
        }
        let dir = crate::forge_test_mock::scratch("prejob-ghacache");
        let marker = dir.join("gha-cache");
        let script = guest_script("/usr/local/sbin/kiln-prejob.sh", &dir).replace("/etc/kiln/gha-cache", &marker.to_string_lossy());
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let curl = bin.join("curl");
        std::fs::write(&curl, format!("#!/bin/bash\necho \"$@\" >> {0}/curl.log\ncat {0}/ping-code\n", dir.display())).unwrap();
        std::fs::set_permissions(&curl, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let sudo = bin.join("sudo");
        std::fs::write(&sudo, "#!/bin/bash\nexit 0\n").unwrap();
        std::fs::set_permissions(&sudo, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        let ref_type = std::cell::Cell::new("branch");
        // (marker content, ping answer, event, expected exit ok) -> $GITHUB_ENV text and stdout
        let run = |state: Option<&str>, ping: &str, event: serde_json::Value| {
            for f in ["env", "curl.log"] {
                let _ = std::fs::remove_file(dir.join(f));
            }
            match state {
                Some(m) => std::fs::write(&marker, m).unwrap(),
                None => drop(std::fs::remove_file(&marker)),
            }
            std::fs::write(dir.join("ping-code"), ping).unwrap();
            std::fs::write(dir.join("event.json"), event.to_string()).unwrap();
            let o = std::process::Command::new("bash")
                .args(["-c", &script])
                .env("PATH", &path)
                .env("GITHUB_EVENT_PATH", dir.join("event.json"))
                .env("GITHUB_REPOSITORY", "acme/demo")
                .env("GITHUB_REF_TYPE", ref_type.get())
                .env("GITHUB_ENV", dir.join("env"))
                .output()
                .unwrap();
            (
                o.status.success(),
                std::fs::read_to_string(dir.join("env")).unwrap_or_default(),
                String::from_utf8_lossy(&o.stdout).into_owned(),
            )
        };
        let push = serde_json::json!({ "ref": "refs/heads/main" });
        let (ok, env, _) = run(Some("patched 2.338.2 abc\n"), "204", push.clone());
        assert!(ok);
        assert_eq!(
            env,
            "ACTIONS_RESULTS_URL=http://10.0.2.2:5001/\nACTIONS_CACHE_URL=http://10.0.2.2:5001/\nACTIONS_CACHE_SERVICE_V2=true\n"
        );
        let log = std::fs::read_to_string(dir.join("curl.log")).unwrap();
        assert!(log.contains("-m 2") && log.contains("http://10.0.2.2:5001/_kiln/ping"), "{log}");
        for code in ["000", "500", "200"] {
            let (ok, env, out) = run(Some("patched 2.338.2 abc\n"), code, push.clone());
            assert!(ok, "an unreachable cache never fails the job");
            assert_eq!(
                env,
                "ACTIONS_RESULTS_URL=https://results-receiver.actions.githubusercontent.com/\nACTIONS_CACHE_URL=https://results-receiver.actions.githubusercontent.com/\nACTIONS_CACHE_SERVICE_V2=true\n"
            );
            assert!(out.contains("::warning::") && out.contains("unreachable"), "{out}");
        }
        for state in [Some("unsupported 2.340.0 CacheServerUrl utf-16-le x2\n"), Some(""), None] {
            let (ok, env, out) = run(state, "204", push.clone());
            assert!(ok && env.is_empty() && !out.contains("::warning::"), "unpatched image: stock behaviour ({state:?})");
            assert!(!dir.join("curl.log").exists());
        }
        // A cold job (tag) gets GitHub's URL and never asks the local cache, quietly.
        ref_type.set("tag");
        let (ok, env, out) = run(Some("patched 2.338.2 abc\n"), "204", push.clone());
        assert!(ok && !out.contains("::warning::") && !dir.join("curl.log").exists());
        assert_eq!(
            env,
            "ACTIONS_RESULTS_URL=https://results-receiver.actions.githubusercontent.com/\nACTIONS_CACHE_URL=https://results-receiver.actions.githubusercontent.com/\nACTIONS_CACHE_SERVICE_V2=true\n"
        );
        ref_type.set("branch");
        // A fork is refused before any of it.
        let fork = serde_json::json!({ "pull_request": { "head": { "repo": { "full_name": "evil/demo" } } } });
        let (ok, env, _) = run(Some("patched 2.338.2 abc\n"), "204", fork);
        assert!(!ok && env.is_empty() && !dir.join("curl.log").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The cold-detach half of kiln-prejob.sh, with a fake `sudo` that logs its argv and fails on request.
    #[test]
    fn prejob_hook_detaches_the_cache_for_tags_and_releases() {
        let bash4 = || std::process::Command::new("bash").args(["-c", "((BASH_VERSINFO[0] >= 4))"]).status().is_ok_and(|s| s.success());
        if !need(&["bash", "jq"]) || !bash4() {
            return;
        }
        let dir = crate::forge_test_mock::scratch("prejob-detach");
        let script = guest_script("/usr/local/sbin/kiln-prejob.sh", &dir);
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let sudo = bin.join("sudo");
        std::fs::write(&sudo, format!("#!/bin/bash\necho \"$@\" >> {0}/sudo.log\n[ -e {0}/fail-sudo ] && exit 1\nexit 0\n", dir.display()))
            .unwrap();
        std::fs::set_permissions(&sudo, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let run = |env: &[(&str, &str)], event: serde_json::Value, fail: bool| {
            let _ = std::fs::remove_file(dir.join("sudo.log"));
            let _ = std::fs::remove_file(dir.join("fail-sudo"));
            if fail {
                std::fs::write(dir.join("fail-sudo"), "").unwrap();
            }
            std::fs::write(dir.join("event.json"), event.to_string()).unwrap();
            let mut c = std::process::Command::new("bash");
            c.args(["-c", &script]).env("GITHUB_EVENT_PATH", dir.join("event.json")).env("GITHUB_REPOSITORY", "Acme/kiln");
            c.env("PATH", format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()));
            for (k, v) in env {
                c.env(k, v);
            }
            let o = c.output().unwrap();
            let log = std::fs::read_to_string(dir.join("sudo.log")).unwrap_or_default();
            (o.status.code(), String::from_utf8_lossy(&o.stdout).to_string(), log)
        };
        let push = serde_json::json!({ "ref": "refs/heads/main", "head_commit": {} });
        let detach = "/usr/local/sbin/kiln-cache detach\n";
        assert_eq!(
            run(&[("GITHUB_REF_TYPE", "branch")], push.clone(), false),
            (Some(0), String::new(), String::new()),
            "a branch push keeps the cache"
        );
        assert_eq!(run(&[("GITHUB_REF_TYPE", "tag")], push.clone(), false), (Some(0), String::new(), detach.into()));
        assert_eq!(run(&[("GITHUB_EVENT_NAME", "release")], push.clone(), false), (Some(0), String::new(), detach.into()));
        let (rc, out, log) = run(&[("GITHUB_REF_TYPE", "tag")], push.clone(), true);
        assert_eq!((rc, log.as_str()), (Some(1), detach));
        assert!(out.contains("::error::kiln could not detach"), "{out}");
        // The fork check stays first: a fork PR on a tag ref is refused without calling sudo.
        let fork = serde_json::json!({ "pull_request": { "head": { "repo": { "full_name": "evil/kiln" } } } });
        let (rc, out, log) = run(&[("GITHUB_REF_TYPE", "tag")], fork, false);
        assert_eq!((rc, log.as_str()), (Some(1), ""));
        assert!(out.contains("refuses code from forks"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A guest script cut out of the recipe, with its fixed paths pointed into `dir`.
    fn guest_script(path: &str, dir: &std::path::Path) -> String {
        let yaml = include_str!("../guest/user-data.yaml");
        let body = yaml.split(&format!("path: {path}\n")).nth(1).unwrap().split_once("content: |\n").unwrap().1;
        let script: String = body
            .lines()
            .take_while(|l| l.is_empty() || l.starts_with("      "))
            .map(|l| format!("{}\n", l.get(6..).unwrap_or("")))
            .collect();
        script
            .replace("/run/kiln", &dir.to_string_lossy())
            .replace("/proc/sysrq-trigger", &dir.join("sysrq").to_string_lossy())
            .replace("/dev/{{CONSOLE}}", &dir.join("console").to_string_lossy())
    }

    /// Writes a guest script to a file the test sources (kiln-job only defines functions then).
    fn source_line(script: &str, name: &str) -> String {
        let f = crate::forge_test_mock::scratch(name).join("src.sh");
        std::fs::write(&f, script).unwrap();
        format!("source {}", f.display())
    }

    /// Whether the tools a guest test drives are installed. A missing one skips the test with a message, unless
    /// `KILN_REQUIRE_GUEST_TESTS` is set (CI): then it fails, so a stripped image cannot silently drop the coverage.
    fn need(tools: &[&str]) -> bool {
        let missing: Vec<_> =
            tools.iter().filter(|t| !std::process::Command::new(t).arg("--version").output().is_ok_and(|o| o.status.success())).collect();
        if missing.is_empty() {
            return true;
        }
        assert!(std::env::var_os("KILN_REQUIRE_GUEST_TESTS").is_none(), "KILN_REQUIRE_GUEST_TESTS is set but {missing:?} is not installed");
        eprintln!("skipping: {missing:?} not installed");
        false
    }

    /// The guest scripts are Linux's and use bash 5.1 features (`mapfile`, `wait -n -p`): macOS's /bin/bash is 3.2,
    /// so there they run only with a newer bash first on PATH (`brew install bash`).
    fn have_bash() -> bool {
        let ok = std::process::Command::new("bash")
            .args(["-c", "(( BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1] >= 501 ))"])
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            assert!(std::env::var_os("KILN_REQUIRE_GUEST_TESTS").is_none(), "KILN_REQUIRE_GUEST_TESTS is set but bash is older than 5.1");
            eprintln!("skipping: bash >= 5.1 not found on PATH");
        }
        ok
    }

    /// kiln-job's reader turns the host's `kiln.verdict=` line into the verdict file:
    /// the first valid line wins, garbage is ignored.
    #[test]
    fn guest_verdict_reader() {
        if !have_bash() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kiln-test-guest_verdict_reader-{}", std::process::id()));
        let job = guest_script("/usr/local/sbin/kiln-job", &dir);
        let read = |input: &str| {
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let script = format!("{}\nprintf '%s' \"$1\" | verdict_reader", source_line(&job, "vreader"));
            std::process::Command::new("bash").args(["-c", &script, "bash", input]).output().unwrap();
            std::fs::read_to_string(dir.join("verdict")).ok()
        };
        assert_eq!(read("kiln.verdict=ok 12\n").as_deref(), Some("ok 12\n"));
        assert_eq!(read("kiln.verdict=cold 7\n").as_deref(), Some("cold 7\n"));
        assert_eq!(read("kiln.verdict=refuse 7\n").as_deref(), Some("refuse 7\n"));
        assert_eq!(read("noise\nkiln.verdict=bogus 1\nkiln.verdict=ok x\nkiln.verdict=ok\nkiln.verdict=ok 1 2\n"), None);
        assert_eq!(read("junk\nkiln.verdict=cold 5\nkiln.verdict=ok 5\n").as_deref(), Some("cold 5\n"), "first valid line only");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// kiln-verdict-wait: ok and cold pass, refuse, garbage and a timeout refuse.
    #[test]
    fn guest_verdict_wait() {
        if !have_bash() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kiln-test-guest_verdict_wait-{}", std::process::id()));
        let wait = guest_script("/usr/local/sbin/kiln-verdict-wait", &dir);
        let run = |content: Option<&str>, secs: &str| {
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            if let Some(c) = content {
                std::fs::write(dir.join("verdict"), c).unwrap();
            }
            let o = std::process::Command::new("bash").args(["-c", &wait]).env("KILN_VERDICT_WAIT", secs).output().unwrap();
            (String::from_utf8_lossy(&o.stdout).trim().to_string(), o.status.code())
        };
        assert_eq!(run(Some("ok 3\n"), "1"), ("ok".into(), Some(0)));
        assert_eq!(run(Some("cold 3\n"), "1"), ("cold".into(), Some(0)));
        assert_eq!(run(Some("refuse 3\n"), "1"), ("refuse".into(), Some(1)));
        assert_eq!(run(Some("maybe 3\n"), "1"), ("refuse".into(), Some(1)));
        assert_eq!(run(Some("ok\n"), "1"), ("refuse".into(), Some(1)), "no job id");
        assert_eq!(run(Some(""), "1"), ("refuse".into(), Some(1)));
        let t = std::time::Instant::now();
        assert_eq!(run(None, "1"), ("refuse".into(), Some(1)), "timeout");
        assert!(t.elapsed().as_secs() < 5);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// kiln-exec, the GitLab custom executor: stages driven with a fake docker, sudo and verdict waiter.
    #[test]
    fn guest_kiln_exec() {
        if !have_bash() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kiln-test-guest_kiln_exec-{}", std::process::id()));
        let bin = dir.join("bin");
        let exec = guest_script("/usr/local/bin/kiln-exec", &dir)
            .replace("/usr/local/sbin/", &format!("{}/", bin.display()))
            .replace(&format!("{}-exec", dir.display()), &dir.join("state").to_string_lossy()); // guest_script already rewrote /run/kiln
        let exec = dir.join("kiln-exec.sh").to_string_lossy().to_string() + "\n" + &exec; // first line: where it lives
        let (path, body) = exec.split_once('\n').unwrap();
        // Runs one stage. `verdict` is the fake waiter's answer (its output, and exit 1 unless ok/cold); `env` extra variables.
        let stage = |verdict: &str, env: &[(&str, &str)], args: &[&str]| {
            std::fs::create_dir_all(&bin).unwrap();
            std::fs::create_dir_all(dir.join("state")).unwrap();
            std::fs::write(path, body).unwrap();
            let sh = |n: &str, s: &str| {
                let f = bin.join(n);
                std::fs::write(&f, format!("#!/bin/bash\n{s}\n")).unwrap();
                std::fs::set_permissions(&f, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
            };
            let log = dir.join("calls");
            sh(
                "kiln-verdict-wait",
                &format!(
                    "echo kiln-verdict-wait >> {l}; echo {v}; case {v} in ok|cold) ;; *) exit 1;; esac",
                    l = log.display(),
                    v = verdict.split(' ').next().unwrap()
                ),
            );
            // A step fails when its switch file exists in `dir` (not the process env, which tests share).
            let d = dir.display();
            sh("kiln-cache", &format!("echo \"kiln-cache $*\" >> {}; [ -e {d}/fail-detach ] && exit 1; exit 0", log.display()));
            sh("sudo", "exec \"$@\"");
            sh("systemctl", &format!("echo \"systemctl $*\" >> {}; [ -e {d}/fail-$1 ] && exit 1; exit 0", log.display()));
            sh("docker", &format!("echo \"docker $*\" >> {}; [ \"$1\" = ps ] && [ -n \"$FAKE_UP\" ] && echo abc; exit 0", log.display()));
            std::fs::write(dir.join("verdict"), format!("{verdict}\n")).unwrap();
            let mut c = std::process::Command::new("bash");
            c.arg(path).args(args).env("HOME", &dir).env("BUILD_FAILURE_EXIT_CODE", "1").env("SYSTEM_FAILURE_EXIT_CODE", "2");
            c.env("PATH", format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()));
            // The runner's job response: the server-assigned id is the verdict's, unless a test overrides the file.
            std::fs::write(dir.join("resp"), format!("{{\"id\": {}}}", verdict.split(' ').nth(1).unwrap_or("0"))).unwrap();
            c.env("JOB_RESPONSE_FILE", dir.join("resp"));
            for (k, v) in env {
                c.env(k, v);
            }
            let o = c.output().unwrap();
            let calls = std::fs::read_to_string(&log).unwrap_or_default();
            (o.status.code(), String::from_utf8_lossy(&o.stderr).to_string(), calls)
        };
        let fresh = || {
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
        };
        let line = |c: &str, n: usize| c.lines().nth(n).unwrap_or("").to_string();

        // ok, no image: no docker, runs directly, a failing script is exit 1.
        fresh();
        let (rc, _, calls) = stage("ok 42", &[], &["prepare"]);
        // dockerd is not up at boot: an ok verdict starts it, once the gate has passed; no container is created for a plain job.
        assert_eq!((rc, calls.as_str()), (Some(0), "kiln-verdict-wait\nsystemctl start docker.service\n"), "{calls}");
        std::fs::write(dir.join("s.sh"), format!("echo ran > {}/ran\n", dir.display())).unwrap();
        let ran = dir.join("ran");
        assert_eq!(stage("ok 42", &[], &["run", dir.join("s.sh").to_str().unwrap(), "build_script"]).0, Some(0));
        assert!(ran.exists(), "plain job runs directly");
        std::fs::write(dir.join("s.sh"), "exit 7\n").unwrap();
        assert_eq!(stage("ok 42", &[], &["run", dir.join("s.sh").to_str().unwrap(), "build_script"]).0, Some(1), "any failure maps to 1");
        assert_eq!(stage("ok 42", &[], &["config"]).0, Some(0));

        // cold: detach, then docker restart, then the first container.
        fresh();
        let (rc, _, calls) = stage("cold 42", &[("CUSTOM_ENV_CI_JOB_IMAGE", "alpine:3")], &["prepare"]);
        assert_eq!(rc, Some(0));
        assert_eq!(line(&calls, 1), "kiln-cache detach");
        assert_eq!(line(&calls, 2), "systemctl restart docker.service");
        assert!(line(&calls, 3).starts_with("docker network create kiln-42"), "{calls}");

        // refuse and timeout (the waiter exits 1), and a garbage verdict: exit 1, a message, no docker, no detach.
        for v in ["refuse 42", "timeout 42", "banana 42"] {
            fresh();
            let (rc, err, calls) = stage(v, &[("CUSTOM_ENV_CI_JOB_IMAGE", "alpine:3")], &["prepare"]);
            assert_eq!(rc, Some(1), "{v}: never exit 2");
            assert!(err.contains("kiln-exec:") && err.contains("No job code was run") || err.contains("unreadable"), "{v}: {err}");
            assert!(!calls.contains("docker") && !calls.contains("detach") && !calls.contains("systemctl"), "{v}: {calls}");
            // and no later stage runs job code without the gate
            std::fs::write(dir.join("s.sh"), format!("touch {}/gated\n", dir.display())).unwrap();
            let (rc, _, _) = stage(v, &[], &["run", dir.join("s.sh").to_str().unwrap(), "build_script"]);
            assert_eq!((rc, dir.join("gated").exists()), (Some(1), false), "{v}");
        }

        // G4: a failing detach, restart or start refuses: exit 1 (never 2), the step is named, no docker call, and no gate-ok,
        // so the next stage refuses too.
        for (v, switch, step) in [("cold 42", "detach", "detach"), ("cold 42", "restart", "restart"), ("ok 42", "start", "start")] {
            fresh();
            std::fs::write(dir.join(format!("fail-{}", if switch == "detach" { "detach" } else { switch })), "").unwrap();
            let (rc, err, calls) = stage(v, &[("CUSTOM_ENV_CI_JOB_IMAGE", "alpine:3")], &["prepare"]);
            assert_eq!(rc, Some(1), "{switch}: never exit 2: {err}");
            assert!(err.contains(step), "{switch}: {err}");
            assert!(!calls.contains("docker "), "{switch}: {calls}");
            assert!(!dir.join("state/gate-ok").exists(), "{switch}: gate-ok must not exist");
            std::fs::write(dir.join("s.sh"), format!("touch {}/gated\n", dir.display())).unwrap();
            let (rc, _, _) = stage(v, &[], &["run", dir.join("s.sh").to_str().unwrap(), "build_script"]);
            assert_eq!((rc, dir.join("gated").exists()), (Some(1), false), "{switch}: the next stage refuses");
        }

        // One-shot: a second prepare in the same VM is refused, even with an ok verdict.
        fresh();
        assert_eq!(stage("ok 42", &[], &["prepare"]).0, Some(0));
        let (rc, err, _) = stage("ok 42", &[], &["prepare"]);
        assert_eq!(rc, Some(1));
        assert!(err.contains("second job"), "{err}");
        // The verdict must be for the server's job id, whatever the job claims in its own variables.
        fresh();
        std::fs::write(dir.join("other"), r#"{"id": 43}"#).unwrap();
        let (rc, err, calls) =
            stage("ok 42", &[("JOB_RESPONSE_FILE", dir.join("other").to_str().unwrap()), ("CUSTOM_ENV_CI_JOB_ID", "42")], &["prepare"]);
        assert_eq!(rc, Some(1));
        assert!(err.contains("not for this job") && !calls.contains("docker"), "{err}");
        // No job response at all: fail closed.
        fresh();
        let (rc, _, _) = stage("ok 42", &[("JOB_RESPONSE_FILE", "/nonexistent")], &["prepare"]);
        assert_eq!(rc, Some(1));

        // image job: build_script and after_script go in the container (then chown), other stages run on the VM.
        fresh();
        let env = [("CUSTOM_ENV_CI_JOB_IMAGE", "alpine:3")];
        assert_eq!(stage("ok 42", &env, &["prepare"]).0, Some(0));
        std::fs::write(dir.join("s.sh"), "echo hi\n").unwrap();
        let s = dir.join("s.sh");
        let (rc, _, calls) = stage("ok 42", &env, &["run", s.to_str().unwrap(), "build_script"]);
        assert_eq!(rc, Some(0));
        assert!(calls.contains("docker exec -i kiln-job-42 sh -c") && calls.contains("docker exec -u 0 kiln-job-42 chown -R"), "{calls}");
        assert!(
            calls.contains("docker run -q -d --name kiln-job-42 --network kiln-42")
                && calls.contains("--entrypoint  -- alpine:3 tail -f /dev/null"),
            "{calls}"
        );
        let before = calls.matches("docker exec").count();
        let (_, _, calls) = stage("ok 42", &env, &["run", s.to_str().unwrap(), "get_sources"]);
        assert_eq!(calls.matches("docker exec").count(), before, "get_sources stays on the VM");
        // the container died: system failure
        let (rc, _, _) = stage("ok 42", &env, &["run", dir.join("missing").to_str().unwrap(), "after_script"]);
        assert_eq!(rc, Some(2), "failed step and a dead container is exit 2");
        let (rc, _, _) = stage("ok 42", &[env[0], ("FAKE_UP", "1")], &["run", dir.join("missing").to_str().unwrap(), "after_script"]);
        assert_eq!(rc, Some(1), "failed step, container alive: the job failed");
        // cleanup removes containers, network, volume
        let (_, _, calls) = stage("ok 42", &[("FAKE_UP", "1")], &["cleanup"]);
        assert!(
            calls.contains("docker rm -f abc")
                && calls.contains("docker network rm kiln-42")
                && calls.contains("docker volume rm kiln-certs-42"),
            "{calls}"
        );

        // hostile CUSTOM_ENV_*: data only. Services are passed as separate quoted arguments after `--`.
        fresh();
        let marker = dir.join("pwned");
        let evil = format!("x y \"q\" $(touch {m}) `touch {m}` ;touch {m};\nnl", m = marker.display());
        let svcs =
            serde_json::json!([{ "name": "postgres:16", "alias": "db", "entrypoint": ["sh", "-c"], "command": [evil, "--privileged"] }])
                .to_string();
        let env = [
            ("CUSTOM_ENV_CI_JOB_IMAGE", "alpine:3"),
            ("CUSTOM_ENV_CI_JOB_SERVICES", svcs.as_str()),
            ("CUSTOM_ENV_DOCKER_TLS_CERTDIR", evil.as_str()),
            ("CUSTOM_ENV_CI_JOB_ID", "99"),
        ];
        let (rc, _, calls) = stage("ok 42", &env, &["prepare"]);
        assert_eq!(rc, Some(0));
        assert!(!marker.exists(), "hostile value executed");
        // Not a bare "99": the scratch dir (in every logged path) carries the pid, and a pid can contain "99".
        let job99 = ["kiln-job-99", "kiln-svc-99", "kiln-certs-99", "kiln-99"].iter().any(|s| calls.contains(s));
        assert!(calls.contains("kiln-svc-42-1") && !job99, "job id comes from the verdict: {calls}");
        assert!(calls.contains("-- postgres:16 -c") && calls.contains("--entrypoint sh"), "{calls}");
        for bad in ["-v/:/h", "a b", "x$(touch pwned)", "--privileged", "a\nb"] {
            fresh();
            let (rc, err, calls) = stage("ok 42", &[("CUSTOM_ENV_CI_JOB_IMAGE", bad)], &["prepare"]);
            assert_eq!(rc, Some(1), "{bad:?}");
            assert!(err.contains("invalid image name") && !calls.contains("docker "), "{bad:?}: {err}");
        }
        fresh();
        let svcs = serde_json::json!([{ "name": "--privileged" }]).to_string();
        let (rc, err, _) =
            stage("ok 42", &[("CUSTOM_ENV_CI_JOB_IMAGE", "alpine:3"), ("CUSTOM_ENV_CI_JOB_SERVICES", svcs.as_str())], &["prepare"]);
        assert_eq!((rc, err.contains("invalid service name")), (Some(1), true));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// kiln-job picks the runner by `kiln.forge`; no such string (an older kiln) is github.
    #[test]
    fn guest_forge_branch() {
        if !have_bash() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kiln-test-guest_forge_branch-{}", std::process::id()));
        let job = guest_script("/usr/local/sbin/kiln-job", &dir);
        let run = |oem: &str| {
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let script = format!(
                "{}\ndmidecode(){{ printf '%s\\n' \"$OEM\"; }}; sync(){{ :; }}\n\
                 run_github(){{ echo ran github; }}; run_gitlab(){{ echo ran gitlab; }}; run_gitea(){{ echo ran gitea; }}\n\
                 finish(){{ echo finish; }}\nmain",
                source_line(&job, "forge")
            );
            let o = std::process::Command::new("bash").args(["-c", &script]).env("OEM", oem).output().unwrap();
            let out = String::from_utf8_lossy(&o.stdout).replace('\n', " ");
            (out.trim().to_string(), dir.join("sysrq").exists())
        };
        let (out, off) = run("  String 1: kiln.jit=abc");
        assert_eq!((out.as_str(), off), ("ran github finish", true), "only kiln.jit takes github");
        assert_eq!(run("  String 1: kiln.forge=github\n  String 2: kiln.jit=abc").0, "ran github finish");
        assert_eq!(run("  String 1: kiln.forge=gitlab").0, "ran gitlab finish");
        assert_eq!(run("  String 1: kiln.forge=gitea").0, "ran gitea finish");
        let (out, off) = run("  String 1: kiln.forge=svn");
        assert_eq!((out.as_str(), off), ("kiln: unknown forge, powering off", true), "unknown forge powers off without a runner");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// run_gitlab: flags and env only (no -c), the token in the environment and never in argv,
    /// bad url or token (from the secret) fail closed without starting a runner.
    #[test]
    fn guest_run_gitlab() {
        if !have_bash() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kiln-test-guest_run_gitlab-{}", std::process::id()));
        let job = guest_script("/usr/local/sbin/kiln-job", &dir);
        let tok = "glrt-t3_abc-DEF.123";
        let run = |oem: &str| {
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let script = format!(
                "{}\ndmidecode(){{ printf '%s\\n' \"$OEM\"; }}; start_verdict_reader(){{ echo reader >> \"$REC\"; }}\n\
                 sudo(){{ printf '%s\\n' \"$*\" >> \"$REC\"; echo \"env=$CI_SERVER_TOKEN\" >> \"$REC\"; }}\nrun_gitlab; echo \"rc=$?\"",
                source_line(&job, "rgl")
            );
            let o = std::process::Command::new("bash").args(["-c", &script]).env("OEM", oem).env("REC", dir.join("rec")).output().unwrap();
            (String::from_utf8_lossy(&o.stdout).replace('\n', " "), std::fs::read_to_string(dir.join("rec")).unwrap_or_default())
        };
        let b64 = |t: &str| {
            String::from_utf8(
                std::process::Command::new("base64")
                    .stdin({
                        let f = dir.join("t");
                        std::fs::create_dir_all(&dir).unwrap();
                        std::fs::write(&f, t).unwrap();
                        std::fs::File::open(f).unwrap()
                    })
                    .output()
                    .unwrap()
                    .stdout,
            )
            .unwrap()
            .replace('\n', "") // BSD base64 has no -w0; GNU wraps at 76
        };
        let sec =
            |url: &str, t: &str| format!("  String 1: kiln.forge=gitlab\n  String 2: kiln.url={url}\n  String 3: kiln.cred={}", b64(t));
        let (out, rec) = run(&sec("https://gl.example.com:8443/sub", tok));
        assert!(out.contains("rc=0") && out.contains("runner exited with"), "{out}");
        assert!(
            rec.starts_with(
                "reader\n-H -u runner --preserve-env=CI_SERVER_TOKEN gitlab-runner run-single -u https://gl.example.com:8443/sub "
            ),
            "{rec}"
        );
        let argv = rec.lines().nth(1).unwrap();
        assert!(!argv.contains(tok) && !argv.contains(" -t ") && !argv.contains(" -c "), "token or -c on argv: {argv}");
        assert!(rec.contains(&format!("env={tok}")), "token in the environment");
        for f in [
            "--executor custom",
            "--shell bash",
            "--builds-dir /home/runner/.cache/gitlab/builds",
            "--cache-dir /home/runner/.cache/gitlab/cache",
            "--custom-config-exec /usr/local/bin/kiln-exec --custom-config-args config",
            "--custom-run-args run",
            "--custom-cleanup-args cleanup",
            "--custom-prepare-args prepare",
            "--max-builds 1",
            "--wait-timeout ",
        ] {
            assert!(argv.contains(f), "{f} missing: {argv}");
        }
        // Fail closed: hostile url, wrong token shape, missing secret: no reader, no runner.
        for oem in [
            sec("https://gl.example.com/x\"; id", tok),
            sec("ftp://gl.example.com", tok),
            sec("https://gl.example.com/a b", tok),
            sec("https://gl.example.com", "ghp_notarunnertoken"),
            sec("https://gl.example.com", "glrt-x y"),
            "  String 1: kiln.forge=gitlab".into(),
        ] {
            let (out, rec) = run(&oem);
            assert!(out.contains("rc=1") && out.contains("powering off") && rec.is_empty(), "{oem}: {out} {rec}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// run_gitea with stub binaries (the gate's own logic is only tested in a VM): what it starts and in which
    /// order, what the gate's exit codes make of the VM, and that bad credentials never reach a runner.
    #[test]
    fn guest_run_gitea() {
        if !have_bash() {
            return;
        }
        let dir = crate::forge_test_mock::scratch("rge");
        let src = guest_script("/usr/local/sbin/kiln-job", &dir)
            .replace("/usr/local/sbin/kiln-gate", &dir.join("gate").to_string_lossy())
            .replace("/home/runner", &dir.join("home").to_string_lossy());
        let dot = r#"{"id":52,"uuid":"0b0e","name":"n","token":"TOK-en_1.x","address":"http://gitea.example.org:3000","labels":["kiln:host"],"ephemeral":true}"#;
        // STUB picks the gate's behaviour: the twin is the call with only `runner`, the primary has the command.
        let gate = r#"#!/bin/bash
echo "gate $*" >> "$REC"
twin=$([ $# -eq 1 ] && echo 1)
[ -n "$twin" ] && [ "$STUB" != noarm ] && touch "$KILN_ARMED"
# The primary marks that it is done; the twin waits for that mark (bounded), so the order never depends on timing.
[ -z "$twin" ] && trap 'touch "$DONE"' EXIT
primary_done() { for _ in $(seq 200); do [ -e "$DONE" ] && return; sleep 0.05; done; }
case "$STUB:${twin:-p}" in
  noarm:1) exit 1 ;;
  twindead:1) exit 1 ;;
  race:1) primary_done; echo "twin finished" >> "$REC"; exit 77 ;;
  refuse:1) primary_done; exit 77 ;;   # the real twin denies too; wait -n may reap either one first, so both say 77
  gone:1) primary_done; exec sleep 30 ;;   # the wrapper kills the twin; never an exit that could be reaped first
  *:1) primary_done; exit 0 ;;
  ok:p) echo "ok 5" > "$V"; exit 3 ;;
  cold:p) echo "cold 5" > "$V"; exit 0 ;;
  refuse:p) exit 77 ;;
  gone:p) exit 75 ;;
  dead:p) exit 137 ;;
  race:p) echo "refuse 5" > "$V"; exit 137 ;;
  twindead:p) sleep 3 ;;
esac
"#;
        let run = |stub: &str, cred_json: &str, mins: &str| {
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("home")).unwrap();
            std::fs::write(dir.join("gate"), gate).unwrap();
            std::process::Command::new("chmod").args(["755"]).arg(dir.join("gate")).status().unwrap();
            let script = format!(
                "{}\nsecret(){{ case $1 in cred) printf '%s' \"$JSON\" | base64 | tr -d '\\n';; timeout) printf '%s' \"$MINS\";; esac; }}\n\
                 start_verdict_reader(){{ echo reader >> \"$REC\"; }}; harden_gitea(){{ echo harden >> \"$REC\"; }}\n\
                 systemctl(){{ echo \"systemctl $*\" >> \"$REC\"; }}; chown(){{ :; }}; id(){{ echo 4000000000; }}\n\
                 kill_uid(){{ echo \"kill_uid $1\" >> \"$REC\"; }}\n\
                 run_gitea; echo \"rc=$?\"",
                source_line(&src, "rge-src") // sourced, not inlined: inlined, the script's `main` would run first
            );
            let o = std::process::Command::new("bash")
                .args(["-c", &script])
                .env("JSON", cred_json)
                .env("MINS", mins)
                .env("STUB", stub)
                .env("REC", dir.join("rec"))
                .env("V", dir.join("verdict"))
                .env("DONE", dir.join("primary-done"))
                .output()
                .unwrap();
            (String::from_utf8_lossy(&o.stdout).replace('\n', " "), std::fs::read_to_string(dir.join("rec")).unwrap_or_default())
        };
        // Verdict ok: reader and hardening before any gate, dockerd stopped and marked, twin before the primary, no shell wrapper.
        let (out, rec) = run("ok", dot, "7");
        assert!(out.contains("runner exited with 3") && out.contains("rc=0"), "{out}");
        let lines: Vec<&str> = rec.lines().collect();
        let cfg = dir.join("gitea.yaml");
        let primary = format!("gate runner gitea-runner daemon --once -c {}", cfg.display());
        assert_eq!(&lines[..3], ["harden", "reader", "systemctl stop docker.service"], "{rec}");
        assert_eq!(&lines[3..], ["gate runner", primary.as_str()], "{rec}");
        assert!(dir.join("gate-docker").exists() && dir.join("gate.armed").exists());
        let written = std::fs::read_to_string(dir.join("home/.runner")).unwrap();
        assert_eq!(written, dot);
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(dir.join("home/.runner")).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let y = std::fs::read_to_string(&cfg).unwrap();
        // The daemon's cache server and its cwd (the workdir) exist before the verdict: neither may sit on the cache disk, or a cold run's detach fails (umount busy).
        assert!(
            !y.contains(".cache")
                && y.contains(".local/share/gitea-runner/cache")
                && y.contains(&format!("workdir_parent: {}", dir.join("home/work").display())),
            "{y}"
        );
        for f in ["level: info", "capacity: 1", "timeout: 7m", &format!("file: {}", dir.join("home/.runner").display())] {
            assert!(y.contains(f), "{f} missing: {y}");
        }
        // The daemon's debug level prints job text; it is never configured, and a bad or missing timeout falls back.
        assert!(!y.contains("debug") && run("ok", dot, "x; id").0.contains("rc=0"));
        assert!(std::fs::read_to_string(&cfg).unwrap().contains("timeout: 180m"));
        // A cold verdict is the gate's business (detach); the wrapper treats it like ok.
        assert!(run("cold", dot, "7").0.contains("runner exited with 0"));
        // Gate exit codes: 77 refused or timed out, 75 the runner left first, anything else without a verdict is a dead gate.
        let (out, _) = run("refuse", dot, "7");
        assert!(out.contains("job refused") && out.contains("rc=1") && !out.contains("kiln.gate=dead"), "{out}");
        let (out, _) = run("gone", dot, "7");
        assert!(out.contains("runner exited before taking a job") && out.contains("rc=1"), "{out}");
        for stub in ["dead", "twindead"] {
            let (out, rec) = run(stub, dot, "7");
            // The marker goes straight to the console device (the host takes no journal-prefixed form), not to stdout.
            assert!(out.contains("rc=1") && !out.contains("kiln.gate=dead") && dir.join("sysrq").exists(), "{stub}: {out}");
            assert_eq!(std::fs::read_to_string(dir.join("console")).unwrap(), "kiln.gate=dead\n", "{stub}");
            assert!(rec.contains("kill_uid 4000000000"), "{stub}: {rec}");
        }
        // The primary dies just as a refuse verdict lands. The twin, still holding, is waited for (never killed: that
        // would free its group and release every held exec), and the job's uid is killed before the VM is failed.
        let (out, rec) = run("race", dot, "7");
        let lines: Vec<&str> = rec.lines().collect();
        assert!(out.contains("rc=1") && !out.contains("runner exited with"), "{out}");
        assert_eq!(&lines[lines.len() - 2..], ["twin finished", "kill_uid 4000000000"], "{rec}");
        // A refused run (gate exit 77) kills the uid as well.
        assert!(run("refuse", dot, "7").1.ends_with("kill_uid 4000000000\n"));
        // The twin never arms: the primary is not started.
        let (out, rec) = run("noarm", dot, "7");
        assert!(out.contains("did not arm") && out.contains("rc=1") && !rec.contains("gitea-runner"), "{out} {rec}");
        // Bad credentials (not base64 JSON, a lowercase-only token alphabet violated, not ephemeral, hostile address): nothing starts.
        for bad in [
            "not json".to_string(),
            dot.replace("TOK-en_1.x", "bad token\"").to_string(),
            dot.replace("true", "false"),
            dot.replace("http://gitea.example.org:3000", "http://x/a b"),
            dot.replace("\"id\":52", "\"id\":\"52\""),
            dot.replace("\"labels\":[\"kiln:host\"],", ""),
        ] {
            let (out, rec) = run("ok", &bad, "7");
            assert!(out.contains("no usable gitea runner credential") && out.contains("rc=1") && rec.is_empty(), "{bad}: {out} {rec}");
            assert!(!dir.join("home/.runner").exists());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// GitHub's path: run_github starts the runner and never dockerd (docker.socket does, on first use, after
    /// the prejob hook's cold decision), and never without a JIT config.
    #[test]
    fn guest_run_github_leaves_dockerd_to_the_socket() {
        if !have_bash() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kiln-test-guest_run_github-{}", std::process::id()));
        let job = guest_script("/usr/local/sbin/kiln-job", &dir)
            .replace("/usr/local/sbin/kiln-steps", &dir.join("steps").to_string_lossy())
            .replace("/home/runner/actions-runner", &dir.to_string_lossy());
        let run = |jit: &str| {
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let script = format!(
                "{}\nsecret(){{ printf '%s' \"$JIT\"; }}\nsystemctl(){{ echo \"systemctl $*\" >> \"$REC\"; }}\n\
                 sudo(){{ echo \"sudo $*\" >> \"$REC\"; }}\nrun_github; echo \"rc=$?\"",
                source_line(&job, "rgh"),
            );
            let o = std::process::Command::new("bash").args(["-c", &script]).env("JIT", jit).env("REC", dir.join("rec")).output().unwrap();
            (String::from_utf8_lossy(&o.stdout).replace('\n', " "), std::fs::read_to_string(dir.join("rec")).unwrap_or_default())
        };
        let (out, rec) = run("abc");
        assert!(out.contains("rc=0"), "{out}");
        assert_eq!(rec, "sudo -u runner ./run.sh --jitconfig abc\n", "the runner only: no systemctl, so no dockerd before the hook");
        // No JIT config: nothing starts.
        let (out, rec) = run("");
        assert!(out.contains("rc=1") && rec.is_empty(), "{out} {rec}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Secrets on arm64 (fw_cfg): the host names the files jit, jit.1, ..., ssh and every file holds one `kiln.<name>=` line,
    /// so a secret is found in whichever file carries it (GitLab and Gitea send more than `jit`); x86 reads SMBIOS as before.
    #[test]
    fn guest_secret_reads_every_fw_cfg_file() {
        if !have_bash() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kiln-test-guest_secret-{}", std::process::id()));
        let job = guest_script("/usr/local/sbin/kiln-job", &dir).replace("/sys/firmware/qemu_fw_cfg", &dir.join("fw").to_string_lossy());
        let _ = std::fs::remove_dir_all(&dir);
        let kiln = dir.join("fw/by_name/opt/kiln");
        for (f, v) in [("jit", "kiln.forge=gitea"), ("jit.1", "kiln.cred=Y3JlZA=="), ("jit.2", "kiln.timeout=30"), ("ssh", "kiln.ssh=a2V5")]
        {
            std::fs::create_dir_all(kiln.join(f)).unwrap();
            std::fs::write(kiln.join(f).join("raw"), v).unwrap(); // no trailing newline, as fw_cfg files have none
        }
        let script = format!(
            "{}\nmodprobe(){{ :; }}\nfor n in forge cred timeout ssh jit nope; do echo \"$n=$(secret $n)\"; done",
            source_line(&job, "sec")
        );
        let o = std::process::Command::new("bash").args(["-c", &script]).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&o.stdout), "forge=gitea\ncred=Y3JlZA==\ntimeout=30\nssh=a2V5\njit=\nnope=\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// kiln-docker-gate (docker.service's ExecStartPre): pass outside Gitea VMs and on ok; refuse fails; cold waits for the
    /// cache disk to be unmounted.
    #[test]
    fn guest_docker_gate_waits_for_the_detach() {
        if !have_bash() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kiln-test-guest_docker_gate-{}", std::process::id()));
        let wait = dir.join("verdict-wait");
        let gate =
            guest_script("/usr/local/sbin/kiln-docker-gate", &dir).replace("/usr/local/sbin/kiln-verdict-wait", &wait.to_string_lossy());
        // `mounted` stands for /mnt/cache being a mount point.
        // The gate runs as a child. `observe`: how long a gate that is still waiting is watched before it is killed
        // (None = the gate must exit by itself). `unmount`: the test unmounts /mnt/cache itself, once the gate had its
        // chance to exit: no timer decides the order. Returns the exit code, or None for a gate killed while waiting.
        let run = |marker: bool, verdict: &str, mounted: bool, observe: Option<u64>, unmount: bool| {
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(&wait, "#!/bin/bash\necho \"$VW\"\n[ \"$VW\" = ok ] || [ \"$VW\" = cold ]\n").unwrap();
            std::process::Command::new("chmod").arg("755").arg(&wait).status().unwrap();
            if marker {
                std::fs::write(dir.join("gate-docker"), "").unwrap();
            }
            if mounted {
                std::fs::write(dir.join("mounted"), "").unwrap();
            }
            std::fs::write(dir.join("gate.sh"), format!("findmnt(){{ [ -e {}/mounted ]; }}\n{gate}", dir.display())).unwrap();
            let mut child = std::process::Command::new("bash")
                .arg(dir.join("gate.sh"))
                .env("VW", verdict)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let mut wait_for = |ms: u64| {
                for _ in 0..ms / 20 {
                    if let Some(st) = child.try_wait().unwrap() {
                        return Some(st.code());
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                None
            };
            if let Some(ms) = observe {
                if let Some(code) = wait_for(ms) {
                    return code;
                }
                if !unmount {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::fs::remove_file(dir.join("mounted")).unwrap();
            }
            wait_for(20_000).expect("the gate did not exit")
        };
        assert_eq!(run(false, "refuse", true, None, false), Some(0), "not a Gitea VM: no gating at all");
        assert_eq!(run(true, "ok", true, None, false), Some(0), "ok does not wait for the unmount (there is none)");
        assert_eq!(run(true, "refuse", false, None, false), Some(1));
        assert_eq!(run(true, "cold", false, None, false), Some(0), "cold, already detached");
        assert_eq!(run(true, "cold", true, Some(1000), false), None, "cold with the cache still mounted keeps waiting");
        assert_eq!(run(true, "cold", true, Some(500), true), Some(0), "and goes on the moment it is unmounted");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// kiln-gate's pure parts, loaded as a module (its fanotify code never runs): event stepping and overflow.
    #[test]
    fn guest_gate_events_and_crash_handler() {
        if !need(&["python3"]) {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kiln-test-guest_gate_events-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("gate.py"), guest_script("/usr/local/sbin/kiln-gate", &dir)).unwrap();
        let test = r#"
import importlib.machinery, importlib.util, struct, sys
ld = importlib.machinery.SourceFileLoader("kiln_gate", sys.argv[1])
m = importlib.util.module_from_spec(importlib.util.spec_from_loader("kiln_gate", ld)); ld.exec_module(m)
rec = lambda ln, mask, fd, pid: struct.pack("=IBBHQii", ln, 3, 0, 24, mask, fd, pid)
perm = 0x40000
assert list(m.events(rec(24, perm, 5, 100) + rec(24, perm, 6, 101))) == [(5, 100), (6, 101)]
# stepped by event_len, not by 24: a longer record is skipped whole
assert list(m.events(rec(32, perm, 5, 100) + b"\0" * 8 + rec(24, perm, 6, 101))) == [(5, 100), (6, 101)]
assert list(m.events(b"")) == []
def bad(buf):
    try: list(m.events(buf))
    except RuntimeError: return True
    return False
assert bad(rec(24, 0x4000, -1, 0)), "FAN_Q_OVERFLOW"
assert bad(rec(24, perm, -1, 0)), "no fd"
assert bad(rec(24, perm, 5, 1) + rec(24, 0x4000, -1, 0)), "overflow after a good record"
assert bad(b"\0" * 10), "short"
assert bad(rec(0, perm, 5, 1)), "zero length would loop"
assert bad(rec(48, perm, 5, 1)), "length past the buffer"
# The policy: what an exec event gets, and when and how the verdict is read.
boom = lambda: 1 / 0
assert m.event_response(None, True, boom) == 1, "the primary's own exec, whatever the mode"
assert m.event_response("ok", False, boom) == 1, "after ok nothing asks who the process is"
assert m.event_response(None, False, lambda: False) == 1, "not the job's: infrastructure"
assert m.event_response("refuse", False, lambda: False) == 1
assert m.event_response(None, False, lambda: True) == 0, "the job's exec is held"
assert m.event_response("cold", False, lambda: True) == 0
assert m.event_response("refuse", False, lambda: True) == 2
assert m.verdict_mode("ok 5\n") == "ok" and m.verdict_mode("cold 5") == "cold" and m.verdict_mode("refuse 5") == "refuse"
assert m.verdict_mode("") == "refuse" and m.verdict_mode("   \n") == "refuse" and m.verdict_mode("OK 5") == "refuse" and m.verdict_mode("\x00junk") == "refuse"
assert not m.verdict_due(False, None, 100.0), "nothing held, no verdict: keep waiting"
assert m.verdict_due(True, None, 100.0), "a verdict file"
assert not m.verdict_due(False, 100.0, 100.0 + m.TIMEOUT), "exactly TIMEOUT is not yet over"
assert m.verdict_due(False, 100.0, 100.0 + m.TIMEOUT + 0.1), "timeout from the first held exec: the mode then falls to refuse"
# A job()-style check against a fake /proc: ancestry, uid, and an unreadable status holds.
import os, tempfile
root = tempfile.mkdtemp()
real_read = m.read
def fake_read(path):
    if path.startswith("/proc/"):
        try: return open(root + path).read()
        except OSError: return ""
    return real_read(path)
m.read = fake_read
def proc(pid, ppid=None, uid=None):
    os.makedirs(f"{root}/proc/{pid}", exist_ok=True)
    if ppid is not None: open(f"{root}/proc/{pid}/stat", "w").write(f"{pid} (x) S {ppid} 0")
    if uid is not None: open(f"{root}/proc/{pid}/status", "w").write(f"Name:\tx\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n")
proc(10, 1, 0); proc(20, 10, 1000); proc(30, 1, 1000); proc(40, 1, 0); proc(50, 1)
assert m.job(20, 10, 1000), "a descendant of the runner"
assert m.job(30, 999, 1000), "a reparented orphan keeps the uid"
assert not m.job(40, 999, 1000), "another user's process"
assert m.job(50, 999, 1000), "an unreadable status cannot be told apart: hold"
assert m.job(-1, 0, 1000), "another pid namespace: hold"
m.crash()
assert open(sys.argv[2]).read() == "b"
print("ok")
"#;
        let o = std::process::Command::new("python3")
            .arg("-I")
            .arg("-c")
            .arg(test)
            .arg(dir.join("gate.py"))
            .arg(dir.join("sysrq"))
            .output()
            .unwrap();
        assert!(o.status.success() && o.stdout == b"ok\n", "{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn secret_line_limit_is_enforced() {
        let n = |k: usize| (0..k).map(|i| format!("kiln.x{i}=1")).collect::<Vec<_>>().join("\n");
        assert!(check_secret_lines(&n(MAX_SECRET_LINES)).is_ok());
        assert!(check_secret_lines(&n(MAX_SECRET_LINES + 1)).unwrap_err().to_string().contains("9 guest secret lines"));
    }

    /// A gated VM with a bound job and no recorded verdict is a gate death when it ends.
    #[test]
    fn a_job_without_a_verdict_is_a_gate_death() {
        let mut v = Vm { cache: CacheUse::Read, ..vm("a", State::Busy, None) };
        assert!(!verdictless(&v), "no job started");
        v.job_id = Some("5".into());
        assert!(verdictless(&v));
        v.verdict = Some(("ok".into(), "5".into()));
        assert!(!verdictless(&v), "judged");
    }

    /// A read cancelled mid-line (another `select!` branch won) keeps the partial line in the buffer, and the
    /// next read completes it, so its tail is never seen as a line of its own.
    #[tokio::test]
    async fn a_cancelled_read_keeps_the_partial_line() {
        use tokio::io::AsyncWriteExt;
        let (mut w, r) = tokio::io::duplex(64);
        let mut lines = BufReader::new(r);
        let mut buf = Vec::new();
        w.write_all(b"kiln: dec").await.unwrap();
        tokio::select! {
            _ = read_capped(&mut lines, &mut buf) => panic!("no newline yet"),
            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
        w.write_all(b"ide\nnext\n").await.unwrap();
        assert!(read_capped(&mut lines, &mut buf).await.unwrap() > 0);
        assert_eq!(buf, b"kiln: decide\n");
        assert_eq!(std::mem::take(&mut buf), b"kiln: decide\n");
        read_capped(&mut lines, &mut buf).await.unwrap();
        assert_eq!(buf, b"next\n");
    }

    /// The recipe's exec gate and its dockerd gating are baked as written (the gate itself runs only in a VM).
    #[test]
    fn guest_gate_is_baked() {
        let yaml = include_str!("../guest/user-data.yaml");
        let gate = guest_script("/usr/local/sbin/kiln-gate", &std::env::temp_dir());
        for f in [
            "FAN_CLASS_CONTENT",
            "0x101", // FAN_MARK_ADD | FAN_MARK_FILESYSTEM, per mount
            "/proc/self/mountinfo",
            "oom_score_adj",
            "-1000",
            "os.closerange(3, MAXFD)", // the runner inherits neither the fanotify fd nor kiln-job's console
            "answer(fan, fd, 2)",      // deny on any handler error
            "except Exception",
            "sys.exit(77)",
        ] {
            assert!(gate.contains(f), "{f} missing from kiln-gate");
        }
        assert!(
            !gate.contains("subprocess") && !gate.contains("os.system"),
            "a waited-for spawn would deadlock on the gate's own exec event"
        );
        if need(&["python3"]) {
            let f = crate::forge_test_mock::scratch("gate-compile").join("kiln-gate.py");
            std::fs::write(&f, &gate).unwrap();
            let o = std::process::Command::new("python3")
                .args(["-I", "-c", "import sys; compile(open(sys.argv[1]).read(), 'kiln-gate', 'exec')"])
                .arg(&f)
                .output()
                .unwrap();
            let _ = std::fs::remove_dir_all(f.parent().unwrap());
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        }
        // dockerd: socket-activated, and docker.service waits for the verdict in Gitea VMs only.
        let d = yaml.split("path: /etc/systemd/system/docker.service.d/kiln-gate.conf\n").nth(1).unwrap();
        assert!(d.contains("ExecStartPre=/usr/local/sbin/kiln-docker-gate\n"));
        let g = yaml.split("path: /usr/local/sbin/kiln-docker-gate\n").nth(1).unwrap();
        assert!(g.contains("kiln-verdict-wait") && g.contains("findmnt /mnt/cache"), "cold waits for the cache disk to be detached");
        // Dockerd is not pulled in at boot (neither by kiln-job nor as an enabled unit): each forge's path starts it.
        let unit = yaml.split("path: /etc/systemd/system/kiln-job.service\n").nth(1).unwrap();
        assert!(unit.contains("Wants=network-online.target\n") && !unit.contains("Wants=network-online.target docker"), "{unit}");
        assert!(yaml.contains("systemctl disable docker.service") && yaml.contains("check \"docker.service not enabled at boot\""));
        // All but image data is gone from the cache's Docker state before the bind mounts.
        let cache = yaml.split("path: /usr/local/sbin/kiln-cache\n").nth(1).unwrap();
        let (rm, bind) =
            (cache.find("find /mnt/cache/var_lib_docker -mindepth 1 -maxdepth 1").unwrap(), cache.find("mount --bind").unwrap());
        assert!(rm < bind);
        // The gate's hardening.
        for f in ["4 | 1 | 0x10", "RLIMIT_NOFILE", "def crash", "sysrq", "mask & 0x4000", "crash()\n"] {
            assert!(gate.contains(f), "{f} missing from kiln-gate");
        }
        assert!(d.contains("StartLimitIntervalSec=0"), "a cold run's detach restarts dockerd within seconds of its first activation");
    }

    #[test]
    fn clean_exit_without_result() {
        // Online, never handed a job: GitHub gave the job to another runner or it was cancelled.
        assert_eq!(exit_without_result(true, false), (State::Unneeded, NOT_NEEDED));
        // A job started but no result came back: the runner or the guest broke.
        assert_eq!(exit_without_result(true, true).0, State::Failed);
        // Never came online: registration or boot broke.
        assert_eq!(exit_without_result(false, false), (State::Failed, "runner exited before coming online"));
        assert!(!State::Unneeded.is_active() && !State::Unneeded.is_waiting());
        assert_eq!(serde_json::to_string(&State::Unneeded).unwrap(), "\"unneeded\"");
    }

    #[test]
    fn backoff_growth() {
        assert_eq!(backoff_secs(1), 60);
        assert_eq!(backoff_secs(4), 480);
        assert_eq!(backoff_secs(5), 900);
        assert_eq!(backoff_secs(50), 900);
    }

    #[test]
    fn gitea_console_lines() {
        use crate::forge::Kind::Gitea;
        let mut v = vm("a", State::Booting, None);
        assert!(apply_line(
            Gitea,
            &mut v,
            r#"time="x" level=info msg="runner: kiln, with version: v5.0.0, with labels: [kiln], declare successfully""#,
            100
        ));
        assert_eq!((v.state, v.online_at), (State::Idle, Some(100)));
        let start = |id: &str| {
            format!(r#"time="x" level=info msg="task started" address="http://x" job="a job_id=999" job_id={id} repository=a/b"#)
        };
        assert!(apply_line(Gitea, &mut v, &start("32"), 120));
        assert_eq!((v.state, v.job.as_deref(), v.busy_since), (State::Busy, Some("32"), Some(120)));
        // Lines the run loop acts on change nothing here, and nothing else on the console starts or ends a job.
        for l in ["kiln.gate=dead", r#"time="x" level=warning msg="UpdateTask error: unregistered runner""#, "job_id=33 task started"] {
            assert!(!apply_line(Gitea, &mut v, l, 130), "{l}");
        }
        assert_eq!((v.state, v.job.as_deref(), v.starts, v.result.as_deref()), (State::Busy, Some("32"), 1, None));
        assert_eq!(bind_job_id(&mut v, "32"), Bound::First);
        assert_eq!(bind_job_id(&mut v, "33"), Bound::Second);
    }

    #[test]
    fn a_dead_gate_discards_the_cache_overlay() {
        let mut v = Vm { cache: CacheUse::Read, ..vm("a", State::Busy, None) };
        gate_died(&mut v);
        assert_eq!(v.cache, CacheUse::Discarded);
        assert!(v.note.as_deref().unwrap().contains("exec gate died") && v.cache_note.as_deref().unwrap().contains("not saved"));
        let mut v = Vm { cache: CacheUse::None, ..vm("b", State::Idle, None) };
        gate_died(&mut v);
        assert_eq!(v.cache, CacheUse::None);
    }

    #[test]
    fn gitlab_console_lines() {
        use crate::forge::Kind::GitLab;
        let mut v = vm("a", State::Booting, None);
        assert!(apply_line(GitLab, &mut v, "Starting runner for http://x with token abc ...", 100));
        assert_eq!((v.state, v.online_at), (State::Idle, Some(100)));
        assert!(apply_line(GitLab, &mut v, "Checking for jobs... received  correlation_id=c job=5 job_name=job=999 runner=r", 120));
        assert_eq!((v.state, v.job.as_deref(), v.busy_since), (State::Busy, Some("5"), Some(120)));
        // A later received line (a job echoing one) changes nothing but the start count.
        apply_line(GitLab, &mut v, "Checking for jobs... received  correlation_id=c job=6 job_name=x", 130);
        assert_eq!((v.job.as_deref(), v.busy_since, v.starts), (Some("5"), Some(120), 2));
        // The run loop binds the first id once; a different one is a second job.
        assert_eq!(bind_job_id(&mut v, "5"), Bound::First);
        assert_eq!(bind_job_id(&mut v, "6"), Bound::Second);
        assert_eq!(v.job_id.as_deref(), Some("5"));
    }

    #[test]
    fn console_lines() {
        let mut v = vm("a", State::Booting, None);
        assert!(apply_line(crate::forge::Kind::GitHub, &mut v, "2026-10-06 10:00:01Z: Listening for Jobs\n", 100));
        assert_eq!((v.state, v.online_at), (State::Idle, Some(100)));
        assert!(apply_line(crate::forge::Kind::GitHub, &mut v, "x: Running job: build\n", 120));
        assert_eq!((v.state, v.job.as_deref(), v.busy_since), (State::Busy, Some("build"), Some(120)));
        assert!(!apply_line(crate::forge::Kind::GitHub, &mut v, "x: Job build completed with result: Failed", 130));
        assert_eq!((v.result.as_deref(), v.done_at), (Some("Failed"), Some(130)));
        assert!(!apply_line(crate::forge::Kind::GitHub, &mut v, "Runner update in progress, do not shutdown runner.", 140));
        assert!(v.note.as_deref().unwrap().contains("self-updating"));
        // A job echoing lifecycle lines itself can't rewind state, restart its
        // timeout or rewrite its result.
        assert!(!apply_line(crate::forge::Kind::GitHub, &mut v, "Listening for Jobs", 500));
        assert!(apply_line(crate::forge::Kind::GitHub, &mut v, "x: Running job: again", 600), "the second start is persisted"); // ...but changes nothing else
        apply_line(crate::forge::Kind::GitHub, &mut v, "Job x completed with result: Succeeded", 700);
        assert_eq!((v.state, v.busy_since, v.job.as_deref(), v.result.as_deref()), (State::Busy, Some(120), Some("build"), Some("Failed")));
        assert_eq!(v.done_at, Some(130), "an echoed result line must not move the billed end");
        assert_eq!(v.starts, 2, "every start line is counted, even the ignored ones");
        let cfg = crate::Config { idle_timeout_mins: 10, job_timeout_mins: 60, debug_hold_mins: 30, ..Default::default() };
        assert_eq!(start_cap(&cfg, false), 100 * 60 + 300);
        let cfg = crate::Config { warm_recycle_mins: 30, ..cfg };
        assert_eq!(start_cap(&cfg, true), 125 * 60 + 300);
    }

    #[test]
    fn warm_math() {
        assert_eq!(launch_split(0, 0, 2), (0, 2));
        assert_eq!(launch_split(3, 1, 2), (2, 2));
        assert_eq!(launch_split(0, 3, 2), (0, 0));
        assert_eq!(launch_split(1, 2, 2), (0, 1));
        assert_eq!(launch_split(2, 2, 1), (0, 1));
        assert_eq!(launch_split(5, 0, 0), (5, 0));
        assert_eq!((surplus(3, 1, 1), surplus(2, 1, 1), surplus(1, 2, 1), surplus(2, 0, 0)), (1, 0, 0, 2));
    }

    #[test]
    fn no_bake_while_updating_or_stopping() {
        assert_eq!(bake_refused(false, false), None);
        assert_eq!(bake_refused(true, false), Some("kiln is updating"));
        assert_eq!(bake_refused(false, true), Some("kiln is stopping"));
        assert!(bake_refused(true, true).is_some());
    }

    #[test]
    fn auto_update_blockers() {
        let w = |s| Vm { warm: true, ..vm("w", s, None) };
        // real work blocks: a job, a demand VM about to take one, a debug hold
        for v in [vm("a", State::Busy, None), vm("b", State::Booting, None), vm("c", State::Idle, Some(1)), vm("d", State::Held, None)] {
            assert!(v.blocks_auto_update(), "{:?}", v.state);
        }
        // the warm pool does not (the drain reaps it), unless GitHub already gave it a job
        assert!(!w(State::Booting).blocks_auto_update());
        assert!(!w(State::Idle).blocks_auto_update());
        assert!(Vm { job_url: Some("u".into()), ..w(State::Idle) }.blocks_auto_update());
        for s in [State::Done, State::Failed, State::Killed, State::Lost] {
            assert!(!vm("x", s, None).blocks_auto_update());
        }
    }

    #[test]
    fn warm_recycle_selection() {
        let w = |id: &str, online: u64, cache: CacheUse| Vm { warm: true, cache, ..vm(id, State::Idle, Some(online)) };
        // age: only the one online longer than 1800s at t=2000
        let vms = [w("old", 100, CacheUse::Read), w("young", 1500, CacheUse::Read)];
        let ids = |c: Vec<(String, u64)>| c.into_iter().map(|(i, _)| i).collect::<Vec<_>>();
        assert_eq!(ids(recycle_candidates(&vms, "O/N", 1800, 2000, false)), ["old"]);
        assert!(recycle_candidates(&vms, "o/n", 1800, 1900, false).is_empty());
        // parked commit, only idle warm readers: all recycled
        assert_eq!(ids(recycle_candidates(&vms, "o/n", 1800, 2000, true)), ["old", "young"]);
        // an idle job-less leftover (not warm) is flushed too; it is never aged out as warm
        let leftover = [w("a", 1500, CacheUse::Read), Vm { cache: CacheUse::Read, ..vm("b", State::Idle, Some(1)) }];
        assert_eq!(ids(recycle_candidates(&leftover, "o/n", 1800, 2000, true)), ["a", "b"]);
        assert!(recycle_candidates(&leftover[1..], "o/n", 1800, 9999, false).is_empty());
        // a busy reader or one GitHub already gave a job blocks the flush
        let mut blocked = leftover.to_vec();
        blocked[1] = Vm { cache: CacheUse::Read, ..vm("b", State::Busy, Some(1)) };
        assert!(recycle_candidates(&blocked, "o/n", 1800, 2000, true).is_empty());
        blocked[1] = Vm { job_url: Some("u".into()), ..w("b", 1500, CacheUse::Read) };
        assert!(recycle_candidates(&blocked, "o/n", 1800, 2000, true).is_empty());
        // nothing parked, nothing stale: nothing to do; other repos untouched
        assert!(recycle_candidates(&vms[1..], "o/n", 1800, 2000, false).is_empty());
        assert!(recycle_candidates(&vms, "x/y", 1800, 9999, true).is_empty());
        // taking a job clears warm
        let mut v = w("j", 1, CacheUse::Read);
        apply_line(crate::forge::Kind::GitHub, &mut v, "x: Running job: build", 5);
        assert!(!v.warm);
    }

    #[test]
    fn reaping_picks_oldest_settled_idle() {
        let vms = [
            vm("new", State::Idle, Some(990)),
            vm("old", State::Idle, Some(100)),
            vm("mid", State::Idle, Some(500)),
            vm("busy", State::Busy, Some(1)),
            vm("booting", State::Booting, None),
        ];
        let ids = |n| reap_candidates(&vms, "o/n", 4, n, 1000).into_iter().map(|c| c.0).collect::<Vec<_>>();
        assert_eq!(ids(5), ["old", "mid"]);
        assert_eq!(ids(1), ["old"]);
        assert_eq!(reap_candidates(&vms, "O/N", 4, 1, 1000).len(), 1);
        assert!(reap_candidates(&vms, "other/repo", 4, 5, 1000).is_empty());
        let mut assigned = vm("assigned", State::Idle, Some(1));
        assigned.job_url = Some("https://github.com/o/n/actions/runs/1/job/2".into());
        assert!(reap_candidates(&[assigned], "o/n", 4, 5, 1000).is_empty());
        assert!(reap_candidates(&vms, "o/n", 8, 5, 1000).is_empty());
    }

    #[test]
    fn gates_and_parsers() {
        assert!(launch_gate(9300, 8192, Some(100), None, None).is_none());
        assert!(launch_gate(9300, 8192, None, None, None).is_none());
        assert_eq!(launch_gate(9300, 8192, Some(3), None, None).unwrap(), "low disk: 3 GB free");
        assert_eq!(launch_gate(9300, 8192, Some(12), Some(9523), None).unwrap(), "low disk: 12 GB free (docker mirror cache 9.3 GB)");
        assert_eq!(
            launch_gate(9300, 8192, Some(12), Some(9523), Some(2048)).unwrap(),
            "low disk: 12 GB free (docker mirror cache 9.3 GB, repo caches 2.0 GB)"
        );
        assert_eq!(launch_gate(9300, 8192, Some(12), None, Some(2048)).unwrap(), "low disk: 12 GB free (repo caches 2.0 GB)");
        assert!(launch_gate(5000, 8192, Some(100), None, None).unwrap().starts_with("not enough memory"));
        let df = "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/sda1 100 40 62914560 40% /\n";
        assert_eq!(parse_df_kb(df), Some(62914560));
    }

    #[test]
    fn budget_limits() {
        // 32 GB host, one 8 GB / 4 vCPU VM running, 16 threads (24 vCPU budget)
        let mut b = Budget::new(32768, 8192, 4, 16);
        let (n, why) = b.take(5, 8192, 4);
        assert_eq!(n, 2); // (32768 - 8192 - 2048) / 8192
        assert_eq!(why.unwrap(), "memory budget: 8 GB committed of 32 GB");
        // 6 GB of memory left: one 4 GB VM fits, the second does not
        assert_eq!(b.take(2, 4096, 2).0, 1);
        assert!(b.take(0, 8192, 4).1.is_none());
        // plenty of memory, few threads: the vCPU budget (6 threads -> 9 vCPUs) limits
        let (n, why) = Budget::new(65536, 0, 4, 6).take(3, 2048, 4);
        assert_eq!(n, 1);
        assert_eq!(why.unwrap(), "cpu budget: 4 vCPUs committed of 9");
        assert_eq!(Budget::new(65536, 0, 0, 16).take(3, 8192, 4), (3, None));
        assert_eq!(Budget::new(3000, 0, 0, 16).take(1, 2048, 2).0, 0); // the 2 GB host reserve
    }

    #[test]
    fn hold_decisions() {
        let f = Some("Failed");
        assert_eq!(decide_msg(decide(30, true, true, f)), "hold 1800\n");
        assert_eq!(decide_msg(decide(30, true, true, None)), "release\n"); // no verdict yet: forced early ask
        assert_eq!(decide_msg(decide(30, true, true, Some("Succeeded"))), "release\n");
        assert_eq!(decide_msg(decide(0, true, true, f)), "release\n");
        assert_eq!(decide_msg(decide(30, false, true, f)), "release\n"); // no way in
        assert_eq!(decide_msg(decide(30, true, false, None)), "release\n"); // never ran a job
        // A cancel has no failure to inspect (often cancel-in-progress): never held.
        for r in ["Canceled", "Cancelled", "Skipped", "SucceededWithIssues", "whatever"] {
            assert_eq!(decide_msg(decide(30, true, true, Some(r))), "release\n", "{r}");
        }
        assert_eq!(decide_msg(decide(30, true, true, Some("Abandoned"))), "hold 1800\n");
    }

    #[test]
    fn holds_never_take_the_last_slot() {
        assert!(!hold_room(0, 0) && !hold_room(0, 1)); // max_vms 1: a hold would stop the queue
        assert!(hold_room(0, 2) && !hold_room(1, 2));
        assert!(hold_room(2, 4) && !hold_room(3, 4));
    }

    #[test]
    fn oldest_hold_released_first() {
        let held = |id: &str, until: Option<u64>| Vm { hold_until: until, ..vm(id, State::Held, None) };
        let vms = [vm("a", State::Busy, None), held("b", Some(900)), held("c", Some(500)), held("d", Some(100))];
        // "d" was already released (hold_until passed) and is powering off: not picked again
        assert_eq!(oldest_hold(&vms, 200).as_deref(), Some("c"));
        assert_eq!(oldest_hold(&vms, 1000), None);
        assert_eq!(oldest_hold(&[vm("a", State::Busy, None)], 0), None);
    }

    #[test]
    fn one_release_per_waiting_job_across_ticks() {
        let held = |id: &str, until: u64| Vm { hold_until: Some(until), ..vm(id, State::Held, None) };
        let mut vms = vec![vm("a", State::Busy, None), held("b", 900), held("c", 500)];
        let tick = |vms: &mut Vec<Vm>, t: u64, waiting: usize| {
            let id = hold_to_release(vms, t, waiting)?;
            vms.iter_mut().find(|v| v.id == id).unwrap().hold_until = Some(t);
            Some(id)
        };
        // One queued job: release "c", then wait for it to power off (up to 60 s), however many ticks.
        assert_eq!(tick(&mut vms, 100, 1).as_deref(), Some("c"));
        assert_eq!(tick(&mut vms, 100, 1), None); // same tick, another size: already covered
        assert_eq!(tick(&mut vms, 110, 1), None);
        assert_eq!(tick(&mut vms, 150, 1), None);
        // A second job queues: one more release, and no third.
        assert_eq!(tick(&mut vms, 160, 2).as_deref(), Some("b"));
        assert_eq!(tick(&mut vms, 170, 2), None);
        assert_eq!(tick(&mut vms, 170, 3), None); // nothing left to release
        // "c" powered off and its job took the slot; "b" still on its way for the other.
        vms.retain(|v| v.id != "c");
        assert_eq!(tick(&mut vms, 180, 1), None);
    }

    #[test]
    fn release_bounds_the_hold_now() {
        // Manual release: hold_until = now so the 60 s safety net catches a guest that ignores it.
        let mut v = Vm { hold_until: Some(900), ..vm("a", State::Held, None) };
        end_hold(&mut v, 100, None);
        assert_eq!((v.hold_until, v.note.as_deref()), (Some(100), None));
        end_hold(&mut v, 150, Some(EARLY_RELEASE)); // never pushed later
        assert_eq!((v.hold_until, v.note.as_deref()), (Some(100), Some(EARLY_RELEASE)));
    }

    #[test]
    fn safety_net_keeps_early_release_note() {
        assert_eq!(hold_expired_note(Some(EARLY_RELEASE)), EARLY_RELEASE);
        assert_eq!(hold_expired_note(None), "debug hold expired");
        assert_eq!(hold_expired_note(Some("something else")), "debug hold expired");
    }

    #[test]
    fn hostkeys_and_caps() {
        let mut v = vm("a", State::Busy, None);
        assert!(!apply_line(crate::forge::Kind::GitHub, &mut v, "kiln: hostkey 256 SHA256:x", 1)); // only while held
        v.state = State::Held;
        for i in 0..6 {
            apply_line(
                crate::forge::Kind::GitHub,
                &mut v,
                &format!("[   32.24] kiln-job[1395]: kiln: hostkey 256 SHA256:{i} (ED25519)\n"),
                1,
            );
        }
        assert_eq!(v.ssh_hostkeys.len(), 4);
        assert_eq!(v.ssh_hostkeys[0], "256 SHA256:0 (ED25519)");
        assert_eq!(room(10, 5), 5);
        assert_eq!(room(LOG_CAP - 2, 5), 2);
        assert_eq!(room(LOG_CAP, 5), 0);
        assert!(hmp_failed("Could not set up host forwarding rule 'tcp::1-:22'") && !hmp_failed("(qemu) "));
    }

    #[test]
    fn ssh_ports() {
        assert_eq!(alloc_port(&[], |_| true), Some(2200));
        assert_eq!(alloc_port(&[2200, 2201], |_| true), Some(2202));
        assert_eq!(alloc_port(&[2200], |p| p != 2201), Some(2202));
        assert_eq!(alloc_port(&[], |_| false), None);
        let all: Vec<u16> = (2200..2300).collect();
        assert_eq!(alloc_port(&all, |_| true), None);
    }

    #[test]
    fn key_validation() {
        assert!(valid_ssh_key("ssh-ed25519 AAAAC3 me@x"));
        assert!(valid_ssh_key("ecdsa-sha2-nistp256 AAAA"));
        assert!(valid_ssh_key("sk-ssh-ed25519@openssh.com AAAA"));
        assert!(!valid_ssh_key("ssh-ed25519"));
        assert!(!valid_ssh_key("rsa AAAA"));
        assert!(!valid_ssh_key("ssh-rsa AAAA\nssh-rsa BBBB"));
        assert!(!valid_ssh_key(""));
    }

    #[test]
    fn base64_vectors() {
        assert_eq!(b64(b""), "");
        assert_eq!(b64(b"f"), "Zg==");
        assert_eq!(b64(b"fo"), "Zm8=");
        assert_eq!(b64(b"foo"), "Zm9v");
        assert_eq!(b64(b"foob"), "Zm9vYg==");
        assert_eq!(b64(b"ssh-a b\nssh-c d"), "c3NoLWEgYgpzc2gtYyBk");
    }

    #[test]
    fn stale_policy_selection() {
        let idle = |id: &str, p: &str| Vm { policy: p.into(), ..vm(id, State::Idle, Some(1)) };
        let vms = [
            idle("open", "open"),
            idle("filtered", "filtered"),
            Vm { policy: "open".into(), ..vm("busy", State::Busy, Some(1)) },
            Vm { job_url: Some("u".into()), ..idle("assigned", "open") },
        ];
        let ids: Vec<_> = stale_policy(&vms, "O/N", "filtered").into_iter().map(|(i, _)| i).collect();
        assert_eq!(ids, ["open"]);
        assert!(stale_policy(&vms, "o/n", "open").iter().all(|(i, _)| i == "filtered"));
        let mut cfg = crate::Config::default();
        let a = policy_id(&cfg);
        cfg.debug_ssh_keys = vec!["ssh-ed25519 AAAA x".into()];
        assert_ne!(a, policy_id(&cfg));
        cfg.max_vms = 7; // unrelated settings don't recycle VMs
        let same = crate::Config { debug_ssh_keys: vec!["ssh-ed25519 AAAA x".into()], ..Default::default() };
        assert_eq!(policy_id(&cfg), policy_id(&same));
    }

    #[test]
    fn lock_refusal_is_not_corruption() {
        assert!(is_lock_refusal("qemu-img commit: qemu-img: Failed to get \"write\" lock\nIs another process using the image [/x.qcow2]?"));
        assert!(!is_lock_refusal("qemu-img commit: Could not write to the backing file: No space left on device"));
    }

    #[test]
    fn rebake_reasons() {
        let n = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let cur = |w: &[&str]| serde_json::json!({ "recipe": RECIPE, "node_wanted": w });
        assert_eq!(rebake_reason(&cur(&["24"]), &n(&["24"]), &[]), None);
        // order does not matter: the bake sorts anyway
        assert_eq!(rebake_reason(&cur(&["20", "24"]), &n(&["24", "20"]), &[]), None);
        assert!(rebake_reason(&cur(&["24"]), &n(&["20", "24"]), &[]).unwrap().contains("bake_node_versions"));
        // an image from before the recipe marker lacks the fork hook, whatever its Node list
        assert!(rebake_reason(&serde_json::json!({ "runner_version": "2.338.0" }), &n(&["24"]), &[]).unwrap().contains("older kiln"));
        assert!(rebake_reason(&serde_json::json!({ "recipe": 1, "node_wanted": ["24"] }), &n(&["24"]), &[]).is_some());
        // recipe 2 had the PR hook but not the workflow_run check or Node checksums
        assert!(
            rebake_reason(&serde_json::json!({ "recipe": 2, "node_wanted": ["24"] }), &n(&["24"]), &[]).unwrap().contains("older kiln")
        );
        // and kiln launches nothing on it (nor on an image without a marker) until rebaked
        assert!(!image_recipe_ok(&serde_json::json!({ "recipe": 2 })) && !image_recipe_ok(&serde_json::json!({})));
        assert!(image_recipe_ok(&serde_json::json!({ "recipe": RECIPE })) && image_recipe_ok(&serde_json::json!({ "recipe": RECIPE + 1 })));
        // current recipe, no node_wanted recorded: Node 24
        assert_eq!(rebake_reason(&serde_json::json!({ "recipe": RECIPE }), &n(&["24"]), &[]), None);
        // apt packages: compared as sets; an image without apt_wanted had none
        let apt = |w: &[&str]| serde_json::json!({ "recipe": RECIPE, "node_wanted": ["24"], "apt_wanted": w });
        assert_eq!(rebake_reason(&apt(&["a", "b"]), &n(&["24"]), &n(&["b", "a"])), None);
        assert!(rebake_reason(&apt(&["a"]), &n(&["24"]), &n(&["a", "b"])).unwrap().contains("bake_apt_packages"));
        assert!(rebake_reason(&cur(&["24"]), &n(&["24"]), &n(&["chromium"])).unwrap().contains("bake_apt_packages"));
    }

    #[test]
    fn runner_versions() {
        assert_eq!(runner_version("v2.338.0").unwrap(), "2.338.0");
        assert_eq!(runner_version("2.10.11").unwrap(), "2.10.11");
        for bad in ["v2.338", "v2.338.0-rc1", "v2.338.0; reboot", "v2.338.0\n", "v2..0", "", "v", "v2.3a8.0", "vv2.338.0"] {
            assert!(runner_version(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn node_resolution() {
        let index = serde_json::json!([
            { "version": "v24.21.0" }, { "version": "v24.20.1" },
            { "version": "v22.20.0" }, { "version": "v20.19.5" }, { "version": "v20.19.4" },
        ]);
        let r = |w: &[&str]| resolve_node(&index, &w.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(r(&["24"]).unwrap(), ["24.21.0"]);
        // newest last whatever the configured order, no duplicates
        assert_eq!(r(&["24", "20"]).unwrap(), ["20.19.5", "24.21.0"]);
        assert_eq!(r(&["20", "20.19.5"]).unwrap(), ["20.19.5"]);
        assert_eq!(r(&["20.19.4"]).unwrap(), ["20.19.4"]);
        // "2" must not match 20.x or 24.x
        assert!(r(&["2"]).is_err());
        assert!(r(&["18"]).is_err());
        assert!(r(&["20.19.9"]).is_err());
        // numeric, not textual: 20.10.0 is newer than 20.9.0, and 8 is older than 10
        let index = serde_json::json!([
            { "version": "v20.9.0" }, { "version": "v10.0.0" }, { "version": "v20.10.0" }, { "version": "v8.17.0" },
            { "version": "v20.11.0;reboot" },
        ]);
        let r = |w: &[&str]| resolve_node(&index, &w.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(r(&["20"]).unwrap(), ["20.10.0"]);
        assert_eq!(r(&["10", "8"]).unwrap(), ["8.17.0", "10.0.0"]);
    }

    #[test]
    fn cache_trust_rules() {
        let t = |e, b, d| Ok::<_, &str>((e, b, d, "success"));
        assert!(cache_verdict(true, true, &[], t("push", "main", "main")).is_ok());
        // the console said Succeeded but GitHub disagrees (or has no conclusion yet)
        assert!(cache_verdict(true, true, &[], Ok(("push", "main", "main", "failure"))).unwrap_err().contains("failure"));
        assert!(cache_verdict(true, true, &[], Ok(("push", "main", "main", "none"))).is_err());
        assert_eq!(cache_verdict(true, true, &[], t("pull_request", "feat", "main")).unwrap_err(), "pull_request event");
        assert!(cache_verdict(true, true, &[], t("push", "feat", "main")).unwrap_err().contains("not the default"));
        assert!(cache_verdict(true, false, &[], t("push", "main", "main")).is_err());
        assert!(cache_verdict(false, true, &[], t("push", "main", "main")).is_err());
        assert!(cache_verdict(true, true, &[], Err("rate limited")).unwrap_err().contains("rate limited"));
        // extra writer branches: pushes only, and they never make a PR a writer
        let dev = ["dev".to_string()];
        assert!(cache_verdict(true, true, &dev, t("push", "dev", "main")).is_ok());
        assert!(cache_verdict(true, true, &dev, t("push", "main", "main")).is_ok());
        assert_eq!(cache_verdict(true, true, &dev, t("pull_request", "dev", "main")).unwrap_err(), "pull_request event");
        let e = cache_verdict(true, true, &dev, t("push", "feat", "main")).unwrap_err();
        assert!(e.contains("not the default") && e.contains("(dev)"), "{e}");
        assert!(cache_verdict(true, true, &dev, Ok(("push", "dev", "main", "failure"))).is_err());
        // a tag named like a writer arrives with a marked-up branch from cache_trust
        assert!(cache_verdict(true, true, &dev, t("push", "dev (commit abc1234 not on dev)", "main")).is_err());
    }

    #[test]
    fn cache_paths_and_limits() {
        assert_eq!(cache_file(Path::new("/d"), "Bunty9/Kiln"), Path::new("/d/cache/bunty9__kiln.qcow2"));
        assert!(!cache_too_big(36 << 30, 30));
        assert!(cache_too_big((36 << 30) + 1, 30));
        assert_eq!(job_id("https://github.com/o/n/actions/runs/1/job/22?pr=3"), Some(22));
        assert_eq!(job_id("https://github.com/o/n/actions/runs/1"), None);
        let mut a = vm("a", State::Busy, None);
        a.cache = CacheUse::Read;
        let mut b = vm("b", State::Busy, None);
        b.cache = CacheUse::Read;
        let mut c = vm("c", State::Done, None);
        c.cache = CacheUse::Read;
        let vms = [a, b, c];
        assert_eq!(cache_readers(&vms, "O/N", "a"), 1);
        assert_eq!(cache_readers(&vms, "o/n", "zz"), 2);
        assert_eq!(cache_readers(&vms, "x/y", "a"), 0);
    }

    /// Several secret lines (Gitea, GitLab) are one SMBIOS OEM string each, in order; QEMU would make a file one string.
    #[test]
    fn secret_lines_are_separate_oem_strings() {
        let d = crate::forge_test_mock::scratch("secrets");
        for f in ["jit", "jit.1", "jit.2"] {
            std::fs::write(d.join(f), "kiln.x=1").unwrap();
        }
        let smbios = |a: Vec<String>| {
            a.windows(2).filter(|w| w[0] == "-smbios").map(|w| w[1].replace(&d.display().to_string(), "")).collect::<Vec<_>>()
        };
        assert_eq!(
            smbios(job_args(&X64, &d, true, 1)),
            ["type=11,path=/jit", "type=11,path=/jit.1", "type=11,path=/jit.2", "type=11,path=/ssh"]
        );
        std::fs::remove_file(d.join("jit.1")).unwrap();
        assert_eq!(smbios(job_args(&X64, &d, false, 1)), ["type=11,path=/jit", "type=11,path=/jit.2"]);
        assert_eq!(secret_file(0), "jit");
        assert_eq!(secret_file(3), "jit.3");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn guest_wiring_per_arch() {
        let has = |a: &[String], k: &str, v: &str| a.windows(2).any(|w| w[0] == k && w[1] == v);
        let d = Path::new("/d/vm");
        // x86: unchanged SMBIOS path, ttyS0 console, ttyS1 steps.
        // x86 has an RTC (rtc_cmos is built in), so its command line carries no clock.
        let x = job_args(&X64, d, true, 1_791_740_492_019_978);
        assert!(has(&x, "-append", "root=/dev/vda1 rootfstype=ext4 ro console=ttyS0 quiet panic=1"));
        assert!(has(&x, "-smbios", "type=11,path=/d/vm/jit") && has(&x, "-smbios", "type=11,path=/d/vm/ssh"));
        assert!(!x.iter().any(|s| s == "-fw_cfg"), "x86 command line has no fw_cfg");
        assert!(has(&x, "-serial", "stdio") && has(&x, "-chardev", "socket,id=s1,path=/d/vm/steps.sock,server=on,wait=off"));
        assert!(has(&x, "-serial", "chardev:s1"));
        // arm64: no SMBIOS without UEFI; PL011 console; steps on a virtio-serial port.
        // arm64: no RTC driver in the image, so the host's time goes in for systemd.
        let a = job_args(&ARM64, d, false, 1_791_740_492_019_978);
        assert!(has(&a, "-append", "root=/dev/vda1 rootfstype=ext4 ro console=ttyAMA0 quiet panic=1 systemd.clock_usec=1791740492019978"));
        assert!(!a.iter().any(|s| s == "-smbios" || s.contains("opt/kiln/ssh")));
        assert!(has(&a, "-fw_cfg", "name=opt/kiln/jit,file=/d/vm/jit") && has(&a, "-serial", "stdio"));
        assert!(has(&a, "-device", "virtserialport,chardev=s1,name=kiln.steps") && !has(&a, "-serial", "chardev:s1"));
        let argv = |g: &Guest| -> Vec<String> {
            let c = qemu(g, 4, 8192, Path::new("/d/disk.qcow2"), "");
            std::iter::once(c.as_std().get_program()).chain(c.as_std().get_args()).map(|s| s.to_string_lossy().into_owned()).collect()
        };
        let accel = if platform::MACOS { "hvf" } else { "kvm" };
        assert_eq!(argv(&X64)[..3], ["qemu-system-x86_64", "-machine", &format!("q35,accel={accel}")]);
        assert_eq!(argv(&ARM64)[..3], ["qemu-system-aarch64", "-machine", &format!("virt,gic-version=3,accel={accel}")]);
        assert_eq!(cloud_files(&X64)[0], "noble-server-cloudimg-amd64.img");
        assert_eq!(cloud_files(&ARM64)[1], "unpacked/noble-server-cloudimg-arm64-vmlinuz-generic");
        assert_eq!(GUEST.gh, if platform::ARM64 { "arm64" } else { "x64" });
    }

    #[test]
    fn recipe_per_arch() {
        let x = recipe(&X64, "2.338.0", "22.1.0 24.2.0", "chromium");
        assert!(!x.contains("{{"));
        assert!(x.contains("actions-runner-linux-x64-$V.tar.gz") && x.contains("T=node-v$N-linux-x64.tar.xz"));
        assert!(x.contains("/opt/hostedtoolcache/node/$N/x64.complete") && x.contains("serial-getty@ttyS0.service"));
        assert!(x.contains("exec 3</dev/ttyS0") && x.contains("exec >/dev/ttyS1") && x.contains("KILN_BAKE_OK > /dev/ttyS0"));
        assert!(x.contains("V=2.338.0") && x.contains("for N in 22.1.0 24.2.0;") && x.contains("APT_EXTRA=\"chromium\""));
        let a = recipe(&ARM64, "2.338.0", "24.2.0", "");
        assert!(!a.contains("{{") && !a.contains("x64") && !a.contains("ttyS"));
        assert!(a.contains("actions-runner-linux-arm64-$V.tar.gz") && a.contains("T=node-v$N-linux-arm64.tar.xz"));
        assert!(a.contains("serial-getty@ttyAMA0.service") && a.contains("exec 3</dev/ttyAMA0"));
        assert!(a.contains("exec >/dev/virtio-ports/kiln.steps") && a.contains("KILN_BAKE_OK > /dev/ttyAMA0"));
        // The cloud image lacks qemu_fw_cfg: arm64 bakes add it (x86 still has SMBIOS).
        assert!(a.contains("= arm64 ]; then\n") && a.contains("\"linux-modules-extra-$(uname -r)\""));
    }

    /// GitHub's dockerd starts on first use (after the prejob hook's cold decision), and the cache's Docker state
    /// is an allow-list. The `find` line is run on a seeded tree.
    #[test]
    fn github_dockerd_waits_for_the_prejob_hook_and_cached_docker_state_is_allow_listed() {
        let yaml = include_str!("../guest/user-data.yaml");
        let job = guest_script("/usr/local/sbin/kiln-job", &std::env::temp_dir());
        let gh = job.split("run_github() {").nth(1).unwrap().split("\n}\n").next().unwrap();
        assert!(!gh.contains("systemctl start docker") && !gh.contains("docker.service"), "run_github must leave dockerd to docker.socket");
        // The release path detaches, then starts dockerd on the clean disk; the socket stays enabled for first use.
        let pre = guest_script("/usr/local/sbin/kiln-prejob.sh", &std::env::temp_dir());
        assert!(pre.contains("kiln-cache detach"));
        let cache = guest_script("/usr/local/sbin/kiln-cache", &std::env::temp_dir());
        assert!(cache.contains("mount -t ext4 -o noatime,nosuid,nodev /dev/vdb"), "typed, nosuid,nodev cache mount");
        assert!(yaml.contains("check \"docker.socket enabled\""));
        if !need(&["bash", "find"]) {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kiln-test-docker-allowlist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let d = dir.join("var_lib_docker");
        for n in ["image", "overlay2", "volumes", "buildkit", "swarm", "containers", "plugins", "network", "runtimes", "tmp", "trust"] {
            std::fs::create_dir_all(d.join(n)).unwrap();
            std::fs::write(d.join(n).join("f"), "x").unwrap();
        }
        std::fs::write(d.join("stray"), "x").unwrap();
        std::os::unix::fs::symlink("/", d.join("buildkit2")).unwrap();
        std::fs::remove_dir_all(d.join("buildkit")).unwrap();
        std::os::unix::fs::symlink("/", d.join("buildkit")).unwrap(); // an allowed name that is a symlink goes too
        let line = cache.lines().find(|l| l.contains("-name image")).unwrap().replace("/mnt/cache", &dir.to_string_lossy());
        let o = std::process::Command::new("bash").args(["-c", &format!("set -eu\n{line}")]).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let mut left: Vec<_> = std::fs::read_dir(&d).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        assert_eq!(left, ["image", "overlay2", "volumes"]);
        // First use of a repo: no var_lib_docker yet, and the line must not fail under `set -e`.
        std::fs::remove_dir_all(&d).unwrap();
        let o = std::process::Command::new("bash").args(["-c", &format!("set -eu\n{line}\ntrue")]).output().unwrap();
        assert!(o.status.success());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recipe_pins_runners() {
        assert_eq!(RECIPE, 15);
        for (g, deb) in [(&X64, "amd64"), (&ARM64, "arm64")] {
            let r = recipe(g, "2.338.0", "24.2.0", "");
            assert!(!r.contains("{{"));
            for (name, pin, url) in [
                (
                    "gitlab-runner",
                    &GITLAB_RUNNER,
                    format!("gitlab-runner-downloads.s3.amazonaws.com/v{}/binaries/gitlab-runner-linux-{deb}:", GITLAB_RUNNER.version),
                ),
                (
                    "gitea-runner",
                    &GITEA_RUNNER,
                    format!("gitea.com/gitea/runner/releases/download/v{0}/gitea-runner-{0}-linux-{deb}:", GITEA_RUNNER.version),
                ),
            ] {
                runner_version(pin.version).unwrap();
                for h in [pin.amd64, pin.arm64] {
                    assert!(h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()), "{name}");
                }
                assert!(r.contains(&format!("{name}:https://{url}{}", pin.sha256(g))), "{name} {deb}");
            }
            assert!(r.contains("sha256sum --strict -c -") && r.contains("install -m 0755"));
            // The other architecture's checksum never appears.
            assert!(!r.contains(if deb == "amd64" { GITLAB_RUNNER.arm64 } else { GITLAB_RUNNER.amd64 }));
            // Image checks end the bake before KILN_BAKE_OK.
            let ok = r.find("echo KILN_BAKE_OK").unwrap();
            for c in [
                "vm.memfd_noexec supported",
                "gitlab-runner on the runner user's PATH",
                "docker present",
                "sshd off",
                "no linger",
                "CONFIG_FANOTIFY_ACCESS_PERMISSIONS=y",
            ] {
                assert!(r.find(c).unwrap() < ok, "{c}");
            }
            assert!(
                !r.contains("memfd_noexec=2\n")
                    && r.contains("harden_gitea() { sysctl -w vm.memfd_noexec=2")
                    && r.contains("/proc/config.gz")
            );
        }
    }

    #[test]
    fn rendered_bake_script_parses() {
        let r = recipe(&X64, "2.338.0", "24.2.0", "");
        let script = r
            .split("content: |\n")
            .nth(1)
            .unwrap()
            .lines()
            .take_while(|l| l.starts_with("      "))
            .map(|l| &l[6..])
            .collect::<Vec<_>>()
            .join("\n");
        let o = std::process::Command::new("bash").arg("-n").arg("-c").arg(&script).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    }

    #[test]
    fn only_github_runner_ages() {
        let d = std::env::temp_dir().join(format!("kiln-test-only_github_runner_ages-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(images(&d)).unwrap();
        std::fs::write(
            images(&d).join("base.json"),
            serde_json::json!({ "recipe": RECIPE, "baked_at": 1, "runner_version": "2.1.0", "node_wanted": ["24"] }).to_string(),
        )
        .unwrap();
        let mut cfg = crate::Config::default();
        assert_eq!(image_info(&d, Some("2.2.0".into()), &cfg)["stale"], true);
        cfg.forges = Some(vec![]);
        assert_eq!(image_info(&d, Some("2.2.0".into()), &cfg)["stale"], false);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn held_counts_as_active() {
        assert!(State::Held.is_active() && !State::Held.is_waiting());
    }

    #[test]
    fn image_staleness() {
        let day = 86400;
        assert_eq!(image_age(0, "2.1", Some("2.1"), 3 * day), (3, false));
        assert!(image_age(0, "2.1", Some("2.2"), day).1);
        assert!(image_age(0, "2.1", None, 26 * day).1);
        assert!(!image_age(0, "2.1", None, 25 * day).1);
    }

    // ---- Characterization of the GitHub-facing VM path (see github::characterization). ----

    use crate::forge_test_mock::{self as mock, Mock};

    /// A VM record with every field set to a non-default value.
    fn full_vm() -> Vm {
        Vm {
            id: "kiln-7-0".into(),
            repo: "acme/demo".into(),
            runner_id: Some(4242),
            state: State::Done,
            job: Some("build".into()),
            result: Some("Succeeded".into()),
            job_url: Some("https://github.com/acme/demo/actions/runs/1004/job/5201".into()),
            job_id: None,
            verdict: None,
            refuse_failure: false,
            starts: 0,
            queued_at: Some(1_790_000_000),
            started: 1_790_000_010,
            online_at: Some(1_790_000_020),
            busy_since: Some(1_790_000_030),
            done_at: Some(1_790_000_090),
            ended: Some(1_790_000_095),
            note: Some("done".into()),
            cpus: 4,
            mem_mb: 8192,
            cache: CacheUse::Discarded,
            cache_note: Some("cache not saved: pull_request event".into()),
            ssh: Some("ssh -p 2201 runner@box.example.ts.net".into()),
            ssh_port: Some(2201),
            hold_until: Some(1_790_000_900),
            ssh_hostkeys: vec!["SHA256:placeholder".into()],
            egress: "filtered".into(),
            policy: "0123456789abcdef".into(),
            warm: true,
            mint_failed: false,
            run: Some(Run {
                branch: "fix-login".into(),
                sha: "c3d4e5f60718293a4b5c6d7e8f9012345678a1b2".into(),
                pr: Some(7),
                event: "pull_request".into(),
                title: "Fix login".into(),
                workflow: "Release".into(),
                number: 43,
                file: "release.yml".into(),
                ..Default::default()
            }),
            fork: false,
            pid: None,
            gha: None,
            failure: None,
        }
    }

    #[test]
    fn meta_json_golden() {
        let d = std::env::temp_dir().join(format!("kiln-test-meta_json_golden-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("vms/kiln-7-0")).unwrap();
        write_meta(&d, &full_vm());
        let written = std::fs::read_to_string(d.join("vms/kiln-7-0/meta.json")).unwrap();
        mock::golden("meta.json", &written);
        // Round trip: reading the record back and writing it again changes nothing.
        let back: Vm = serde_json::from_str(&written).unwrap();
        assert_eq!(serde_json::to_string_pretty(&back).unwrap(), written);
        // /api/state sends the same fields compactly.
        mock::golden("vm.json", &serde_json::to_string(&full_vm()).unwrap());
        // A record from before size labels, runs and forks loads with defaults and is upgraded on rewrite.
        let old = r#"{"id":"kiln-5-0","repo":"acme/demo","runner_id":1,"state":"busy","job":"t","result":null,"started":1,"busy_since":2,"ended":null,"note":null}"#;
        mock::golden("meta_legacy_rewritten.json", &serde_json::to_string_pretty(&serde_json::from_str::<Vm>(old).unwrap()).unwrap());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn usage_json_golden() {
        let d = std::env::temp_dir().join(format!("kiln-test-usage_json_golden-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let day = 20_000 * 86400;
        let at = |cpus, from, to| Vm { cpus, busy_since: Some(day + from), done_at: Some(day + to), ..vm("x", State::Done, None) };
        record_usage(&d, &at(4, 0, 61));
        record_usage(&d, &at(4, 10, 20));
        record_usage(&d, &at(2, 0, 600));
        record_usage(&d, &Vm { busy_since: Some(day + 86400), ended: Some(day + 86460), ..vm("y", State::Killed, None) });
        mock::golden("usage.json", &std::fs::read_to_string(d.join("usage.json")).unwrap());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn base_json_golden() {
        // image_info adds runner_latest, age_days, stale and rebake to what the bake wrote.
        let d = std::env::temp_dir().join(format!("kiln-test-base_json_golden-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(images(&d)).unwrap();
        let golden = concat!(env!("CARGO_MANIFEST_DIR"), "/src/testdata/forge/golden/base.json");
        std::fs::copy(golden, images(&d).join("base.json")).unwrap();
        let v = image_info(&d, Some("2.330.0".into()), &crate::Config::default());
        let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            [
                "age_days",
                "apt_wanted",
                "baked_at",
                "node_versions",
                "node_wanted",
                "rebake",
                "recipe",
                "runner_latest",
                "runner_version",
                "stale"
            ]
        );
        assert_eq!(
            (v["runner_version"].as_str(), v["runner_latest"].as_str(), v["stale"].as_bool()),
            (Some("2.329.0"), Some("2.330.0"), Some(true))
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn io_uring_exhaustion_backs_off_and_collapses_repeats() {
        let app = App::for_tests();
        let dir = app.data.join("vms").join("a");
        std::fs::create_dir_all(&dir).unwrap();
        app.vms.lock().unwrap().push(vm("a", State::Booting, None));
        // The first failure keeps its record and starts the pause (30 s << 1).
        assert!(!io_uring_hit(&app, "a", "acme/demo", &dir).await);
        let (fails, at) = *app.io_uring.lock().unwrap();
        assert_eq!(fails, 1);
        assert!((at - now()).abs_diff(60) <= 1, "{}", at - now());
        assert_eq!(app.vms.lock().unwrap().len(), 1);
        // A repeat is dropped (record and directory), and the delay doubles.
        app.vms.lock().unwrap().push(vm("b", State::Booting, None));
        let dir = app.data.join("vms").join("b");
        std::fs::create_dir_all(&dir).unwrap();
        assert!(io_uring_hit(&app, "b", "acme/demo", &dir).await);
        assert!(!app.vms.lock().unwrap().iter().any(|v| v.id == "b") && !dir.exists());
        assert_eq!(app.io_uring.lock().unwrap().0, 2);
    }

    /// An idle waiting VM with runner `rid`, registered with `app`.
    fn waiting(app: &App, id: &str, rid: u64) -> Arc<tokio::sync::Notify> {
        app.vms.lock().unwrap().push(Vm { runner_id: Some(rid), ..vm(id, State::Idle, Some(1)) });
        let k = Arc::new(tokio::sync::Notify::new());
        app.kills.lock().unwrap().insert(id.into(), k.clone());
        k
    }

    async fn killed(k: &tokio::sync::Notify) -> bool {
        tokio::time::timeout(Duration::from_millis(50), k.notified()).await.is_ok()
    }

    #[tokio::test]
    async fn reaping_goes_through_runner_deregistration() {
        let m = Mock::github().await;
        let app = mock::app("reap", &m, crate::Config::default());
        let (a, b) = (waiting(&app, "kiln-1-0", 11), waiting(&app, "kiln-1-1", 12));
        // 11 deregisters (204): its VM is killed. 12 got a job meanwhile (422): it lives.
        m.fail("DELETE", "/repos/acme/demo/actions/runners/12", 422, "Runner is busy");
        retire(&app, "acme/demo", vec![("kiln-1-0".into(), 11), ("kiln-1-1".into(), 12)], Reason::Surplus).await;
        assert!(killed(&a).await && !killed(&b).await);
        let vms = app.vms.lock().unwrap();
        assert_eq!(vms[0].note.as_deref(), Some("no job left for this runner"));
        assert_eq!(vms[1].note, None);
        assert_eq!(m.requests(), ["DELETE /repos/acme/demo/actions/runners/11", "DELETE /repos/acme/demo/actions/runners/12"]);
    }

    #[test]
    fn any_forges_registration_refusal_feeds_the_launch_backoff() {
        use crate::github::MintError;
        let refusal = |status, forge| MintError { forge, status, endpoint: "x", message: String::new() };
        let class = |e: anyhow::Error| registration_refusal(&e);
        let gh = MintError { forge: "GitHub", status: Some(503), endpoint: "generate-jitconfig", message: String::new() };
        assert_eq!(class(gh.into()), Some((true, Some(503))));
        assert_eq!(class(refusal(Some(502), "Gitea").into()), Some((true, Some(502))));
        assert_eq!(class(refusal(None, "GitLab").into()), Some((true, None)));
        assert_eq!(class(refusal(Some(403), "Gitea").into()), Some((false, Some(403))));
        assert_eq!(class(anyhow::anyhow!("qemu-img")), None);
    }

    #[tokio::test]
    async fn run_mints_before_anything_else() {
        let m = Mock::github().await;
        let cfg = crate::Config { vm_cpus: 4, ..Default::default() };
        let app = mock::app("run-mint", &m, cfg.clone());
        let dir = app.data.join("vms/kiln-5-0");
        app.vms.lock().unwrap().push(Vm { runner_id: None, ..vm("kiln-5-0", State::Booting, None) });
        let (kill, release) = (tokio::sync::Notify::new(), tokio::sync::Notify::new());
        // The mint succeeds; the VM then fails at `qemu-img` (not installed here, or no base image).
        let e = run(&app, "kiln-5-0", "acme/demo", &dir, &kill, &release).await.unwrap_err();
        assert!(e.downcast_ref::<crate::github::MintError>().is_none(), "{e:#}");
        let req = m.log().remove(0);
        assert_eq!((req.method.as_str(), req.path.as_str()), ("POST", "/repos/acme/demo/actions/runners/generate-jitconfig"));
        let body = req.body.unwrap();
        assert_eq!((body["name"].as_str(), body["runner_group_id"].as_u64()), (Some("kiln-5-0"), Some(1)));
        assert_eq!(body["labels"], serde_json::json!(cfg.runner_labels(4)));
        // Recorded first, so cleanup deregisters it; the secret holds exactly the JIT config, owner-only.
        assert_eq!(app.vms.lock().unwrap()[0].runner_id, Some(4242));
        let secret = dir.join("q/jit");
        assert_eq!(std::fs::read_to_string(&secret).unwrap(), "kiln.jit=eyJydW5uZXIiOiJwbGFjZWhvbGRlciJ9");
        assert_eq!(std::os::unix::fs::MetadataExt::mode(&std::fs::metadata(&secret).unwrap()) & 0o777, 0o600);
        assert!(dir.join("meta.json").exists(), "persisted right after the mint");
        // A refused registration is a MintError, leaves no VM directory and no runner id.
        let app = mock::app("run-refused", &m, cfg);
        let dir = app.data.join("vms/kiln-6-0");
        app.vms.lock().unwrap().push(Vm { runner_id: None, ..vm("kiln-6-0", State::Booting, None) });
        m.fail("POST", "/repos/acme/demo/actions/runners/generate-jitconfig", 422, "Validation Failed");
        let e = run(&app, "kiln-6-0", "acme/demo", &dir, &kill, &release).await.unwrap_err();
        let e = e.downcast::<crate::github::MintError>().unwrap();
        assert_eq!((e.status, e.message.as_str()), (Some(422), "Validation Failed"));
        assert!(!dir.exists() && app.vms.lock().unwrap()[0].runner_id.is_none());
    }

    /// A VM that ran job `jid` of run `rid` and now has its cache overlay to settle.
    fn cache_vm(app: &App, id: &str, jid: u64, rid: u64) {
        let url = format!("https://github.com/acme/demo/actions/runs/{rid}/job/{jid}");
        app.vms.lock().unwrap().push(Vm {
            job: Some("build".into()),
            result: Some("Succeeded".into()),
            job_url: Some(url),
            starts: 1,
            cache: CacheUse::Read,
            ..vm(id, State::Done, None)
        });
    }

    /// A gated forge's cache commit needs the host's own ok for exactly the bound job.
    #[tokio::test]
    async fn a_gated_forge_commits_only_after_an_ok_verdict_for_the_bound_job() {
        use crate::forge::{Forge, ForgeCfg, ForgeId, Kind};
        let m = Mock::github().await;
        let app = mock::app("gated-verdict", &m, crate::Config::default());
        let cfg = ForgeCfg {
            id: ForgeId::new("gl").unwrap(),
            kind: Kind::GitLab,
            url: Some("https://gitlab.example.org".into()),
            credential: None,
            network: None,
            repos: vec![],
            extra: Default::default(),
        };
        app.forges.insert(cfg.clone(), Forge::GitLab(Box::new(crate::forge::gitlab::GitLab::new(&cfg, &app.data).unwrap())));
        let why = |id: &'static str, verdict: Option<(&'static str, &'static str)>| {
            let app = app.clone();
            async move {
                app.vms.lock().unwrap().push(Vm {
                    repo: "gl:acme/demo".into(),
                    job: Some("build".into()),
                    result: Some("Succeeded".into()),
                    job_id: Some("42".into()),
                    verdict: verdict.map(|(c, j)| (c.into(), j.into())),
                    starts: 1,
                    cache: CacheUse::Read,
                    ..vm(id, State::Done, None)
                });
                finish_cache(&app, id, "gl:acme/demo", &app.data.join("vms").join(id), true).await;
                app.vms.lock().unwrap().iter().find(|v| v.id == id).cloned().unwrap().cache_note.unwrap_or_default()
            }
        };
        let none = "cache not saved: the host recorded no ok verdict for this job";
        assert_eq!(why("g1", None).await, none, "the gate never ran");
        assert_eq!(why("g2", Some(("cold", "42"))).await, none, "cold never commits");
        assert_eq!(why("g3", Some(("ok", "41"))).await, none, "an ok for another job");
        assert_eq!(why("g4", Some(("refuse", "42"))).await, none);
    }

    /// GitLab prints no result, so the debug hold asks the job API before `decide` (and fails closed).
    #[tokio::test]
    async fn the_debug_hold_gets_a_gated_forges_result_from_the_api() {
        use crate::forge::{Forge, ForgeCfg, ForgeId, Kind};
        let (gh, gl) = (Mock::github().await, Mock::start().await);
        let app = mock::app("api-result", &gh, crate::Config::default());
        let cfg = ForgeCfg {
            id: ForgeId::new("gl").unwrap(),
            kind: Kind::GitLab,
            url: Some("https://gitlab.example.org".into()),
            credential: None,
            network: None,
            repos: vec![],
            extra: Default::default(),
        };
        let g = crate::forge::gitlab::GitLab::for_mock(&cfg, &app.data, &gl.base, "tok");
        let forge = Forge::GitLab(Box::new(g));
        let rr = RepoRef::parse("gl:acme/demo").unwrap();
        gl.route("GET", "/api/v4/projects/acme%2Fdemo", 200, crate::forge_test_mock::fixture_in("gitlab", "project.json"));
        let job = |n: u64, status: &str, runner: u64| {
            serde_json::json!({"id": n, "status": status, "runner": {"id": runner}, "ref": "main", "tag": false,
                "pipeline": {"project_id": 1, "source": "push"}})
            .to_string()
        };
        let bound = |id: &str, n: u64, verdict: &str| {
            app.vms.lock().unwrap().push(Vm {
                repo: "gl:acme/demo".into(),
                job: Some("build".into()),
                job_id: Some(n.to_string()),
                verdict: Some((verdict.into(), n.to_string())),
                starts: 1,
                runner_id: Some(79),
                ..vm(id, State::Busy, None)
            });
            app.vms.lock().unwrap().last().cloned().unwrap()
        };
        let hold = |v: &Vm| decide(30, true, v.job.is_some(), v.result.as_deref());
        gl.route("GET", "/api/v4/projects/1/jobs/1001", 200, job(1001, "failed", 79));
        let v = bound("a1", 1001, "ok");
        let r = api_result(&app, "a1", &forge, &rr, &v, Duration::from_secs(5)).await.expect("a result");
        assert_eq!((r.result.as_deref(), hold(&r)), (Some("Failed"), Some(1800)));
        // Not the VM's runner, an API error, no ok verdict: no result, so the guest is released.
        gl.route("GET", "/api/v4/projects/1/jobs/1002", 200, job(1002, "failed", 80));
        assert!(api_result(&app, "a2", &forge, &rr, &bound("a2", 1002, "ok"), Duration::from_secs(5)).await.is_none());
        gl.route("GET", "/api/v4/projects/1/jobs/1003", 500, "{}");
        assert!(api_result(&app, "a3", &forge, &rr, &bound("a3", 1003, "ok"), Duration::from_secs(5)).await.is_none());
        gl.route("GET", "/api/v4/projects/1/jobs/1004", 200, job(1004, "failed", 79));
        assert!(api_result(&app, "a4", &forge, &rr, &bound("a4", 1004, "refuse"), Duration::from_secs(5)).await.is_none());
    }

    #[tokio::test]
    async fn finish_cache_asks_github_and_decides() {
        let m = Mock::github().await;
        let app = mock::app("finish-cache", &m, crate::Config::default());
        let r = "/repos/acme/demo";
        let settle = |id: &'static str, done: bool| {
            let (app, dir) = (app.clone(), app.data.join("vms").join(id));
            async move {
                finish_cache(&app, id, "acme/demo", &dir, done).await;
                let v = app.vms.lock().unwrap().iter().find(|v| v.id == id).cloned().unwrap();
                (v.cache, v.cache_note.unwrap_or_default())
            }
        };
        for (id, jid, rid) in [("c1", 6001, 2001), ("c2", 6002, 2002), ("c3", 6003, 2003), ("c4", 6004, 2004)] {
            cache_vm(&app, id, jid, rid);
        }
        // Trusted (push to the default branch, GitHub says success): the verdict passes, and the
        // overlay (not created in this test) is what stops the commit.
        let (c, n) = settle("c1", true).await;
        assert_eq!((c, n.as_str()), (CacheUse::Discarded, "cache not saved: overlay is not a regular file"));
        assert_eq!(
            m.requests(),
            [
                format!("GET {r}/actions/jobs/6001"),
                format!("GET {r}/actions/runs/2001"),
                format!("GET {r}"),
                format!("GET {r}/git/ref/heads/main"),
                format!("GET {r}/compare/a1b2c3d4e5f60718293a4b5c6d7e8f9012345678...a1b2c3d4e5f60718293a4b5c6d7e8f9012345678"),
            ]
        );
        assert_eq!(settle("c2", true).await.1, "cache not saved: pull_request event");
        assert_eq!(settle("c3", true).await.1, "cache not saved: branch v1.0 is not the default (main)");
        assert_eq!(settle("c4", true).await.1, "cache not saved: branch main (commit c3d4e5f not on main) is not the default (main)");
        // The console said the job did not finish: GitHub is not even asked.
        m.clear_log();
        cache_vm(&app, "c5", 6001, 2001);
        assert_eq!(settle("c5", false).await.1, "cache not saved: job did not succeed");
        assert!(m.log().is_empty());
        // No job page recorded. This used to read "no job page"; the console check (exactly one job
        // start and a bound id) now runs before the API is asked, and says it in its own words.
        cache_vm(&app, "c6", 6001, 2001);
        app.vms.lock().unwrap().last_mut().unwrap().job_url = None;
        assert_eq!(settle("c6", true).await.1, "cache not saved: a job started but no job id is bound");
        // The console's own job count gates the commit, without asking GitHub.
        m.clear_log();
        cache_vm(&app, "c8", 6001, 2001);
        app.vms.lock().unwrap().last_mut().unwrap().starts = 2;
        assert_eq!(settle("c8", true).await.1, "cache not saved: more than one job started on this runner");
        cache_vm(&app, "c10", 6001, 2001);
        app.vms.lock().unwrap().last_mut().unwrap().starts = 0;
        assert_eq!(settle("c10", true).await.1, "cache not saved: the console showed no job start");
        assert!(m.log().is_empty(), "no refusal asked GitHub");
        // GitHub failing: fail closed.
        m.fail("GET", &format!("{r}/actions/jobs/6001"), 500, "oops");
        cache_vm(&app, "c7", 6001, 2001);
        let (c, n) = settle("c7", true).await;
        assert!(
            c == CacheUse::Discarded
                && n.starts_with("cache not saved: could not verify the trigger (GET repos/acme/demo/actions/jobs/6001: 500"),
            "{n}"
        );
    }

    #[test]
    fn repo_identity_is_forge_kind_host_and_path() {
        use crate::forge::{ForgeCfg, ForgeId, Kind};
        let f = |id: &str, kind, url: &str| ForgeCfg {
            id: ForgeId::new(id).unwrap(),
            kind,
            url: Some(url.into()),
            credential: None,
            network: None,
            repos: vec![],
            extra: Default::default(),
        };
        let cfg = crate::Config {
            forges: Some(vec![
                f("gl", Kind::GitLab, "https://GitLab.example.org"),
                f("g2", Kind::GitLab, "https://other.example.org:8443/x"),
            ]),
            ..crate::Config::default()
        };
        assert_eq!(repo_identity(&cfg, "Acme/My.Repo"), "github|github.com|acme/my.repo");
        assert_eq!(repo_identity(&cfg, "gl:Grp/Sub/P"), "gitlab|gitlab.example.org:443|grp/sub/p");
        assert_eq!(repo_identity(&cfg, "g2:grp/p"), "gitlab|other.example.org:8443|grp/p");
        assert_eq!(repo_identity(&cfg, "acme/my_repo"), "github|github.com|acme/my_repo");
        assert_eq!(repo_identity(&cfg, "bad repo"), "unparsed|bad repo");
        // The same path on two forges, and a re-added id for another host, are different repos.
        assert_ne!(repo_identity(&cfg, "gl:a/b"), repo_identity(&cfg, "g2:a/b"));
        assert_ne!(repo_identity(&cfg, "gl:a/b"), repo_identity(&crate::Config::default(), "gl:a/b"));
        assert_eq!(repo_identity(&crate::Config::default(), "gl:acme/demo"), "unparsed|gl:acme/demo", "not GitHub's acme/demo");
    }

    #[test]
    fn gha_policy_table() {
        let on = crate::Config { gha_cache: true, cache: true, ..crate::Config::default() };
        let v = |s| Vm { runner_id: Some(7), repo: "Acme/Demo".into(), cache: CacheUse::Read, ..vm("kiln-1-0", s, None) };
        let p =
            |cfg: &crate::Config, v: &Vm, image: Option<&str>, jwt| gha_caller(cfg, v, image, jwt).map(|c| (c.local, c.can_write, c.repo));
        let ident = "github|github.com|acme/demo".to_string();
        for s in [State::Booting, State::Idle, State::Busy] {
            assert_eq!(p(&on, &v(s), Some("patched"), None), Ok((true, true, ident.clone())), "{s:?}");
        }
        assert_eq!(p(&on, &v(State::Busy), Some("patched"), Some(7)), Ok((true, true, ident.clone())), "a matching runner_id");
        let off = |c: crate::Config| p(&c, &v(State::Busy), Some("patched"), None).map(|x| (x.0, x.1));
        assert_eq!(off(crate::Config { gha_cache: false, ..on.clone() }), Ok((false, false)), "gha_cache off: proxied");
        assert_eq!(off(crate::Config { cache: false, ..on.clone() }), Ok((false, false)), "repo cache off");
        for image in [Some("unsupported: no report"), None] {
            assert_eq!(p(&on, &v(State::Busy), image, None).map(|x| x.0), Ok(false), "image {image:?}");
        }
        for s in [State::Done, State::Failed, State::Killed, State::Lost, State::Held] {
            assert!(p(&on, &v(s), Some("patched"), None).is_err(), "{s:?} is not live");
        }
        // A cold run (tag, release) or a refusal had its cache disk discarded: whatever the job does, it gets no local cache.
        let cold = |cache, verdict: Option<&str>| {
            let v = Vm { cache, verdict: verdict.map(|c| (c.to_string(), "9".to_string())), ..v(State::Busy) };
            p(&on, &v, Some("patched"), None).map(|x| (x.0, x.1))
        };
        assert_eq!(cold(CacheUse::Read, Some("ok")), Ok((true, true)));
        assert_eq!(cold(CacheUse::Read, None), Ok((true, true)));
        for (cache, verdict) in [
            (CacheUse::Discarded, Some("cold")),
            (CacheUse::Read, Some("cold")),
            (CacheUse::Read, Some("refuse")),
            (CacheUse::Discarded, None),
        ] {
            assert_eq!(cold(cache, verdict), Ok((false, false)), "{cache:?} {verdict:?}");
        }
        // Reads but no writes: no cache disk (it was being committed at boot), or a run whose saves cannot be promoted.
        assert_eq!(cold(CacheUse::None, None), Ok((true, false)), "no cache disk");
        let run = |event: &str| Vm { run: Some(Run { event: event.into(), ..Run::default() }), ..v(State::Busy) };
        assert_eq!(p(&on, &run("pull_request"), Some("patched"), None).map(|x| (x.0, x.1)), Ok((true, false)), "pull request");
        assert_eq!(p(&on, &run("push"), Some("patched"), None).map(|x| (x.0, x.1)), Ok((true, true)), "push");
        assert!(p(&on, &v(State::Busy), Some("patched"), Some(8)).is_err(), "a token for another runner");
        assert!(p(&on, &Vm { runner_id: None, ..v(State::Busy) }, Some("patched"), Some(8)).is_err());
    }

    /// An app whose qemu-img is the fake with a valid overlay header for `id`, so a trusted job reaches the commit.
    fn gha_vm(app: &App, d: &Path, id: &str, jid: u64, rid: u64, key: &str) -> PathBuf {
        cache_vm(app, id, jid, rid);
        let dir = app.data.join("vms").join(id);
        std::fs::create_dir_all(qemu_dir(&dir)).unwrap();
        std::fs::write(qemu_dir(&dir).join("cache.qcow2"), "overlay").unwrap();
        let info = serde_json::json!({ "format": "qcow2", "format-specific": { "type": "qcow2", "data": { "corrupt": false } },
            "backing-filename": cache_file(&app.data, "acme/demo"), "backing-filename-format": "qcow2" });
        std::fs::write(d.join("info.json"), info.to_string()).unwrap();
        let c = crate::ghacache::tests::caller(id, &repo_identity(&app.cfg(), "acme/demo"));
        crate::ghacache::tests::seed(&app.data.join("gha-cache"), "staged", &c, key, "v", 1, b"data");
        crate::ghacache::count(id, 2, 1);
        dir
    }

    /// The Actions cache's staged entries follow the cache disk's verdict: promoted for the one trusted job, deleted
    /// for a pull request, a failed job, a VM that never had the disk and a VM that ended before it ran.
    #[tokio::test]
    async fn finish_cache_promotes_or_discards_staged_actions_cache_entries() {
        let m = Mock::github().await;
        let mut app = mock::app("gha-promote", &m, crate::Config::default());
        let d = std::env::temp_dir().join(format!("kiln-test-gha-promote-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        Arc::get_mut(&mut app).unwrap().qemu_img = fake_qemu(&d);
        std::fs::create_dir_all(app.data.join("cache")).unwrap();
        let root = app.data.join("gha-cache");
        let ident = repo_identity(&app.cfg(), "acme/demo");
        let reader = crate::ghacache::tests::caller("reader", &ident);
        let trusted = |key: &str| crate::ghacache::lookup_for_tests(&root, &reader, key);
        let settle = |id: &'static str, done: bool| {
            let (app, dir) = (app.clone(), app.data.join("vms").join(id));
            async move {
                finish_cache(&app, id, "acme/demo", &dir, done).await;
                app.vms.lock().unwrap().iter().find(|v| v.id == id).cloned().unwrap()
            }
        };
        gha_vm(&app, &d, "g1", 6001, 2001, "k-trusted");
        let v = settle("g1", true).await;
        assert_eq!(v.cache, CacheUse::Committed, "{:?}", v.cache_note);
        let g = v.gha.unwrap();
        assert_eq!((g.restored, g.saved, g.outcome.as_str(), g.reason.as_str()), (2, 1, "promoted", "1 promoted, 0 dropped"));
        assert!(trusted("k-trusted") && !root.join("staged").join("g1").exists());
        // A pull request, a console that said failure, a missing cache disk, and an unfinished job: all deleted.
        gha_vm(&app, &d, "g2", 6002, 2002, "k-pr");
        let g = settle("g2", true).await.gha.unwrap();
        assert_eq!((g.outcome.as_str(), g.reason.as_str()), ("discarded", "pull_request event"));
        gha_vm(&app, &d, "g3", 6001, 2001, "k-failed");
        let g = settle("g3", false).await.gha.unwrap();
        assert_eq!((g.outcome.as_str(), g.reason.as_str()), ("discarded", "job did not succeed"));
        gha_vm(&app, &d, "g4", 6001, 2001, "k-nodisk");
        app.vms.lock().unwrap().iter_mut().find(|v| v.id == "g4").unwrap().cache = CacheUse::None;
        let g = settle("g4", true).await.gha.unwrap();
        assert_eq!((g.outcome.as_str(), g.reason.as_str()), ("discarded", "no cache disk was attached"));
        gha_vm(&app, &d, "g5", 6001, 2001, "k-nojob");
        app.vms.lock().unwrap().iter_mut().find(|v| v.id == "g5").unwrap().job = None;
        assert_eq!(settle("g5", false).await.gha.unwrap().outcome, "discarded");
        for k in ["k-pr", "k-failed", "k-nodisk", "k-nojob"] {
            assert!(!trusted(k), "{k}");
        }
        assert!(["g2", "g3", "g4", "g5"].iter().all(|i| !root.join("staged").join(i).exists()));
        // A VM the record of which is gone is discarded too.
        crate::ghacache::tests::seed(&root, "staged", &crate::ghacache::tests::caller("g6", &ident), "k-gone", "v", 1, b"x");
        finish_cache(&app, "g6", "acme/demo", &app.data.join("vms/g6"), false).await;
        assert!(!root.join("staged").join("g6").exists());
    }

    /// "Clear cache" clears the repo's Actions cache entries along with its cache disk, and only that repo's.
    #[test]
    fn clear_cache_clears_the_actions_cache_too() {
        let (app, d) = cache_app("clear-gha");
        let root = app.data.join("gha-cache");
        let (id, other) = (repo_identity(&app.cfg(), "acme/demo"), repo_identity(&app.cfg(), "acme/other"));
        let (c, o) = (crate::ghacache::tests::caller("v", &id), crate::ghacache::tests::caller("v", &other));
        crate::ghacache::tests::seed(&root, "trusted", &c, "k", "v", 1, b"x");
        crate::ghacache::tests::seed(&root, "trusted", &o, "k", "v", 1, b"x");
        std::fs::write(cache_file(&app.data, "acme/demo"), "disk").unwrap();
        clear_cache(&app, "acme/demo").unwrap();
        assert!(!crate::ghacache::lookup_for_tests(&root, &c, "k") && !cache_file(&app.data, "acme/demo").exists());
        assert!(crate::ghacache::lookup_for_tests(&root, &o, "k"), "another repo is untouched");
        let _ = d;
    }

    /// The real resolver end to end: this process plays the VM (its pid is the one kiln "started"), and a request whose
    /// token names another runner is not identified.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn gha_resolver_identifies_a_connection_from_the_kernel() {
        let app = App::for_tests();
        *app.cfg.write().unwrap() = crate::Config { gha_cache: true, ..crate::Config::default() };
        std::fs::create_dir_all(images(&app.data)).unwrap();
        std::fs::write(images(&app.data).join("base.json"), r#"{"gha_cache":"patched"}"#).unwrap();
        app.vms.lock().unwrap().push(Vm { pid: Some(std::process::id()), runner_id: Some(7), ..vm("kiln-1-0", State::Busy, None) });
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = l.local_addr().unwrap();
        let c = tokio::net::TcpStream::connect(server).await.unwrap();
        let (_s, _) = l.accept().await.unwrap();
        let peer = c.local_addr().unwrap();
        let resolve = gha_resolver_with(app.clone(), server, || true);
        let c1 = resolve(peer, &axum::http::HeaderMap::new()).expect("identified");
        assert_eq!((c1.vm_id.as_str(), c1.local, c1.repo.as_str()), ("kiln-1-0", true, "github|github.com|o/n"));
        let jwt = |rid: u64| {
            let p = base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, format!(r#"{{"runner_id":{rid}}}"#));
            let mut h = axum::http::HeaderMap::new();
            h.insert("authorization", format!("Bearer e30.{p}.x").parse().unwrap());
            h
        };
        assert!(resolve(peer, &jwt(7)).is_some());
        assert!(resolve(peer, &jwt(8)).is_none(), "a token for another runner is unidentified");
        // Without working scopes the pid fallback identifies the VM but never grants the local cache.
        let c2 = gha_resolver_with(app.clone(), server, || false)(peer, &axum::http::HeaderMap::new()).expect("still identified");
        assert_eq!((c2.vm_id.as_str(), c2.local, c2.can_write), ("kiln-1-0", false, false));
        app.vms.lock().unwrap()[0].state = State::Done;
        assert!(resolve(peer, &axum::http::HeaderMap::new()).is_none(), "a finished VM is unidentified");
    }
}
