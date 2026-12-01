//! Dashboard + JSON API. Reachable only from loopback and the tailnet.

use crate::{App, Config, mirror, now, platform, update, vm};
use anyhow::{Context, anyhow, bail};
use axum::{
    Extension, Json, Router,
    extract::{ConnectInfo, Path, Query, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use tokio::process::Command;

type S = State<Arc<App>>;

pub struct Error(anyhow::Error);
impl<E: Into<anyhow::Error>> From<E> for Error {
    fn from(e: E) -> Self {
        Self(e.into())
    }
}
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (StatusCode::BAD_REQUEST, format!("{:#}", self.0)).into_response()
    }
}
type R<T> = Result<T, Error>;

/// The address actually bound; a config change to `listen` needs a restart.
static RUNNING_LISTEN: Mutex<Option<String>> = Mutex::new(None);
/// Set when the configured listen could not be bound and kiln serves elsewhere (banner). Cleared
/// when `serve_when_bindable` gets the configured address after all.
static LISTEN_FALLBACK: Mutex<Option<String>> = Mutex::new(None);

fn running_listen() -> Option<String> {
    RUNNING_LISTEN.lock().unwrap().clone()
}
/// Where kiln serves when neither the configured nor the last working listen binds.
const LOCAL_LISTEN: &str = "127.0.0.1:7878";

/// Why kiln could not serve on `new` once restarted, from a test bind's error (`e`, None if
/// it bound); None if it can. `AddrInUse` on the port of `running` (the listener this
/// process holds) is expected: the restart releases it.
fn bind_refusal(new: &str, running: Option<&str>, e: Option<&std::io::Error>) -> Option<String> {
    use std::io::ErrorKind::*;
    let Ok(addr) = new.parse::<SocketAddr>() else {
        return Some(format!("listen {new:?} is not an address like 0.0.0.0:7878"));
    };
    let e = e?;
    let held = running.and_then(|r| r.parse::<SocketAddr>().ok()).is_some_and(|r| r.port() == addr.port());
    Some(match e.kind() {
        AddrInUse if held => return None,
        AddrNotAvailable => format!("listen {new} cannot be bound: {} is not an address of this machine ({e})", addr.ip()),
        PermissionDenied => format!("listen {new} cannot be bound: port {} is privileged, use 1024 or above ({e})", addr.port()),
        AddrInUse => format!("listen {new} cannot be bound: port {} is in use by another program ({e})", addr.port()),
        _ => format!("listen {new} cannot be bound: {e}"),
    })
}

/// Test-bind `new` (then release it): why a kiln restarted on it would not serve, if it would not.
pub fn listen_refusal(new: &str) -> Option<String> {
    let e = new.parse::<SocketAddr>().ok().and_then(|a| std::net::TcpListener::bind(a).err());
    bind_refusal(new, running_listen().as_deref(), e.as_ref())
}

/// Startup: addresses to try when `configured` fails to bind with `kind`. Only an address
/// problem (not on this machine, privileged port) falls back: the last listen that bound,
/// then loopback, so the box stays reachable. Anything else fails as before.
fn listen_fallbacks(configured: &str, last: Option<&str>, kind: std::io::ErrorKind) -> Vec<String> {
    use std::io::ErrorKind::*;
    let mut v: Vec<String> = vec![];
    if matches!(kind, AddrNotAvailable | PermissionDenied) {
        for a in last.into_iter().chain([LOCAL_LISTEN]) {
            if a != configured && a.parse::<SocketAddr>().is_ok() && !v.iter().any(|x| x == a) {
                v.push(a.into());
            }
        }
    }
    v
}

/// Bind the configured listen, else a fallback (see `listen_fallbacks`). The listen that
/// bound is kept in <data>/listen.last.
async fn bind_listen(data: &std::path::Path, listen: &str) -> anyhow::Result<(tokio::net::TcpListener, String)> {
    let last_file = data.join("listen.last");
    let e = match tokio::net::TcpListener::bind(listen).await {
        Ok(l) => {
            let _ = std::fs::write(&last_file, listen);
            return Ok((l, listen.into()));
        }
        Err(e) => e,
    };
    let last = std::fs::read_to_string(&last_file).ok();
    for alt in listen_fallbacks(listen, last.as_deref().map(str::trim), e.kind()) {
        if let Ok(l) = tokio::net::TcpListener::bind(&alt).await {
            let msg = format!("listen {listen} could not be bound ({e}); serving on {alt}");
            tracing::error!("{msg}. Fix the listen address in Settings › Access");
            *LISTEN_FALLBACK.lock().unwrap() = Some(msg);
            return Ok((l, alt));
        }
    }
    Err(e).with_context(|| format!("bind {listen}"))
}

/// Every route of the dashboard. The guard layer is added by `serve`, around all of them: a route added here is guarded,
/// and `no_route_answers_without_the_key` reads this very function's text to test each one.
fn api_router() -> Router<Arc<App>> {
    Router::new()
        .route("/", get(|| async { Html(PAGE.as_str()) }))
        .route("/manifest.webmanifest", get(manifest))
        .route("/sw.js", get(sw))
        .route("/icon.svg", get(|| async { icon_file("icon.svg") }))
        .route("/icons/{name}", get(|Path(name): Path<String>| async move { icon_file(&name) }))
        .route("/burn/{name}", get(|Path(name): Path<String>| async move { burn_file(&name) }))
        .route("/api/state", get(state))
        .route("/api/analytics", get(analytics))
        .route("/api/host", get(|| async { Json(crate::host::recent(usize::MAX)) }))
        .route("/api/config", post(set_config))
        .route("/api/token", post(set_token))
        .route("/api/app", post(app_manual).delete(app_remove))
        .route("/api/app/manifest", post(app_manifest))
        .route("/api/app/convert", post(app_convert))
        .route("/api/app/refresh", post(app_refresh))
        .route("/api/doctor", get(doctor))
        .route("/api/log", get(log))
        .route("/api/vms/{id}/kill", post(kill))
        .route("/api/vms/{id}/release", post(release))
        .route("/api/cache/clear", post(cache_clear))
        .route("/api/onboard", get(onboard))
        .route("/api/onboard/hello", post(onboard_hello))
        .route("/api/bake", post(bake))
        .route("/api/telemetry", get(|State(app): S| async move { Json(crate::telemetry::preview(&app)) }))
        .route("/api/update", get(update_get))
        .route("/api/update/check", post(update_check))
        .route("/api/update/apply", post(update_apply))
        .route("/api/update/cancel", post(update_cancel))
        .route("/api/restart", post(restart))
        .route("/api/restart/cancel", post(restart_cancel))
        .route("/api/tailscale", get(ts_status))
        .route("/api/tailscale/netcheck", get(ts_netcheck))
        .route("/api/tailscale/ping", post(ts_ping))
        .route("/api/tailscale/serve", post(ts_serve))
        .route("/api/forges", get(forges_list).post(forge_add))
        .route("/api/forges/{id}", axum::routing::delete(forge_remove))
        .route("/api/forges/{id}/token", post(forge_token))
        .route("/api/forges/{id}/check", post(forge_check))
        .route("/api/forges/{id}/repos", post(forge_repos))
        .route("/api/runs", get(runs_list))
        .route("/api/runs/{id}", get(run_get))
        .route("/api/runs/{id}/rerun", post(run_rerun))
        .route("/api/runs/{id}/cancel", post(run_cancel))
        .route("/api/jobs/{id}/log", get(job_log))
        .route("/api/workflows", get(workflows))
        .route("/api/dispatch", post(dispatch))
        .merge(crate::notify::routes())
}

pub async fn serve(app: Arc<App>) -> anyhow::Result<()> {
    load_key(&app.data)?;
    let router = api_router().layer(middleware::from_fn_with_state(app.clone(), guard)).with_state(app.clone());
    let configured = app.cfg().listen;
    let (listener, addr) = bind_listen(&app.data, &configured).await?;
    *RUNNING_LISTEN.lock().unwrap() = Some(addr.clone());
    if addr != configured {
        // A tailnet address is not there yet when tailscaled comes up after kiln: serve on it as soon as it is.
        tokio::spawn(serve_when_bindable(app.data.clone(), configured, router.clone()));
    }
    let sock = app.data.join("serve.sock");
    // Without the socket (e.g. a KILN_DATA path past the ~108-byte unix socket limit) kiln still
    // serves; HTTPS via tailscale serve then proxies to loopback, where the API needs the key.
    match bind_serve_socket(&sock) {
        Ok(unix) => {
            let _ = SERVE_SOCKET.set(true);
            tracing::info!("dashboard on http://{addr} and {} (for tailscale serve)", sock.display());
            tokio::try_join!(
                axum::serve(listener, router.clone().into_make_service_with_connect_info::<Via>()).into_future(),
                axum::serve(unix, router.into_make_service_with_connect_info::<Via>()).into_future(),
            )?;
        }
        Err(e) => {
            tracing::warn!("no tailscale serve socket at {}: {e:#}; HTTPS will need the dashboard key", sock.display());
            tracing::info!("dashboard on http://{addr}");
            axum::serve(listener, router.into_make_service_with_connect_info::<Via>()).await?;
        }
    }
    Ok(())
}

/// Waits (5 s, doubling to 30 s) until `listen` can be bound, then serves `router` on it as well, and
/// the banner and "restart needed" follow it. Runs only when startup had to fall back from it.
async fn serve_when_bindable(data: std::path::PathBuf, listen: String, router: Router) {
    let l = bind_when_possible(&listen, |n| Duration::from_secs(crate::boot::retry_secs(n, 30))).await;
    tracing::info!("listen {listen} can be bound now: serving on it too");
    let _ = std::fs::write(data.join("listen.last"), &listen);
    *LISTEN_FALLBACK.lock().unwrap() = None;
    *RUNNING_LISTEN.lock().unwrap() = Some(listen);
    if let Err(e) = axum::serve(l, router.into_make_service_with_connect_info::<Via>()).await {
        tracing::error!("dashboard listener: {e}");
    }
}

/// Tries `listen` again after `wait(1)`, `wait(2)`, ... until it binds.
async fn bind_when_possible(listen: &str, wait: impl Fn(u32) -> Duration) -> tokio::net::TcpListener {
    for n in 1.. {
        tokio::time::sleep(wait(n)).await;
        if let Ok(l) = tokio::net::TcpListener::bind(listen).await {
            return l;
        }
    }
    unreachable!()
}

/// Whether `<data>/serve.sock` is listening (set once at startup).
static SERVE_SOCKET: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// The socket `tailscale serve` proxies to. Mode 0600: tailscaled (root) can connect,
/// other local users can't, and job VMs (QEMU NAT) can't reach a unix socket at all.
/// Bound in a private directory and then moved into place, so it is never reachable
/// with looser permissions; a stale socket from a previous run is replaced.
fn bind_serve_socket(path: &std::path::Path) -> anyhow::Result<tokio::net::UnixListener> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let tmp = path.with_extension("d");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::DirBuilder::new().mode(0o700).create(&tmp)?;
    let inner = tmp.join("s");
    let bound = (|| {
        let l = tokio::net::UnixListener::bind(&inner)?;
        std::fs::set_permissions(&inner, std::fs::Permissions::from_mode(0o600))?;
        std::fs::rename(&inner, path)?;
        anyhow::Ok(l)
    })();
    let _ = std::fs::remove_dir_all(&tmp);
    bound
}

/// How a connection reached kiln: the TCP listener, or the unix socket `tailscale serve`
/// (tailscaled, as root) connects to. `root` is the peer's SO_PEERCRED uid being 0: kiln's
/// own uid can also connect (the socket is 0600, owned by kiln), and so can a job VM's
/// QEMU when the kernel has no Landlock socket scoping, so only root's headers are trusted.
#[derive(Clone, Copy)]
enum Via {
    Tcp(SocketAddr),
    Serve { root: bool },
}
impl axum::extract::connect_info::Connected<axum::serve::IncomingStream<'_, tokio::net::TcpListener>> for Via {
    fn connect_info(s: axum::serve::IncomingStream<'_, tokio::net::TcpListener>) -> Self {
        Via::Tcp(*s.remote_addr())
    }
}
impl axum::extract::connect_info::Connected<axum::serve::IncomingStream<'_, tokio::net::UnixListener>> for Via {
    fn connect_info(s: axum::serve::IncomingStream<'_, tokio::net::UnixListener>) -> Self {
        Via::Serve { root: s.io().peer_cred().is_ok_and(|c| c.uid() == 0) }
    }
}

/// Who a request says it is, before the Tailscale lookups in `admit`.
#[derive(Debug, PartialEq)]
enum Claim {
    /// From the box itself, or a serve request from no tailnet address: the API needs the key.
    Local,
    /// A tailnet address (TCP, or a serve request without a login: a tagged node): `tailscale whois`.
    Peer(IpAddr),
    /// Through `tailscale serve`: the login tailscaled vouches for, and the address it saw.
    /// Cross-checked with `tailscale whois` of that address.
    Login(String, IpAddr),
    /// Refused outright.
    Outside(&'static str),
}

/// `login`, `fwd_for` and `funnel` are the `Tailscale-User-Login`, `X-Forwarded-For` and
/// `Tailscale-Funnel-Request` headers. They mean something only on the serve socket, where
/// tailscaled has replaced whatever the client sent; on TCP anyone can set them.
fn claim(via: Via, login: Option<&str>, fwd_for: Option<&str>, funnel: bool) -> Claim {
    match via {
        Via::Tcp(peer) => {
            let ip = peer.ip().to_canonical();
            if ip.is_loopback() {
                Claim::Local
            } else if is_tailnet(ip) {
                Claim::Peer(ip)
            } else {
                // LAN and internet sources are refused whatever Tailscale's state:
                // over plain HTTP they could otherwise be asked for the dashboard key.
                Claim::Outside("kiln only answers on the tailnet")
            }
        }
        // Not tailscaled: the identity headers are whatever the caller wrote. The key decides.
        Via::Serve { root: false } => Claim::Local,
        Via::Serve { .. } if funnel => Claim::Outside("kiln does not answer through Tailscale Funnel"),
        // No login: a tagged node (or this machine), identified like a TCP peer. No tailnet source: local.
        Via::Serve { .. } => {
            match (login.filter(|l| !l.is_empty()), fwd_for.and_then(|f| f.parse::<IpAddr>().ok()).map(|ip| ip.to_canonical())) {
                (Some(l), Some(ip)) if is_tailnet(ip) => Claim::Login(l.to_string(), ip),
                (None, Some(ip)) if is_tailnet(ip) => Claim::Peer(ip),
                _ => Claim::Local,
            }
        }
    }
}

fn is_tailnet(ip: IpAddr) -> bool {
    match ip {
        // 100.64.0.0/10 (CGNAT range Tailscale assigns from)
        IpAddr::V4(v4) => v4.octets()[0] == 100 && (v4.octets()[1] & 0xc0) == 64,
        // fd7a:115c:a1e0::/48
        IpAddr::V6(v6) => v6.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    }
}

/// (login, node StableID) of the tailnet node behind `ip`.
type Who = (String, String);
static WHOIS: LazyLock<Mutex<HashMap<IpAddr, (Who, u64)>>> = LazyLock::new(Mutex::default);

async fn whois(ip: IpAddr) -> Option<Who> {
    if let Some((who, at)) = WHOIS.lock().unwrap().get(&ip)
        && now() - at < 300
    {
        return Some(who.clone());
    }
    let out = tailscale(&["whois", "--json", &ip.to_string()]).await.inspect_err(|e| tracing::warn!("tailscale whois {ip}: {e:#}")).ok()?;
    let v: Value = serde_json::from_slice(&out.stdout).ok()?;
    let who = (v["UserProfile"]["LoginName"].as_str()?.to_string(), v["Node"]["StableID"].as_str()?.to_string());
    WHOIS.lock().unwrap().insert(ip, (who.clone(), now()));
    Some(who)
}

/// This machine's own tailnet IPs and the login that owns it, from
/// `tailscale status`. Refreshed every 5 minutes, or sooner for an unknown address.
#[derive(Clone, Default)]
struct SelfInfo {
    ips: Vec<IpAddr>,
    node: Option<String>,
    owner: Option<String>,
    /// Last successful read.
    at: u64,
    /// Last attempt: `tailscale status` runs at most every 10 s.
    tried: u64,
}
static SELF: LazyLock<Mutex<SelfInfo>> = LazyLock::new(Mutex::default);

fn refresh_due(info: &SelfInfo, now: u64, max_age: u64) -> bool {
    now.saturating_sub(info.tried) >= 10 && now.saturating_sub(info.at) >= max_age
}

/// `max_age`: 300 normally; 10 when a request comes from an address not in the cached
/// list, which may be this box's own after its addresses changed.
async fn self_info(max_age: u64) -> SelfInfo {
    let cached = {
        let mut s = SELF.lock().unwrap();
        if !refresh_due(&s, now(), max_age) {
            return s.clone();
        }
        s.tried = now();
        s.clone()
    };
    let Ok(out) =
        tailscale(&["status", "--json"]).await.inspect_err(|e| tracing::warn!("tailscale status: {e:#}; keeping the last known addresses"))
    else {
        return cached;
    };
    let v: Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
    let ips = v["Self"]["TailscaleIPs"].as_array().into_iter().flatten().filter_map(|ip| ip.as_str()?.parse().ok()).collect();
    let uid = v["Self"]["UserID"].to_string();
    let owner = v["User"][uid.as_str()]["LoginName"].as_str().map(String::from);
    let node = v["Self"]["ID"].as_str().map(String::from);
    let info = SelfInfo { ips, node, owner, at: now(), tried: now() };
    *SELF.lock().unwrap() = info.clone();
    info
}

/// Secret for requests that originate on this machine (see `guard`).
/// Generated once, stored next to the config, mode 0600.
static KEY: std::sync::OnceLock<String> = std::sync::OnceLock::new();

pub fn load_key(data: &std::path::Path) -> anyhow::Result<()> {
    let _ = KEY.set(read_key(&data.join("dashboard.key"))?);
    Ok(())
}

fn read_key(path: &std::path::Path) -> anyhow::Result<String> {
    Ok(match std::fs::read_to_string(path) {
        Ok(k) if k.trim().len() >= 32 => k.trim().to_string(),
        // Missing or truncated: make a new one. Any other read error (EACCES, EIO) must not rotate the owner's key.
        Ok(_) => new_key(path)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => new_key(path)?,
        Err(e) => return Err(anyhow::Error::new(e).context(format!("reading {}: refusing to replace the dashboard key", path.display()))),
    })
}

fn new_key(path: &std::path::Path) -> anyhow::Result<String> {
    use std::io::Read;
    let mut raw = [0u8; 24];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut raw)?;
    let k: String = raw.iter().map(|b| format!("{b:02x}")).collect();
    crate::app_auth::write_private(path, k.as_bytes())?;
    Ok(k)
}

fn key_ok(given: Option<&str>) -> bool {
    let (Some(given), Some(key)) = (given, KEY.get()) else { return false };
    // Constant-time compare.
    given.len() == key.len() && given.bytes().zip(key.bytes()).fold(0, |acc, (a, b)| acc | (a ^ b)) == 0
}

/// Reject DNS-rebinding: a page on evil.example resolving to our IP would
/// otherwise be same-origin with us and could add our headers.
fn host_ok(host: Option<&str>) -> bool {
    let Some(host) = host else { return false };
    let name = match host.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => host.rsplit_once(':').map_or(host, |(h, p)| if p.parse::<u16>().is_ok() { h } else { host }),
    };
    name.parse::<IpAddr>().is_ok()
        || name == "localhost"
        || name.ends_with(".ts.net")
        // MagicDNS short name, e.g. http://mybox:7878
        || (!name.is_empty() && !name.contains('.'))
}

/// Who may talk to kiln:
/// - Tailnet peers whose login is in `allowed_users` (default: the owner of
///   this machine, so shared-in nodes are out). Over TCP the login comes from
///   `tailscale whois`; through `tailscale serve` (the unix socket) from the
///   `Tailscale-User-Login` header tailscaled sets.
/// - Requests from this machine itself only with the dashboard key. Job VMs
///   reach the host through QEMU's NAT and arrive as loopback or as this
///   host's own tailnet IP, so a local source address proves nothing.
async fn guard(State(app): S, ConnectInfo(via): ConnectInfo<Via>, req: Request, next: Next) -> Response {
    let api = req.uri().path().starts_with("/api/");
    let mut r = admit(app, via, req, next).await;
    let h = r.headers_mut();
    h.insert("x-frame-options", HeaderValue::from_static("DENY"));
    h.insert(header::CONTENT_SECURITY_POLICY, CSP.clone());
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    // The GitHub proxy passes GitHub's content types through: never let a browser guess.
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert("cross-origin-opener-policy", HeaderValue::from_static("same-origin"));
    h.insert("cross-origin-resource-policy", HeaderValue::from_static("same-origin"));
    h.insert("permissions-policy", HeaderValue::from_static("camera=(), microphone=(), geolocation=(), usb=(), payment=()"));
    // The page is embedded in the binary: no-cache so a redeploy shows up on reload.
    // Icons set their own (longer) Cache-Control; the API is always no-store.
    if api || !h.contains_key(header::CACHE_CONTROL) {
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static(if api { "no-store" } else { "no-cache" }));
    }
    r
}

/* ---------- installable app (PWA): manifest, service worker, icons ---------- */

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The dashboard, stamped with the version that serves it: a page the service worker kept
/// from an older kiln sees the server's version differ and reloads (see doPoll).
static PAGE: LazyLock<String> =
    LazyLock::new(|| include_str!("dashboard.html").replace("{{KILN_VERSION}}", VERSION).replace("{{KILN_BUILD}}", &BUILD));

/// Identifies this exact build: the version plus a hash of the embedded dashboard and worker.
/// A same-version rebuild with a changed page gets a new id, so open tabs reload (see doPoll).
static BUILD: LazyLock<String> = LazyLock::new(|| build_id(include_str!("dashboard.html"), include_str!("../assets/sw.js")));

fn build_id(page: &str, sw: &str) -> String {
    let mut c = ring::digest::Context::new(&ring::digest::SHA256);
    for part in [VERSION, page, sw] {
        c.update(part.as_bytes());
        c.update(&[0]);
    }
    c.finish().as_ref()[..6].iter().map(|b| format!("{b:02x}")).collect()
}

/// Content-Security-Policy for every response. Scripts run only if they are the page's own
/// inline blocks (by hash, computed from the embedded page), so an injected `<script>` or
/// handler never runs even if some string escaped `esc()`. Forms post only to GitHub (the
/// App manifest flow); nothing else leaves the origin.
static CSP: LazyLock<HeaderValue> = LazyLock::new(|| HeaderValue::from_str(&csp(&PAGE)).expect("CSP is a valid header value"));

fn csp(page: &str) -> String {
    use base64::Engine;
    let hashes: Vec<String> = page
        .split("<script>")
        .skip(1)
        .filter_map(|s| s.split_once("</script>"))
        .map(|(js, _)| {
            let d = ring::digest::digest(&ring::digest::SHA256, js.as_bytes());
            format!("'sha256-{}'", base64::engine::general_purpose::STANDARD.encode(d.as_ref()))
        })
        .collect();
    format!(
        "default-src 'none'; script-src {}; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; \
         manifest-src 'self'; worker-src 'self'; form-action https://github.com; base-uri 'none'; frame-ancestors 'none'",
        hashes.join(" ")
    )
}

/// Dashboard dark background; the installed window's title bar and splash.
const THEME: &str = "#0A0A0A";

fn manifest_json(version: &str) -> Value {
    let icon = |file: &str, size: &str, purpose: &str| json!({ "src": format!("/icons/{file}?v={version}"), "sizes": size, "type": "image/png", "purpose": purpose });
    let shortcut = |name: &str, url: &str| json!({ "name": name, "url": url });
    json!({
        "id": "/",
        "name": "kiln",
        "short_name": "kiln",
        "description": "One fresh VM per GitHub Actions job, on your own box.",
        "start_url": "/#/overview",
        "scope": "/",
        "display": "standalone",
        "background_color": THEME,
        "theme_color": THEME,
        "categories": ["developer"],
        "icons": [
            { "src": format!("/icon.svg?v={version}"), "sizes": "any", "type": "image/svg+xml", "purpose": "any" },
            icon("icon-192.png", "192x192", "any"),
            icon("icon-512.png", "512x512", "any"),
            icon("icon-maskable-512.png", "512x512", "maskable"),
        ],
        "shortcuts": [shortcut("Jobs", "/#/jobs"), shortcut("Repos", "/#/repos"), shortcut("Settings", "/#/settings/capacity")],
    })
}

async fn manifest() -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "application/manifest+json")], manifest_json(VERSION).to_string())
}

/// The worker's cache name carries the version, so a new release installs a new worker.
fn sw_source(version: &str) -> String {
    include_str!("../assets/sw.js").replace("__KILN_VERSION__", version)
}

async fn sw() -> impl IntoResponse {
    let h = [
        (header::CONTENT_TYPE, "application/javascript; charset=utf-8"),
        (header::CACHE_CONTROL, "no-cache"),
        (header::HeaderName::from_static("service-worker-allowed"), "/"),
    ];
    (h, sw_source(&format!("{VERSION}-{}", *BUILD)))
}

fn icon_file(name: &str) -> Response {
    let (ty, body): (&str, &'static [u8]) = match name {
        "icon.svg" => ("image/svg+xml", include_bytes!("../assets/icon.svg")),
        "icon-192.png" => ("image/png", include_bytes!("../assets/icon-192.png")),
        "icon-512.png" => ("image/png", include_bytes!("../assets/icon-512.png")),
        "icon-maskable-512.png" => ("image/png", include_bytes!("../assets/icon-maskable-512.png")),
        "apple-touch-icon.png" => ("image/png", include_bytes!("../assets/apple-touch-icon.png")),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    // The manifest links them with ?v=<version>; a week is plenty for the unversioned favicon links.
    ([(header::CONTENT_TYPE, ty), (header::CACHE_CONTROL, "public, max-age=604800")], body).into_response()
}

/// The pre-recorded burning-card sprite sheets (scripts/burn/record.py): `<scheme>-<variant>[b|s].webp` (b: second half of the edge frames).
fn burn_file(name: &str) -> Response {
    macro_rules! sheets {
        ($($n:literal),*) => { match name { $(concat!($n, ".webp") => include_bytes!(concat!("../assets/burn-", $n, ".webp")).as_slice(),)* _ => return StatusCode::NOT_FOUND.into_response() } };
    }
    let body: &'static [u8] = sheets!(
        "dark-0", "dark-0b", "dark-0s", "dark-1", "dark-1b", "dark-1s", "light-0", "light-0b", "light-0s", "light-1", "light-1b",
        "light-1s"
    );
    // The dashboard links them with ?v=<version>, so they can be cached for good.
    ([(header::CONTENT_TYPE, "image/webp"), (header::CACHE_CONTROL, "public, max-age=31536000, immutable")], body).into_response()
}

/// Tailscale reports tagged nodes as this pseudo-login; it names no person.
const TAGGED: &str = "tagged-devices";

/// `allowed` is the configured list; empty falls back to the box's owner,
/// unless that owner is the tagged pseudo-user. A tagged peer gets in only
/// when listed explicitly.
fn peer_allowed(allowed: &[String], owner: Option<String>, login: &str) -> bool {
    let mut allowed = allowed.to_vec();
    if allowed.is_empty() {
        allowed.extend(owner.filter(|o| o != TAGGED));
    }
    allowed.iter().any(|a| a.eq_ignore_ascii_case(login))
}

/// None: local, needs the key. Some(login): a tailnet user (None if unknown: refused).
/// `who` is `tailscale whois` of the claim's address.
fn identify(claim: Claim, me: &SelfInfo, who: Option<Who>) -> Option<Option<String>> {
    // Fail closed: if we can't tell our own addresses or node apart from a
    // peer (tailscale down, CLI error), treat the request as local. tailscaled
    // names this box's owner for traffic from the box itself (a job VM
    // through QEMU's NAT, too), so a login from our own IP or node is local.
    let ours = |ip: &IpAddr| {
        me.ips.is_empty()
            || me.node.is_none()
            || me.ips.contains(ip)
            || who.as_ref().is_some_and(|(_, node)| Some(node) == me.node.as_ref())
    };
    match claim {
        Claim::Outside(_) | Claim::Local => None,
        Claim::Peer(ip) | Claim::Login(_, ip) if ours(&ip) => None,
        Claim::Peer(_) => Some(who.map(|(l, _)| l)),
        // tailscaled's header and whois must name the same user.
        Claim::Login(login, _) => Some(who.filter(|(l, _)| *l == login).map(|(l, _)| l)),
    }
}

/// What `tailscale serve` does with kiln's socket.
#[derive(Clone, Debug, PartialEq)]
enum ServeUse {
    /// No handler targets it.
    Unused,
    /// Only tailscaled's HTTPS reverse proxy, tailnet-only: its identity headers can be trusted.
    Proxied,
    /// Something lets a client write its own headers (raw TCP forward, Funnel), or the
    /// config could not be read: never trusted.
    Unsafe(String),
}

/// Judge `tailscale serve status --json` for `sock`. Shape (ipn.ServeConfig):
/// `{"TCP": {"<port>": {"HTTPS": true} | {"TCPForward": "<target>", "TerminateTLS": "<host>"}},
///   "Web": {"<host>:<port>": {"Handlers": {"<path>": {"Proxy": "<target>"}}}},
///   "AllowFunnel": {"<host>:<port>": true}, "Services": {"<svc>": {..}}, "Foreground": {"<id>": {..}}}`.
fn serve_use(status: &Value, sock: &std::path::Path) -> ServeUse {
    serve_use_in(status, status, sock)
}

/// Whether a serve target ("unix:/p", "unix:///p" or a bare path; symlinks resolved when they exist) is `sock`.
fn proxies_to(v: &Value, sock: &std::path::Path) -> bool {
    let canon = |p: &std::path::Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    v.as_str().is_some_and(|t| {
        let p = t.strip_prefix("unix:").unwrap_or(t);
        canon(std::path::Path::new(&format!("/{}", p.trim_start_matches('/')))) == canon(sock)
    })
}

/// The https base URL the dashboard is served at: the `Web` entry ("<host>:<port>") whose handler proxies
/// to `sock`, when the whole config is judged [`ServeUse::Proxied`]. Port 443 is left out.
fn serve_url(status: &Value, sock: &std::path::Path) -> Option<String> {
    if serve_use(status, sock) != ServeUse::Proxied {
        return None;
    }
    let (hp, _) = status["Web"]
        .as_object()?
        .iter()
        .find(|(_, w)| w["Handlers"].as_object().is_some_and(|h| h.values().any(|h| proxies_to(&h["Proxy"], sock))))?;
    Some(format!("https://{}", hp.strip_suffix(":443").unwrap_or(hp)))
}

/// The dashboard's served base URL as of the last `tailscale serve status` we read; None when unknown,
/// not served, or served unsafely. The notification sender reads this: it never runs tailscale itself.
static SERVE_URL: Mutex<Option<String>> = Mutex::new(None);

pub fn dashboard_url() -> Option<String> {
    SERVE_URL.lock().unwrap().clone()
}

fn serve_use_in(cfg: &Value, root: &Value, sock: &std::path::Path) -> ServeUse {
    let to_us = |v: &Value| proxies_to(v, sock);
    let entries = |v: &Value| v.as_object().into_iter().flatten().map(|(k, v)| (k.clone(), v.clone())).collect::<Vec<_>>();
    let mut found = ServeUse::Unused;
    for (port, h) in entries(&cfg["TCP"]) {
        if to_us(&h["TCPForward"]) {
            return ServeUse::Unsafe(format!("TCP port {port} forwards raw connections to it"));
        }
    }
    for (hp, web) in entries(&cfg["Web"]) {
        for (_, h) in entries(&web["Handlers"]) {
            if !to_us(&h["Proxy"]) {
                continue;
            }
            if cfg["AllowFunnel"][&hp] == true || root["AllowFunnel"][&hp] == true {
                return ServeUse::Unsafe(format!("{hp} is open to the internet with Funnel"));
            }
            found = ServeUse::Proxied;
        }
    }
    for (_, c) in entries(&cfg["Services"]).into_iter().chain(entries(&cfg["Foreground"])) {
        match serve_use_in(&c, root, sock) {
            ServeUse::Unused => {}
            ServeUse::Proxied => found = ServeUse::Proxied,
            bad => return bad,
        }
    }
    found
}

/// `tailscale serve status`, judged; Err when it can't be read.
async fn serve_status(sock: &std::path::Path) -> Result<ServeUse, String> {
    *SERVE_URL.lock().unwrap() = None; // unreadable or unsafe: no link
    let o = tailscale(&["serve", "status", "--json"]).await.map_err(|e| format!("{e:#}"))?;
    if !o.status.success() {
        return Err(format!("`tailscale serve status` failed: {}", String::from_utf8_lossy(&o.stderr).trim()));
    }
    let v = serde_json::from_slice::<Value>(&o.stdout).map_err(|e| format!("unreadable `tailscale serve status --json`: {e}"))?;
    *SERVE_URL.lock().unwrap() = serve_url(&v, sock);
    Ok(serve_use(&v, sock))
}

/// The verdict on the serve config and when it was read; cleared when kiln changes it.
static SERVE_CHECK: Mutex<Option<(ServeUse, u64)>> = Mutex::new(None);

/// Cached `serve_status`: 60 s, or 10 s while unused (a socket request then means serve was
/// just set up). Unreadable counts as unsafe.
async fn serve_check(sock: &std::path::Path) -> ServeUse {
    let prev = SERVE_CHECK.lock().unwrap().clone();
    if let Some((v, at)) = &prev
        && now().saturating_sub(*at) < if *v == ServeUse::Unused { 10 } else { 60 }
    {
        return v.clone();
    }
    let (v, at) = match serve_status(sock).await {
        Ok(v) => (v, now()),
        // Unreadable counts as unsafe, but at boot it only means tailscaled is not ready: look again in 5 s, not 60.
        Err(why) => {
            if prev.as_ref().map(|p| &p.0) != Some(&ServeUse::Unsafe(why.clone())) {
                tracing::info!(
                    "tailscale serve status is not readable ({why}): requests through the serve socket need the dashboard key until it is"
                );
            }
            (ServeUse::Unsafe(why), now().saturating_sub(55))
        }
    };
    if let ServeUse::Unsafe(why) = &v
        && at == now()
        && prev.as_ref().map(|p| &p.0) != Some(&v)
    {
        tracing::warn!("tailscale serve config exposes kiln's socket unsafely ({why}): requests through it need the dashboard key");
    }
    *SERVE_CHECK.lock().unwrap() = Some((v.clone(), at));
    v
}

/// Doctor's (ok, detail, soft). `soft` is true only for an unreadable config, which at boot can mean tailscaled is
/// not up yet; an unsafe one is never soft. Admission fails closed on the same failure.
pub async fn serve_doctor(data: &std::path::Path) -> (bool, String, bool) {
    match serve_status(&data.join("serve.sock")).await {
        Err(why) => (false, format!("could not read the tailscale serve config: {why}"), true),
        Ok(ServeUse::Unsafe(why)) => {
            (false, format!("tailscale serve config exposes kiln's socket unsafely: {why}; never TCP-forward or funnel serve.sock"), false)
        }
        // Identity headers are trusted only from a root peer (see `Via`).
        Ok(ServeUse::Proxied) if !tailscaled_is_root() => (
            false,
            "tailscaled is not running as root, so kiln ignores its identity headers and HTTPS needs the dashboard key".into(),
            false,
        ),
        Ok(ServeUse::Proxied) => (true, "HTTPS proxies to kiln's socket; tailnet identities trusted".into(), false),
        Ok(ServeUse::Unused) => (true, "kiln's socket is not served".into(), false),
    }
}

/// Whether a process named tailscaled runs as root (true when none is found: the tailscale check covers that).
fn tailscaled_is_root() -> bool {
    use std::os::unix::fs::MetadataExt;
    let mut found = false;
    for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        if std::fs::read_to_string(e.path().join("comm")).is_ok_and(|c| c.trim() == "tailscaled") {
            found = true;
            if e.metadata().is_ok_and(|m| m.uid() == 0) {
                return true;
            }
        }
    }
    !found
}

/// Admission, then the handler. Admitted API writes go to the audit log; refused ones only to
/// kiln's log (see `audited`).
async fn admit(app: Arc<App>, via: Via, req: Request, next: Next) -> Response {
    let (method, path) = (req.method().clone(), req.uri().path().to_string());
    let (admitted, who) = admission(&app, via, req).await;
    let admitted_ok = admitted.is_ok();
    let resp = match admitted {
        Ok(mut req) => {
            req.extensions_mut().insert(crate::notify::Actor(who.actor.clone()));
            next.run(req).await
        }
        Err(denied) => denied,
    };
    if audited(&method, &path, admitted_ok) {
        let mut e = json!({ "actor": who.actor.clone(), "from": who.from, "method": method.as_str(), "path": path, "status": resp.status().as_u16() });
        if let Some(n) = resp.extensions().get::<crate::audit::Note>() {
            e["note"] = n.0.clone().into();
        }
        crate::audit::record(&app.data, e);
        if resp.status().is_success() {
            let note = resp.extensions().get::<crate::audit::Note>().map(|n| n.0.clone());
            crate::notify::security(&app, &who.actor, &path, note.as_deref());
        }
    } else if audited(&method, &path, true) {
        tracing::info!(target: "audit", "audit: refused {method} {path} from {} ({}): {}", who.from, who.actor, resp.status());
    }
    resp
}

/// Does this request go to audit.log? API writes that passed admission. Refusals do not: a
/// job VM can send them in a loop, and must not roll the real entries out of the file.
fn audited(method: &Method, path: &str, admitted: bool) -> bool {
    admitted && path.starts_with("/api/") && method != Method::GET
}

/// Who made a request, as far as admission got: for the audit log.
struct Requester {
    /// Tailnet login, "local" (loopback or the box itself, with the key), or for refusals
    /// "local, without the key" or "unknown".
    actor: String,
    /// Source address, or "tailscale serve" until the request names a tailnet address.
    from: String,
}

/// Ok: the request may proceed. Err: the refusal to send. And who asked, either way.
async fn admission(app: &App, via: Via, mut req: Request) -> (Result<Request, Response>, Requester) {
    let from = match via {
        Via::Tcp(peer) => peer.ip().to_canonical().to_string(),
        Via::Serve { .. } => "tailscale serve".into(),
    };
    let mut who = Requester { actor: "unknown".into(), from };
    let deny = |code: StatusCode, msg: &str, who: Requester| (Err((code, msg.to_string()).into_response()), who);
    // tailscaled sends `Host: localhost` to a unix socket and the name the browser
    // used in X-Forwarded-Host; put that back so the Host check and handlers see it.
    if matches!(via, Via::Serve { .. })
        && let Some(fh) = req.headers().get("x-forwarded-host").cloned()
    {
        req.headers_mut().insert(header::HOST, fh);
    }
    // Owned copies: `req` (its body) is not Sync, so no borrows across awaits.
    let (host, csrf, key, claim) = {
        let h = |k: &str| req.headers().get(k).and_then(|v| v.to_str().ok()).map(String::from);
        let funnel = req.headers().contains_key("tailscale-funnel-request");
        (h("host"), h("x-kiln"), h("x-kiln-key"), claim(via, h("tailscale-user-login").as_deref(), h("x-forwarded-for").as_deref(), funnel))
    };
    let api = req.uri().path().starts_with("/api/");
    let get = req.method() == Method::GET;
    if !host_ok(host.as_deref()) {
        return deny(StatusCode::FORBIDDEN, "unexpected Host header", who);
    }
    // Browsers can't add custom headers cross-origin without a CORS preflight
    // we never grant, so this blocks drive-by POSTs from other sites.
    if api && !get && csrf.is_none() {
        return deny(StatusCode::FORBIDDEN, "missing x-kiln header", who);
    }
    if let Claim::Outside(msg) = claim {
        return deny(StatusCode::FORBIDDEN, msg, who);
    }
    // The identity headers mean something only if tailscaled's web proxy is all that reaches the socket.
    let claim = if matches!(via, Via::Serve { .. }) && serve_check(&app.data.join("serve.sock")).await != ServeUse::Proxied {
        Claim::Local
    } else {
        claim
    };
    let ip = match claim {
        Claim::Peer(ip) | Claim::Login(_, ip) => Some(ip),
        _ => None,
    };
    if let Some(ip) = ip {
        who.from = ip.to_string();
    }
    let mut me = self_info(300).await;
    if let Some(ip) = ip
        && !me.ips.contains(&ip)
    {
        me = self_info(10).await;
    }
    let whois = match ip {
        Some(ip) => whois(ip).await,
        None => None,
    };
    let user = identify(claim, &me, whois);
    who.actor = match &user {
        None => "local".into(),
        Some(login) => login.clone().unwrap_or_else(|| "unknown".into()),
    };
    match user {
        None if api && !key_ok(key.as_deref()) => {
            who.actor = "local, without the key".into();
            deny(
                StatusCode::UNAUTHORIZED,
                "dashboard key required: send it as the x-kiln-key header (the key is in <data dir>/dashboard.key on the kiln host)",
                who,
            )
        }
        Some(login) if !login.as_deref().is_some_and(|l| peer_allowed(&app.cfg().allowed_users, me.owner.clone(), l)) => {
            deny(StatusCode::FORBIDDEN, "your tailnet identity is not allowed (allowed_users)", who)
        }
        _ => (Ok(req), who),
    }
}

async fn host_stats(app: &App) -> Value {
    json!({
        "load": platform::load_avg(),
        "cpus": std::thread::available_parallelism().map(|n| n.get()).unwrap_or(0),
        "mem_total_mb": platform::mem_total_mb(),
        "mem_avail_mb": platform::mem_avail_mb(),
        "disk_free_gb": vm::disk_free_gb(&app.data).await,
        // A few, so a poll that lands between samples still gets every one.
        "samples": crate::host::recent(3),
    })
}

#[derive(Deserialize)]
struct AnalyticsQuery {
    /// 1, 7 or 30 (anything else reads as 30).
    #[serde(default)]
    days: u64,
    repo: Option<String>,
    cpus: Option<u32>,
}

/// Finished jobs of the last `days` from the 90-day history (jobs.jsonl), for Settings › Analytics.
/// The dashboard aggregates the rows with the helpers it already has. `repos` and `sizes` list
/// everything the history knows, so the menus don't shrink with the filter; `first` is when it begins.
async fn analytics(State(app): S, Query(q): Query<AnalyticsQuery>) -> Json<Value> {
    let days = if matches!(q.days, 1 | 7) { q.days } else { 30 };
    let all = crate::history::read(&app.data, 0);
    // A day of slack: the dashboard's buckets start at local midnight.
    let since = now().saturating_sub((days + 1) * 86400);
    let repos: std::collections::BTreeSet<_> = all.iter().map(|r| &r.repo).collect();
    let sizes: std::collections::BTreeSet<_> = all.iter().map(|r| r.cpus).collect();
    let first = all.iter().map(|r| r.busy_since).min();
    let rows: Vec<_> = all
        .iter()
        .filter(|r| r.end() >= since && q.repo.as_ref().is_none_or(|x| *x == r.repo) && q.cpus.is_none_or(|c| c == r.cpus))
        .collect();
    Json(json!({ "first": first, "repos": repos, "sizes": sizes, "rows": rows }))
}

async fn state(State(app): S) -> R<Json<Value>> {
    let vms: Vec<_> = app.vms.lock().unwrap().iter().rev().take(100).cloned().collect();
    let mut poll = serde_json::to_value(&*app.poll.lock().unwrap())?;
    poll["backoff"] = app
        .backoff
        .lock()
        .unwrap()
        .iter()
        .map(|(r, &(fails, retry_at))| (r.clone(), json!({ "fails": fails, "retry_at": retry_at })))
        .collect::<serde_json::Map<_, _>>()
        .into();
    let rate = |(remaining, limit, reset): (u64, u64, u64)| json!({ "remaining": remaining, "limit": limit, "reset": reset });
    // App mode: the most constrained installation, plus each one's.
    poll["rate"] = app.gh.rate().map(rate).into();
    if app.gh.app().is_some() {
        poll["rates"] = app.gh.rates().into_iter().map(|(i, r)| (i.to_string(), rate(r))).collect::<serde_json::Map<_, _>>().into();
    }
    poll["paused_until"] = json!(app.gh.paused_until());
    // Walks the Actions cache store when its minute-old answer is stale: off the async runtime.
    let gha_caches = {
        let a = app.clone();
        tokio::task::spawn_blocking(move || vm::gha_stats(&a)).await.unwrap_or_default()
    };
    Ok(Json(json!({
        "config": app.cfg(),
        // `runs-on` label for the default size: `label`, or `<label>-arm64` on an arm64 host.
        "job_label": app.cfg().job_label(),
        // What this kiln runs on, so the dashboard can hide what the host refuses (filtered egress and the Docker mirror on macOS).
        "platform": { "os": std::env::consts::OS, "arch": std::env::consts::ARCH },
        "token_set": app.gh.has_token(),
        "app": app_json(&app),
        "token_source": app.gh.source(),
        "token_expires": *app.gh.expires.lock().unwrap(),
        "token_saved": std::fs::metadata(app.data.join("token")).ok().filter(|_| app.gh.source() == "file").and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()),
        "poll": poll,
        "vms": vms,
        "notify": crate::notify::state_json(&app),
        // 32 days covers the current month in any timezone.
        "usage": vm::usage_since(&app.data, now() / 86400 - 32),
        // Other forges: [day, forge id, jobs, minutes]. Counted, never priced.
        "usage_other": vm::usage_other_since(&app.data, now() / 86400 - 32),
        "image": vm::image_info(&app.data, app.gh.latest_cached(), &app.cfg()),
        "image_ready": vm::image_ready(&app.data),
        "baking": app.baking.load(std::sync::atomic::Ordering::Relaxed),
        "host": host_stats(&app).await,
        "version": env!("CARGO_PKG_VERSION"),
        "build": *BUILD,
        "mirror": mirror::status_json(&app).await,
        "caches": vm::cache_stats(&app.data, &app.all_repos()),
        "gha_caches": gha_caches,
        "update": update::compact(&app),
        "restart": update::restart_json(&app, running_listen().as_deref()),
        "serve_socket": SERVE_SOCKET.get() == Some(&true),
        "listen_fallback": LISTEN_FALLBACK.lock().unwrap().clone(),
    })))
}

/// The `app` object of /api/state (null in token mode).
fn app_json(app: &App) -> Value {
    let Some(a) = app.gh.app() else { return Value::Null };
    json!({
        "id": a.id,
        "slug": a.slug,
        "html_url": a.html_url,
        "owner": *a.owner.read().unwrap(),
        "accounts": app.cfg().app_accounts,
        "repos": a.names.read().unwrap().clone(),
        "discovered_at": a.discovered_at.load(std::sync::atomic::Ordering::Relaxed),
        "error": a.error.lock().unwrap().clone(),
        "notes": a.notes.lock().unwrap().clone(),
    })
}

async fn doctor(State(app): S) -> R<Json<Value>> {
    Ok(Json(json!({ "checks": vm::doctor(&app, false).await })))
}

async fn set_config(State(app): S, Json(c): Json<Config>) -> R<(Extension<crate::audit::Note>, Json<Value>)> {
    // Refused now rather than found out at the restart, which would leave kiln unreachable.
    if c.listen != app.cfg().listen
        && let Some(why) = listen_refusal(&c.listen)
    {
        bail_r(&why)?;
    }
    // Held to the save: a forge add, token save or removal cannot interleave with the checks below.
    let forge_guard = FORGE_EDIT.lock().unwrap_or_else(|e| e.into_inner());
    let (old_forges, new_forges) = (app.cfg().forges.unwrap_or_default(), c.forges.clone().unwrap_or_default());
    let bad = crate::forge::unknown_keys(&old_forges, &new_forges);
    if !bad.is_empty() {
        bail_r(&format!("unknown forge setting(s): {}", bad.join(", ")))?;
    }
    // Adds and removes go through /api/forges (an add forces a file token; a remove checks for running VMs): a re-added id
    // with a new address would otherwise keep reading its environment-variable token.
    if let Some(id) = crate::forge::added_or_removed(&old_forges, &new_forges) {
        bail_r(&format!("forge {id}: forges are added and removed under Forges, not in a config save"))?;
    }
    let moved = crate::forge::moved(&old_forges, &new_forges);
    if !moved.is_empty() {
        bail_r(&format!(
            "forge {}: its address, kind, token source and network cannot change, because its saved token would go to the new address; remove the forge and add it again",
            moved.join(", ")
        ))?;
    }
    let needed = update::restart_needed(running_listen().as_deref(), &c);
    let reprobe = vm::egress_reprobe(&app.cfg(), &c);
    let changed = crate::audit::config_changes(&serde_json::to_value(app.cfg())?, &serde_json::to_value(&c)?);
    // Only new or changed rules are checked: an unrelated save never fails on an old rule.
    // With notify.json unreadable the destination list is unknown, so ids are not checked.
    let unreadable = app.notify.load_error.lock().unwrap().is_some();
    let ids: Option<Vec<String>> = (!unreadable).then(|| app.notify.dests.lock().unwrap().iter().map(|d| d.id.clone()).collect());
    let other = new_forges
        .iter()
        .filter(|f| f.kind != crate::forge::Kind::GitHub)
        .flat_map(|f| f.repos.iter().map(|r| format!("{}:{r}", f.id.as_str())));
    let repos: Vec<String> = app.repos().into_iter().chain(c.repos.iter().cloned()).chain(other).collect();
    let errs = crate::notify::rule_errors(&app.cfg().notify_rules, &c.notify_rules, ids.as_deref(), &repos);
    if !errs.is_empty() {
        bail_r(&errs.join("; "))?;
    }
    c.validate()?;
    app.save_cfg(c)?;
    drop(forge_guard);
    if reprobe {
        // Probe now so the dashboard shows the result and the scheduler has it cached.
        let a = app.clone();
        tokio::spawn(async move {
            let _ = vm::egress_ready(&a, true).await;
        });
    }
    Ok((Extension(crate::audit::Note(changed)), Json(json!({ "restart_required": !needed.is_empty(), "restart_needed": needed }))))
}

#[derive(Deserialize)]
struct TokenBody {
    token: String,
}
/// Check the token against GitHub before saving it: it must authenticate, and
/// each configured repo's runners API is probed so a missing Administration
/// permission shows now (doctor checks the others).
async fn set_token(State(app): S, Json(b): Json<TokenBody>) -> R<Json<Value>> {
    let token = b.token.trim().to_string();
    let (status, scopes, user) = app.gh.probe(&token, "user").await?;
    if status != 200 {
        bail_r(&format!("GitHub rejected the token: {status} {}", user["message"].as_str().unwrap_or("")))?;
    }
    let mut repos = serde_json::Map::new();
    for r in app.repos() {
        let (st, _, body) = app.gh.probe(&token, &format!("repos/{r}/actions/runners?per_page=1")).await?;
        let msg = if st == 200 { "ok".to_string() } else { format!("{st} {}", body["message"].as_str().unwrap_or("")) };
        repos.insert(r, msg.into());
    }
    app.save_token(token)?;
    Ok(Json(json!({ "login": user["login"], "scopes": scopes, "repos": repos })))
}

#[derive(Deserialize)]
struct LogQuery {
    /// "bake", or a VM id
    src: String,
    /// "console" | "steps" (VMs only)
    #[serde(default)]
    file: String,
    #[serde(default)]
    from: u64,
}

/// Incremental log read: the client keeps `next` and asks again.
async fn log(State(app): S, Query(q): Query<LogQuery>) -> R<Json<Value>> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let path = if q.src == "bake" {
        app.data.join("images/bake.log")
    } else {
        vm::check_id(&q.src)?;
        let file = match q.file.as_str() {
            "steps" => "steps.log",
            _ => "console.log",
        };
        app.data.join("vms").join(&q.src).join(file)
    };
    let Ok(mut f) = tokio::fs::File::open(&path).await else {
        return Ok(Json(json!({ "data": "", "next": 0 })));
    };
    let len = f.metadata().await?.len();
    // A shorter file than our cursor means it was rewritten (new bake): restart.
    let from = if q.from > len { 0 } else { q.from };
    f.seek(std::io::SeekFrom::Start(from)).await?;
    let mut buf = vec![];
    f.take(512 * 1024).read_to_end(&mut buf).await?;
    let next = from + buf.len() as u64;
    Ok(Json(json!({ "data": String::from_utf8_lossy(&buf), "next": next, "size": len })))
}

async fn kill(State(app): S, Path(id): Path<String>) -> R<StatusCode> {
    let n = app.kills.lock().unwrap().get(&id).cloned().ok_or_else(|| anyhow!("no running VM {id}"))?;
    n.notify_one();
    Ok(StatusCode::NO_CONTENT)
}

/// Ends a hold early: the guest powers off and the VM finishes normally.
async fn release(State(app): S, Path(id): Path<String>) -> R<StatusCode> {
    vm::check_id(&id)?;
    if !vm::release_hold(&app, &id, None) {
        bail_r("that VM is not held")?;
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct RepoBody {
    repo: String,
}
async fn cache_clear(State(app): S, Json(b): Json<RepoBody>) -> R<(StatusCode, Extension<crate::audit::Note>)> {
    let (a, repo) = (app.clone(), b.repo.clone());
    tokio::task::spawn_blocking(move || vm::clear_cache(&a, &repo)).await.map_err(anyhow::Error::from)??;
    Ok((StatusCode::NO_CONTENT, Extension(crate::audit::Note(b.repo))))
}

/// {"o/n": {"pr_url", "at"}} of hello PRs this kiln opened; survives restarts.
fn hello_prs(data: &std::path::Path) -> serde_json::Map<String, Value> {
    std::fs::read(data.join("onboard.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

async fn onboard(State(app): S) -> Json<Value> {
    Json(json!({ "hello_prs": hello_prs(&app.data) }))
}

/// Opens a PR with a hello workflow in a configured repo (no proxy: needs write scopes).
async fn onboard_hello(State(app): S, Json(b): Json<RepoBody>) -> R<Json<Value>> {
    static SAVE: Mutex<()> = Mutex::new(());
    let cfg = app.cfg();
    if app.gh.app().is_some() {
        bail_r("the hello PR is off in GitHub App mode (the App cannot write code)")?;
    }
    let repo = cfg.repos.iter().find(|r| r.eq_ignore_ascii_case(&b.repo)).ok_or_else(|| anyhow!("not a configured repo"))?;
    let t = now();
    let (pr_url, branch) = app.gh.hello_pr(repo, &cfg.job_label(), t).await?;
    let _g = SAVE.lock().unwrap();
    let mut m = hello_prs(&app.data);
    m.insert(repo.clone(), json!({ "pr_url": pr_url, "at": t }));
    // Best effort: the PR exists either way.
    let _ = std::fs::write(app.data.join("onboard.json"), serde_json::to_vec(&m)?);
    Ok(Json(json!({ "pr_url": pr_url, "branch": branch })))
}

async fn bake(State(app): S) -> R<StatusCode> {
    use std::sync::atomic::Ordering::SeqCst;
    if app.baking.load(SeqCst) {
        return Err(anyhow!("already baking").into());
    }
    // vm::bake refuses too; checked here so the dashboard gets the reason.
    if let Some(why) = vm::bake_refused(app.draining.load(SeqCst), app.stopping.load(SeqCst)) {
        return Err(anyhow!("{why}").into());
    }
    tokio::spawn(async move {
        if let Err(e) = vm::bake(app).await {
            tracing::error!("bake failed: {e:#}");
        }
    });
    Ok(StatusCode::ACCEPTED)
}

async fn update_get(State(app): S) -> Json<Value> {
    Json(update::json(&app))
}

fn conflict(msg: &str) -> Response {
    (StatusCode::CONFLICT, msg.to_string()).into_response()
}

/// Check now; a failed check is reported in the returned status, not as an HTTP error.
async fn update_check(State(app): S) -> Response {
    if update::managed() {
        return conflict(update::MANAGED);
    }
    if !update::check(&app).await {
        return conflict(update::busy_msg(&app));
    }
    Json(update::json(&app)).into_response()
}

/// Download, verify, drain and restart into the latest release (progress in GET /api/update).
async fn update_apply(State(app): S) -> Response {
    if update::managed() {
        return conflict(update::MANAGED);
    }
    if !update::start(&app, true) {
        return conflict(update::busy_msg(&app));
    }
    (StatusCode::ACCEPTED, Json(update::json(&app))).into_response()
}

/// Stop a draining update and resume launching.
async fn update_cancel(State(app): S) -> Response {
    if !update::cancel(&app, false) {
        return conflict("only an update that is still draining can be cancelled");
    }
    Json(update::json(&app)).into_response()
}

#[derive(Deserialize)]
struct RestartQuery {
    #[serde(default)]
    now: bool,
}

/// Restart kiln in place (same binary): drain first, or with `?now=true` kill running jobs.
/// During a restart's drain, `?now=true` ends the wait. Progress in /api/state `restart`.
async fn restart(State(app): S, Query(q): Query<RestartQuery>) -> Response {
    let running = update::restart_waits_for(&app);
    if let Err(why) = update::restart(&app, q.now) {
        return conflict(&why);
    }
    let note = if q.now { format!("now: killed {running} running VMs") } else { format!("when idle: {running} running") };
    (StatusCode::ACCEPTED, Extension(crate::audit::Note(note))).into_response()
}

/// Stop a restart's drain and resume launching.
async fn restart_cancel(State(app): S) -> Response {
    if !update::cancel(&app, true) {
        return conflict("only a restart that is still draining can be cancelled");
    }
    StatusCode::NO_CONTENT.into_response()
}

/// Bound on a tailscale CLI call; `tailscale serve` gets `SERVE_LIMIT`.
const TS_LIMIT: Duration = Duration::from_secs(20);
const SERVE_LIMIT: Duration = Duration::from_secs(15);

/// What `ts_serve` says when the tailnet has HTTPS certificates off.
const NO_CERTS: &str = "This tailnet can't issue HTTPS certificates. Enable DNS › HTTPS Certificates in the Tailscale admin console (https://login.tailscale.com/admin/dns), then try again.";

/// The tailscale CLI, bounded by `TS_LIMIT`.
pub async fn tailscale(args: &[&str]) -> anyhow::Result<std::process::Output> {
    bounded(platform::tailscale(), args, TS_LIMIT).await
}

/// Run `prog` with stdin closed, in its own process group, for at most `limit`. On timeout,
/// or when the caller is dropped (the HTTP client went away), the whole group is SIGKILLed:
/// `tailscale serve --https` on a tailnet without certs prints an enable-HTTPS URL and waits
/// forever, and a forked helper that still holds stdout would keep `output()` waiting even
/// after the direct child is gone, which `kill_on_drop` alone does not reach.
pub async fn bounded(prog: &str, args: &[&str], limit: Duration) -> anyhow::Result<std::process::Output> {
    let child = Command::new(prog)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("running {prog}"))?;
    let mut group = KillGroup(child.id());
    let out = tokio::time::timeout(limit, child.wait_with_output()).await;
    match out {
        Ok(r) => {
            group.0 = None;
            Ok(r.with_context(|| format!("running {prog}"))?)
        }
        Err(_) => Err(anyhow!("`{prog} {}` did not finish within {} s, so kiln stopped it", args.join(" "), limit.as_secs())),
    }
}

/// SIGKILLs process group `.0` when dropped, unless disarmed with `None`.
struct KillGroup(Option<u32>);
impl Drop for KillGroup {
    fn drop(&mut self) {
        if let Some(pg) = self.0 {
            let bin = kill_bin(|p| std::path::Path::new(p).exists());
            let r = std::process::Command::new(bin)
                .args(["-KILL", "--", &format!("-{pg}")])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            match r {
                Ok(s) if s.success() => {}
                Ok(s) => tracing::warn!("`{bin} -KILL -{pg}` exited with {s}; its processes may linger"),
                Err(e) => tracing::warn!("could not run `{bin}` to stop process group {pg}: {e}"),
            }
        }
    }
}

/// The service PATH may lack `kill`, so try the absolute paths first.
fn kill_bin(exists: impl Fn(&str) -> bool) -> &'static str {
    ["/usr/bin/kill", "/bin/kill"].into_iter().find(|p| exists(p)).unwrap_or("kill")
}

/// `tailscale status --json` of a running node whose tailnet issues no HTTPS certificates:
/// `CertDomains` lists the names it may get certs for, and is null when DNS › HTTPS
/// Certificates is off.
pub fn no_certs(status: &Value) -> bool {
    status["BackendState"] == "Running" && status["CertDomains"].as_array().is_none_or(|a| a.is_empty())
}

async fn ts_status(State(app): S) -> R<Json<Value>> {
    let status = tailscale(&["status", "--json"]).await?;
    let serve = tailscale(&["serve", "status", "--json"]).await?;
    if serve.status.success() {
        *SERVE_URL.lock().unwrap() = serde_json::from_slice(&serve.stdout).ok().and_then(|v| serve_url(&v, &app.data.join("serve.sock")));
    }
    Ok(Json(json!({
        "status": serde_json::from_slice::<Value>(&status.stdout).unwrap_or(Value::Null),
        "serve": serde_json::from_slice::<Value>(&serve.stdout).unwrap_or(Value::Null),
    })))
}

async fn ts_netcheck() -> R<Json<Value>> {
    let out = tailscale(&["netcheck", "--format=json"]).await?;
    Ok(Json(serde_json::from_slice(&out.stdout).context("netcheck output")?))
}

#[derive(Deserialize)]
struct PingBody {
    peer: String,
}
async fn ts_ping(Json(b): Json<PingBody>) -> R<Json<Value>> {
    let ok_chars = b.peer.chars().all(|c| c.is_ascii_alphanumeric() || ".-:".contains(c));
    if b.peer.is_empty() || b.peer.starts_with('-') || !ok_chars {
        bail_r("bad peer name")?;
    }
    let out = tailscale(&["ping", "--c", "1", "--timeout", "3s", &b.peer]).await?;
    let text = String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
    Ok(Json(json!({ "ok": out.status.success(), "output": text.trim() })))
}

#[derive(Deserialize)]
struct ServeBody {
    on: bool,
}
/// Publishes the dashboard as https://<host>.<tailnet>.ts.net:8443 with a real
/// cert. 8443 so we never disturb whatever already lives on :443. It proxies to
/// the unix socket, where `admit` trusts tailscaled's identity headers.
async fn ts_serve(State(app): S, Json(b): Json<ServeBody>) -> R<Json<Value>> {
    let target = if SERVE_SOCKET.get() == Some(&true) {
        format!("unix:{}", app.data.join("serve.sock").display())
    } else {
        // Fallback: loopback proxy (the API then needs the dashboard key, as before 0.2.2).
        let port =
            running_listen().as_deref().and_then(|l| l.rsplit_once(':').map(|(_, p)| p.to_string())).unwrap_or_else(|| "7878".into());
        format!("http://127.0.0.1:{port}")
    };
    if b.on
        && let Ok(o) = tailscale(&["status", "--json"]).await
        && no_certs(&serde_json::from_slice(&o.stdout).unwrap_or_default())
    {
        bail_r(NO_CERTS)?;
    }
    let args: Vec<&str> = if b.on { vec!["serve", "--bg", "--https=8443", &target] } else { vec!["serve", "--https=8443", "off"] };
    let out = bounded(platform::tailscale(), &args, SERVE_LIMIT).await;
    // Even a timed-out attempt may have changed the config.
    *SERVE_CHECK.lock().unwrap() = None;
    *SERVE_URL.lock().unwrap() = None;
    let out = out?;
    let text = String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
    if !out.status.success() {
        bail_r(text.trim())?;
    }
    Ok(Json(json!({ "output": text.trim() })))
}

#[derive(Deserialize)]
struct ManifestBody {
    #[serde(default)]
    org: String,
    /// The page was loaded over https (tailscale serve); the host comes from the Host header.
    #[serde(default)]
    https: bool,
}

/// Start the one-click App creation: the manifest, GitHub's form URL and a one-time state.
/// The redirect goes back to the origin the browser used (its Host header, already vetted).
async fn app_manifest(State(app): S, headers: HeaderMap, Json(b): Json<ManifestBody>) -> R<Json<Value>> {
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).ok_or_else(|| anyhow!("no Host header"))?;
    let org = b.org.trim();
    if !org.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        bail_r("org must be a GitHub org login")?;
    }
    let name = std::fs::read_to_string("/etc/hostname").unwrap_or_else(|_| "box".into());
    let state = app.app_states.lock().unwrap().issue(now()).context("saving the setup state (app_states.json)")?;
    let base = if org.is_empty() {
        "https://github.com/settings/apps/new".to_string()
    } else {
        format!("https://github.com/organizations/{org}/settings/apps/new")
    };
    Ok(Json(json!({
        "url": format!("{base}?state={state}"),
        "manifest": crate::app_auth::manifest(&crate::app_auth::origin(host, b.https), name.trim()),
        "state": state,
    })))
}

#[derive(Deserialize)]
struct ConvertBody {
    code: String,
    state: String,
}

/// Finish the one-click flow: trade GitHub's code for the App's id and key, and switch to it.
async fn app_convert(State(app): S, Json(b): Json<ConvertBody>) -> R<Json<Value>> {
    if !app.app_states.lock().unwrap().valid(&b.state, now()) {
        bail_r("this setup link is unknown, already used or older than an hour: start again")?;
    }
    if b.code.is_empty() || !b.code.chars().all(|c| c.is_ascii_alphanumeric()) {
        bail_r("bad code")?;
    }
    // The state is used up only once GitHub has handed over the App: a network error
    // or a 5xx leaves it valid so the same code can be retried.
    let v = app.gh.manifest_conversion(&b.code).await?;
    // Best effort: the App exists now whatever happens to the state file.
    let _ = app.app_states.lock().unwrap().consume(&b.state);
    let id = v["id"].as_u64().ok_or_else(|| anyhow!("GitHub returned no app id"))?;
    let (slug, url, pem) = (v["slug"].as_str().unwrap_or(""), v["html_url"].as_str().unwrap_or(""), v["pem"].as_str().unwrap_or(""));
    // Empty if GitHub ever leaves it out: discovery then asks GET /app once.
    let owner = v["owner"]["login"].as_str().unwrap_or("");
    // GitHub's code is single use: if saving fails, this response held the only copy of
    // the key, so say how to recover instead of inviting a second App.
    let a = crate::app_auth::save(&app.data, id, slug, url, owner, pem).map_err(|e| {
        anyhow!(
            "GitHub created the App ({url}) but kiln could not save its key: {e:#}. Fix that, then open the App on github.com, generate a private key, and use 'Use an existing App' with App ID {id}."
        )
    })?;
    app.gh.set_app(Some(Arc::new(a)));
    let _ = app.gh.discover().await;
    Ok(Json(json!({ "slug": slug, "html_url": url })))
}

#[derive(Deserialize)]
struct ManualBody {
    id: u64,
    pem: String,
}

/// Use an existing App: checked against GitHub (GET /app with its JWT) before saving.
async fn app_manual(State(app): S, Json(b): Json<ManualBody>) -> R<Json<Value>> {
    let a = crate::app_auth::AppAuth::new(b.id, String::new(), String::new(), &b.pem)?;
    let me = app.gh.app_info(&a).await?;
    let (slug, url) = (me["slug"].as_str().unwrap_or(""), me["html_url"].as_str().unwrap_or(""));
    let owner = me["owner"]["login"].as_str().unwrap_or("");
    let a = crate::app_auth::save(&app.data, b.id, slug, url, owner, &b.pem)?;
    app.gh.set_app(Some(Arc::new(a)));
    let _ = app.gh.discover().await;
    Ok(Json(json!({ "slug": slug, "html_url": url })))
}

/// Run discovery now (after installing the App, or changing `app_accounts`). Returns the
/// `app` object of /api/state; a failure is in its `error`, and the last map is kept.
async fn app_refresh(State(app): S) -> R<Json<Value>> {
    if app.gh.app().is_none() {
        bail_r("not in GitHub App mode: create or add the App in Settings › Forges first")?;
    }
    let _ = app.gh.discover_now().await;
    Ok(Json(app_json(&app)))
}

/// Back to token auth: delete the App's key and record.
async fn app_remove(State(app): S) -> R<Json<Value>> {
    for f in ["app.pem", "app.json"] {
        match std::fs::remove_file(app.data.join(f)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    app.gh.set_app(None);
    Ok(Json(json!({ "ok": true })))
}

fn bail_r(msg: &str) -> R<()> {
    Err(anyhow!(msg.to_string()).into())
}

/* ---------- the forge-neutral API: kiln's own JSON, never a forge's ---------- */

/// `repo` is a canonical key and must be one kiln serves; the forge path used for the call is
/// the configured one, never the request's text.
fn served(app: &App, key: &str) -> anyhow::Result<(Arc<crate::forge::Forge>, crate::forge::RepoRef)> {
    use crate::forge;
    let want = forge::RepoRef::parse(key)?;
    let cfg = app.cfg();
    let fc = forge::effective(&cfg.forges, &cfg.repos).into_iter().find(|c| c.id == want.forge);
    let f = app.forges.get(&want.forge).zip(fc).ok_or_else(|| anyhow!("{key}: not a forge kiln serves"))?;
    let repo = f.0.repos(&f.1).into_iter().find(|r| r.eq_key(key)).ok_or_else(|| anyhow!("{key}: not a repo kiln serves"))?;
    Ok((f.0, repo))
}

#[derive(Deserialize)]
struct RepoParam {
    repo: String,
}

async fn forges_list(State(app): S) -> R<Json<Value>> {
    let cfg = app.cfg();
    let cfgs = crate::forge::effective(&cfg.forges, &cfg.repos);
    let out: Vec<_> = app
        .forges
        .all()
        .iter()
        .map(|f| {
            let repos: Vec<_> = cfgs.iter().find(|c| c.id == f.id()).map(|c| f.repos(c)).unwrap_or_default().iter().map(|r| r.key()).collect();
            let c = cfgs.iter().find(|c| c.id == f.id());
            json!({
                "id": f.id(), "kind": f.kind(), "url": f.web_url(), "caps": f.caps(), "auth": f.auth(), "repos": repos, "health": f.health(),
                "network": c.and_then(|c| c.network), "credential": c.and_then(|c| c.credential),
            })
        })
        .collect();
    Ok(Json(json!(out)))
}

#[derive(Deserialize)]
struct RunsParam {
    repo: String,
    status: Option<String>,
    branch: Option<String>,
    page: Option<u32>,
}

async fn runs_list(State(app): S, Query(q): Query<RunsParam>) -> R<Json<Value>> {
    let (f, repo) = served(&app, &q.repo)?;
    if q.branch.as_deref().is_some_and(|b| b.is_empty() || b.len() > 255 || b.chars().any(char::is_control)) {
        bail_r("bad branch")?;
    }
    let rq = crate::forge::RunQuery { status: q.status, branch: q.branch, page: q.page.unwrap_or(1) };
    Ok(Json(serde_json::to_value(f.runs(&repo, &rq).await?)?))
}

async fn run_get(State(app): S, Path(id): Path<u64>, Query(q): Query<RepoParam>) -> R<Json<Value>> {
    let (f, repo) = served(&app, &q.repo)?;
    Ok(Json(serde_json::to_value(f.run(&repo, id).await?)?))
}

#[derive(Deserialize)]
struct LogParam {
    repo: String,
    from: Option<usize>,
}

async fn job_log(State(app): S, Path(id): Path<u64>, Query(q): Query<LogParam>) -> R<Json<Value>> {
    let (f, repo) = served(&app, &q.repo)?;
    Ok(Json(serde_json::to_value(f.job_log(&repo, id, q.from.unwrap_or(0)).await?)?))
}

async fn workflows(State(app): S, Query(q): Query<RepoParam>) -> R<Json<Value>> {
    let (f, repo) = served(&app, &q.repo)?;
    let caps = f.caps();
    Ok(Json(serde_json::to_value(if caps.workflows { f.workflows(&repo).await? } else { vec![] })?))
}

#[derive(Deserialize)]
struct RerunParam {
    repo: String,
    failed: Option<String>,
}

type Audited = (Extension<crate::audit::Note>, StatusCode);

async fn run_rerun(State(app): S, Path(id): Path<u64>, Query(q): Query<RerunParam>) -> R<Audited> {
    let (f, repo) = served(&app, &q.repo)?;
    let failed = q.failed.as_deref() == Some("1");
    let caps = f.caps();
    if !(if failed { caps.rerun_failed } else { caps.rerun }) {
        bail_r(&cannot(&f, "rerun runs"))?;
    }
    f.rerun(&repo, id, failed).await?;
    Ok((
        Extension(crate::audit::Note(format!("rerun{} {} run {id}", if failed { " failed" } else { "" }, repo.key()))),
        StatusCode::NO_CONTENT,
    ))
}

async fn run_cancel(State(app): S, Path(id): Path<u64>, Query(q): Query<RepoParam>) -> R<Audited> {
    let (f, repo) = served(&app, &q.repo)?;
    // GitLab: the VMs die first, even if the cancel fails (the default token scopes cannot cancel, which is
    // also why this comes before the caps check), because the runner only notices a cancel after about a minute.
    // The job lookup also catches a job that started since the last poll.
    let (mut killed, mut lookup_failed) = (0, None);
    if f.kind() == crate::forge::Kind::GitLab {
        // A failed lookup still kills the VMs the pipeline link identifies; the failure is reported, not swallowed.
        let jobs = f.pipeline_job_ids(&repo, id).await.unwrap_or_else(|e| {
            tracing::warn!("{}: pipeline {id}: job lookup failed: {e:#}", repo.key());
            lookup_failed = Some(format!("{e:#}"));
            vec![]
        });
        killed = vm::kill_pipeline(&app, &repo.key(), id, &jobs);
    }
    let suffix = match (&lookup_failed, killed) {
        (None, 0) => String::new(),
        (None, n) => format!(" ({n} VM(s) killed)"),
        (Some(e), n) => format!(" ({n} VM(s) killed; job lookup failed: {e})"),
    };
    if !f.caps().cancel {
        bail_r(&format!("{}{suffix}", cannot(&f, "cancel runs")))?;
    }
    f.cancel(&repo, id).await?;
    Ok((Extension(crate::audit::Note(format!("cancel {} run {id}{suffix}", repo.key()))), StatusCode::NO_CONTENT))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DispatchBody {
    repo: String,
    workflow: Option<String>,
    #[serde(rename = "ref")]
    git_ref: String,
    #[serde(default)]
    inputs: HashMap<String, String>,
}

async fn dispatch(State(app): S, Json(b): Json<DispatchBody>) -> R<Audited> {
    let (f, repo) = served(&app, &b.repo)?;
    if !f.caps().dispatch {
        bail_r(&cannot(&f, "start pipelines or workflows"))?;
    }
    // The workflow lands in a URL path: a plain file name or id, nothing that could climb out.
    if let Some(w) = &b.workflow
        && (w.is_empty() || w == "." || w == ".." || !w.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)))
    {
        bail_r("workflow must be a file name or id")?;
    }
    if b.git_ref.is_empty() || b.git_ref.len() > 255 || b.git_ref.chars().any(char::is_control) {
        bail_r("bad ref")?;
    }
    f.dispatch(&repo, b.workflow.as_deref(), &b.git_ref, &b.inputs).await?;
    let note = format!("dispatch {} {} on {}", repo.key(), b.workflow.as_deref().unwrap_or("-"), b.git_ref);
    Ok((Extension(crate::audit::Note(note)), StatusCode::NO_CONTENT))
}

/// Why a control the forge's caps hide is refused.
fn cannot(f: &crate::forge::Forge, what: &str) -> String {
    match f.kind() {
        crate::forge::Kind::GitLab => {
            format!("this GitLab token cannot {what}: that needs the api scope (replace the token in Settings › Forges)")
        }
        _ => format!("this forge cannot {what}"),
    }
}

/* ---------- managing forges: add, token, repos, remove ---------- */

/// Serializes read-modify-write of the forge list, so two saves never lose each other's change.
static FORGE_EDIT: Mutex<()> = Mutex::new(());

/// Applies `edit` to the forge list (GitHub's entry included) and saves the config. The list
/// goes back to absent when only the plain GitHub entry is left, so a GitHub-only config stays as it was.
fn edit_forges(app: &App, edit: impl FnOnce(&mut Vec<crate::forge::ForgeCfg>) -> anyhow::Result<()>) -> anyhow::Result<()> {
    use crate::forge::{ForgeCfg, ForgeId, Kind};
    let _g = FORGE_EDIT.lock().unwrap_or_else(|e| e.into_inner());
    let mut c = app.cfg();
    let old = crate::forge::effective(&c.forges, &c.repos);
    let mut list = old.clone();
    edit(&mut list)?;
    // GitHub's repos stay in the top-level `repos`.
    list.iter_mut().filter(|f| f.kind == Kind::GitHub).for_each(|f| f.repos.clear());
    let plain = ForgeCfg {
        id: ForgeId::github(),
        kind: Kind::GitHub,
        url: None,
        credential: None,
        network: None,
        repos: vec![],
        extra: Default::default(),
    };
    c.forges = if list == [plain] { None } else { Some(list.clone()) };
    c.validate()?;
    drop_stale_forge_files(&app.data, &old, &list)?;
    app.save_cfg(c)
}

/// Deletes the saved token and the cache disks of every forge that is in only one of the lists (removed or new).
/// Both belong to the forge id, so ones left by a removed forge must never be read by a later forge of that name
/// at another address. Before the save, so the new forge never loads them. A failed delete fails the save.
fn drop_stale_forge_files(data: &std::path::Path, old: &[crate::forge::ForgeCfg], new: &[crate::forge::ForgeCfg]) -> anyhow::Result<()> {
    let only_old = old.iter().filter(|o| !new.iter().any(|n| n.id == o.id));
    let only_new = new.iter().filter(|n| !old.iter().any(|o| o.id == n.id));
    for f in only_old.chain(only_new).filter(|f| f.kind != crate::forge::Kind::GitHub) {
        let t = crate::forge::token_path(data, &f.id);
        for p in [t.clone(), t.with_extension("token.tmp")] {
            match std::fs::remove_file(&p) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => bail!("could not delete {}: {e}", p.display()),
                _ => {}
            }
        }
        vm::drop_forge_caches(data, &f.id)?;
    }
    Ok(())
}

/// The stored entry and the live forge for `id`; GitHub is managed elsewhere.
fn managed(app: &App, id: &str) -> anyhow::Result<(crate::forge::ForgeCfg, Arc<crate::forge::Forge>)> {
    let id = crate::forge::ForgeId::new(id)?;
    let cfg = app.cfg();
    let fc = crate::forge::effective(&cfg.forges, &cfg.repos).into_iter().find(|c| c.id == id && c.kind != crate::forge::Kind::GitHub);
    fc.zip(app.forges.get(&id)).ok_or_else(|| anyhow!("no forge {:?} (GitHub is set up under its own card)", id.as_str()))
}

/// What a person pasted as a forge address, in the one form kiln stores, checked like a config file's.
fn canonical_forge_url(input: &str, network: crate::forge::Network) -> anyhow::Result<String> {
    let input = input.trim();
    if input.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(anyhow!("forge url must not contain spaces"));
    }
    let u = reqwest::Url::parse(input).map_err(|e| anyhow!("forge url: {e}"))?;
    if u.query().is_some() || u.fragment().is_some() {
        return Err(anyhow!("forge url is the address of the site, like https://gitlab.example.com, without ? or #"));
    }
    let canon = u.as_str().trim_end_matches('/').to_string();
    crate::forge::net::check_forge_url(&canon, network)?;
    Ok(canon)
}

/// A repo as typed or pasted (`group/proj`, `gl:group/proj`, or the project's page or clone URL)
/// as the path kiln stores. Validation proper is `forge::validate`, on save.
fn forge_repo_path(kind: crate::forge::Kind, url: &str, id: &str, input: &str) -> anyhow::Result<String> {
    let s = input.trim();
    let (rest, pasted) = match (s.strip_prefix(&format!("{url}/")), s.strip_prefix(&format!("{id}:"))) {
        (Some(r), _) => (r, true),
        (_, Some(r)) => (r, false),
        _ if s.starts_with("http://") || s.starts_with("https://") => return Err(anyhow!("{s:?} is not on {url}")),
        _ => (s, false),
    };
    let rest = rest.split(['?', '#']).next().unwrap_or_default();
    let rest = rest.split("/-/").next().unwrap_or_default().trim_matches('/');
    let rest = rest.strip_suffix(".git").unwrap_or(rest);
    // A Gitea page address goes on past `owner/repo` (`/pulls/3`, `/src/branch/main`): a repo is two segments.
    let rest = match kind {
        crate::forge::Kind::Gitea if pasted => rest.splitn(3, '/').take(2).collect::<Vec<_>>().join("/"),
        _ => rest.to_string(),
    };
    Ok(rest)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddForge {
    kind: crate::forge::Kind,
    id: String,
    url: String,
    network: Option<crate::forge::Network>,
    #[serde(default)]
    repos: Vec<String>,
}

/// Adds a forge with no token yet (the next call sets it).
async fn forge_add(State(app): S, Json(b): Json<AddForge>) -> R<(Extension<crate::audit::Note>, Json<Value>)> {
    use crate::forge::{Credential, ForgeCfg, ForgeId, Kind, Network};
    if b.kind == Kind::GitHub {
        bail_r("GitHub is set up under its own card")?;
    }
    let id = ForgeId::new(&b.id)?;
    let network = b.network.unwrap_or(Network::Public);
    let url = canonical_forge_url(&b.url, network)?;
    let repos = b
        .repos
        .iter()
        .filter(|r| !r.trim().is_empty())
        .map(|r| forge_repo_path(b.kind, &url, id.as_str(), r))
        .collect::<anyhow::Result<Vec<_>>>()?;
    edit_forges(&app, |list| {
        if list.iter().any(|f| f.id == id) {
            return Err(anyhow!("a forge called {:?} exists already", id.as_str()));
        }
        list.push(ForgeCfg {
            id: id.clone(),
            kind: b.kind,
            url: Some(url.clone()),
            credential: Some(Credential::File),
            network: Some(network),
            repos,
            extra: Default::default(),
        });
        Ok(())
    })?;
    Ok((
        Extension(crate::audit::Note(format!("added {} forge {} at {url}", format!("{:?}", b.kind).to_lowercase(), id.as_str()))),
        Json(json!({ "id": id, "url": url })),
    ))
}

#[derive(Deserialize)]
struct ForgeTokenBody {
    token: String,
}

/// Tries a token against the forge, and saves it only if the forge accepts it with what kiln
/// needs (GitLab: the scopes; Gitea: the account is Owner of every served repo). Written to `<data>/forges/<id>.token` (0600). The token is never sent back or logged.
async fn forge_token(
    State(app): S,
    Path(id): Path<String>,
    Json(b): Json<ForgeTokenBody>,
) -> R<(Extension<crate::audit::Note>, Json<Value>)> {
    let (cfg, f) = managed(&app, &id)?;
    if cfg.credential == Some(crate::forge::Credential::Env) {
        bail_r(&format!("this forge reads its token from {}; set it there", crate::forge::env_name(&cfg.id)))?;
    }
    let token = b.token.trim();
    if token.is_empty() || token.len() > 512 || !token.bytes().all(|c| c.is_ascii_graphic()) {
        bail_r("that does not look like a token")?;
    }
    use crate::forge::Forge;
    let (res, adopt): (Value, Box<dyn FnOnce() + Send + '_>) = match &*f {
        Forge::GitLab(g) => {
            let cand = g.candidate(token);
            (cand.check(&g.repos(&cfg)).await, Box::new(move || g.adopt(&cand)))
        }
        Forge::Gitea(g) => {
            let cand = g.candidate(token);
            (cand.check(&g.repos(&cfg)).await, Box::new(move || g.adopt(&cand)))
        }
        Forge::GitHub(_) => return Err(anyhow!("GitHub is set up under its own card").into()),
    };
    let problems: Vec<&str> = res["problems"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    if !problems.is_empty() {
        bail_r(&format!("token not saved: {}", problems.join("; ")))?;
    }
    store_token(&app, &cfg.id, &f, adopt, token)?;
    let note = format!("set the token of forge {id} (login {})", res["login"].as_str().unwrap_or("?"));
    Ok((Extension(crate::audit::Note(note)), Json(res)))
}

/// Saves a token that was just accepted by `f`. The check awaited the network, so the forge may
/// have been removed or re-added at another address meanwhile: the token goes to disk only if
/// `f` is still the live forge, under the lock that removals and adds hold.
fn store_token(
    app: &App,
    id: &crate::forge::ForgeId,
    f: &Arc<crate::forge::Forge>,
    adopt: impl FnOnce(),
    token: &str,
) -> anyhow::Result<()> {
    let _g = FORGE_EDIT.lock().unwrap_or_else(|e| e.into_inner());
    let cur = managed(app, id.as_str())?.1;
    if !Arc::ptr_eq(&cur, f) {
        return Err(anyhow!("the forge changed while its token was being checked; the token was not saved"));
    }
    let path = crate::forge::token_path(&app.data, id);
    let dir = path.parent().context("token path")?;
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    crate::app_auth::write_private(&path, token.as_bytes())?;
    f.load_token(&app.data);
    adopt();
    Ok(())
}

/// The setup check against the saved token: the same answer a token save gives.
async fn forge_check(State(app): S, Path(id): Path<String>) -> R<Json<Value>> {
    let (cfg, f) = managed(&app, &id)?;
    let res = match &*f {
        crate::forge::Forge::GitLab(g) => g.check(&g.repos(&cfg)).await,
        crate::forge::Forge::Gitea(g) => g.check(&g.repos(&cfg)).await,
        crate::forge::Forge::GitHub(_) => return Err(anyhow!("GitHub is set up under its own card").into()),
    };
    Ok(Json(res))
}

#[derive(Deserialize)]
struct ForgeReposBody {
    repos: Vec<String>,
}

/// Replaces the forge's repos with the list given (paths, `forge:path` or project URLs).
async fn forge_repos(
    State(app): S,
    Path(id): Path<String>,
    Json(b): Json<ForgeReposBody>,
) -> R<(Extension<crate::audit::Note>, Json<Value>)> {
    let (cfg, _) = managed(&app, &id)?;
    let url = cfg.url.clone().unwrap_or_default();
    let repos = b
        .repos
        .iter()
        .filter(|r| !r.trim().is_empty())
        .map(|r| forge_repo_path(cfg.kind, &url, &id, r))
        .collect::<anyhow::Result<Vec<_>>>()?;
    edit_forges(&app, |list| {
        list.iter_mut().find(|f| f.id == cfg.id).context("forge vanished")?.repos = repos.clone();
        Ok(())
    })?;
    Ok((Extension(crate::audit::Note(format!("repos of forge {id}: {}", repos.join(", ")))), Json(json!({ "repos": repos }))))
}

/// Removes a forge and its token file. Its VMs must be gone first; its cache disks are deleted.
async fn forge_remove(State(app): S, Path(id): Path<String>) -> R<(Extension<crate::audit::Note>, StatusCode)> {
    let (cfg, _) = managed(&app, &id)?;
    let prefix = format!("{id}:");
    if app.vms.lock().unwrap().iter().any(|v| v.state.is_active() && v.repo.starts_with(&prefix)) {
        bail_r("this forge still has running VMs: wait for them to finish, or set Max VMs to 0 and try again")?;
    }
    edit_forges(&app, |list| {
        list.retain(|f| f.id != cfg.id);
        Ok(())
    })?;
    Ok((Extension(crate::audit::Note(format!("removed forge {id}"))), StatusCode::NO_CONTENT))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn api_state_shape() {
        let app = App::for_tests();
        let golden = concat!(env!("CARGO_MANIFEST_DIR"), "/src/testdata/forge/golden/vm.json");
        app.vms.lock().unwrap().push(serde_json::from_slice(&std::fs::read(golden).unwrap()).unwrap());
        let Ok(Json(v)) = state(State(app.clone())).await else { panic!("state failed") };
        let keys = |v: &Value| v.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
        // A GitHub-only install: the exact top-level keys (serde_json sorts them) the dashboard reads.
        assert_eq!(
            keys(&v),
            [
                "app",
                "baking",
                "build",
                "caches",
                "config",
                "gha_caches",
                "host",
                "image",
                "image_ready",
                "job_label",
                "listen_fallback",
                "mirror",
                "notify",
                "platform",
                "poll",
                "restart",
                "serve_socket",
                "token_expires",
                "token_saved",
                "token_set",
                "token_source",
                "update",
                "usage",
                "usage_other",
                "version",
                "vms"
            ]
        );
        // Section contents: config is Config verbatim; a VM is its meta.json shape; poll has these keys.
        assert_eq!(v["config"], serde_json::to_value(app.cfg()).unwrap());
        let vm: Value = serde_json::from_str(include_str!("testdata/forge/golden/vm.json")).unwrap();
        assert_eq!(v["vms"][0], vm);
        assert_eq!(
            keys(&v["poll"]),
            [
                "backoff",
                "blocked",
                "blocked_kind",
                "error",
                "fork_queued",
                "health",
                "last_ok",
                "paused_until",
                "queued",
                "queued_by_size",
                "rate",
                "refused_forks",
                "repo_errors",
                "waiting"
            ]
        );
        assert_eq!(
            (&v["token_set"], &v["token_source"], &v["app"], &v["image"]),
            (&false.into(), &"none".into(), &Value::Null, &Value::Null)
        );
    }

    #[test]
    fn listen_bind_decisions() {
        use std::io::{Error, ErrorKind::*};
        let r = |new, running, k: Option<std::io::ErrorKind>| bind_refusal(new, running, k.map(Error::from).as_ref());
        assert_eq!(r("127.0.0.1:17878", Some("127.0.0.1:17878"), None), None, "bound fine");
        let no = r("10.255.255.1:17878", Some("127.0.0.1:17878"), Some(AddrNotAvailable)).unwrap();
        assert!(no.contains("10.255.255.1") && no.contains("not an address of this machine"), "{no}");
        assert!(r("0.0.0.0:80", Some("0.0.0.0:7878"), Some(PermissionDenied)).unwrap().contains("1024"));
        // The port kiln holds now: in use by this very process, which the restart replaces.
        assert_eq!(r("0.0.0.0:7878", Some("127.0.0.1:7878"), Some(AddrInUse)), None);
        assert_eq!(r("127.0.0.1:7878", Some("127.0.0.1:7878"), Some(AddrInUse)), None);
        assert!(r("0.0.0.0:7879", Some("127.0.0.1:7878"), Some(AddrInUse)).unwrap().contains("in use"));
        assert!(r("0.0.0.0:7878", None, Some(AddrInUse)).is_some(), "not serving: someone else holds it");
        assert!(r("nope", None, None).is_some());
        assert!(r("1.2.3.4:5", None, Some(Other)).is_some());
    }

    #[tokio::test]
    async fn a_listen_address_that_appears_late_is_bound_then() {
        // Held by this test, like a tailnet address tailscaled has not assigned yet.
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = held.local_addr().unwrap().to_string();
        let free = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            drop(held);
        });
        let l = bind_when_possible(&addr, |_| Duration::from_millis(20)).await;
        assert_eq!(l.local_addr().unwrap().to_string(), addr);
        free.await.unwrap();
    }

    #[test]
    fn listen_fallback_order() {
        use std::io::ErrorKind::*;
        assert_eq!(
            listen_fallbacks("10.255.255.1:17878", Some("127.0.0.1:17878"), AddrNotAvailable),
            ["127.0.0.1:17878", "127.0.0.1:7878"]
        );
        assert_eq!(listen_fallbacks("10.255.255.1:17878", None, AddrNotAvailable), ["127.0.0.1:7878"]);
        assert_eq!(listen_fallbacks("0.0.0.0:80", Some("0.0.0.0:80"), PermissionDenied), ["127.0.0.1:7878"], "last = configured");
        assert_eq!(listen_fallbacks("10.0.0.9:7878", Some("garbage"), AddrNotAvailable), ["127.0.0.1:7878"]);
        assert_eq!(listen_fallbacks("10.0.0.9:7878", Some("127.0.0.1:7878"), AddrNotAvailable), ["127.0.0.1:7878"], "no duplicates");
        assert!(listen_fallbacks("127.0.0.1:7878", None, PermissionDenied).is_empty());
        // Anything else (port in use, ...) is not an address problem: fail as before.
        assert!(listen_fallbacks("0.0.0.0:7878", Some("127.0.0.1:7878"), AddrInUse).is_empty());
    }

    #[test]
    fn only_admitted_writes_are_audited() {
        assert!(audited(&Method::POST, "/api/config", true));
        assert!(audited(&Method::DELETE, "/api/app", true));
        assert!(!audited(&Method::POST, "/api/config", false), "refusals stay out of audit.log");
        assert!(!audited(&Method::GET, "/api/state", true));
        assert!(!audited(&Method::POST, "/", true));
    }

    async fn typed(name: &str) -> (crate::forge_test_mock::Mock, Arc<App>) {
        use crate::forge_test_mock::{Mock, app as mock_app, fixture};
        let m = Mock::start().await;
        let r = "/repos/acme/demo/actions";
        m.route("GET", &format!("{r}/runs?per_page=30&page=1"), 200, fixture("runs_queued.json"));
        m.route("GET", &format!("{r}/runs?per_page=30&page=1&status=in_progress&branch=a%2Fb"), 200, fixture("runs_in_progress.json"));
        m.route("GET", &format!("{r}/runs/2001"), 200, fixture("run_2001.json"));
        m.route("GET", &format!("{r}/runs/2001/jobs?per_page=100"), 200, fixture("jobs_1001.json"));
        m.route(
            "GET",
            &format!("{r}/workflows?per_page=100"),
            200,
            r#"{"workflows":[{"id":9001,"name":"CI","path":".github/workflows/ci.yml"}]}"#,
        );
        m.route("GET", &format!("{r}/jobs/5001/logs"), 200, "héllo\nworld\n");
        for p in ["runs/2001/rerun", "runs/2001/rerun-failed-jobs", "runs/2001/cancel", "workflows/ci.yml/dispatches"] {
            m.route("POST", &format!("{r}/{p}"), 204, "");
        }
        // vm_cpus must fit the host: a hosted Mac runner has 3 threads.
        let cfg = Config { repos: vec!["acme/demo".into()], vm_cpus: crate::host_threads().min(4), ..Config::default() };
        let app = mock_app(name, &m, cfg);
        (m, app)
    }

    fn repo(r: &str) -> Query<RepoParam> {
        Query(RepoParam { repo: r.into() })
    }

    #[tokio::test]
    async fn typed_reads_are_normalised() {
        let (m, app) = typed("typed-reads").await;
        let Json(f) = forges_list(State(app.clone())).await.unwrap_or_else(|_| panic!("forges"));
        assert_eq!(f[0]["id"], "github");
        assert_eq!(f[0]["repos"], json!(["acme/demo"]));
        assert_eq!(f[0]["caps"]["workflows"], true);
        assert!(f[0]["auth"].get("source").is_some() && !f.to_string().contains("tok"));
        let q = RunsParam { repo: "acme/demo".into(), status: None, branch: None, page: None };
        let Json(runs) = runs_list(State(app.clone()), Query(q)).await.unwrap_or_else(|_| panic!("runs"));
        let r0 = &runs["runs"][0];
        // kiln's names and values, not GitHub's.
        assert!(r0.get("workflow_id").is_none() && r0.get("html_url").is_none());
        assert!(["queued", "running", "completed"].contains(&r0["status"].as_str().unwrap()));
        assert_eq!(r0["links"]["run"], format!("https://github.com/acme/demo/actions/runs/{}", r0["id"]));
        let Json(d) = run_get(State(app.clone()), Path(2001), repo("acme/demo")).await.unwrap_or_else(|_| panic!("run"));
        assert_eq!(d["id"], 2001);
        assert_eq!(d["outcome"], "Succeeded");
        assert_eq!(d["jobs"][0]["status"], "queued");
        assert_eq!(d["jobs"][0]["links"]["job"], "https://github.com/acme/demo/actions/runs/2001/job/5001");
        let Json(w) = workflows(State(app.clone()), repo("acme/demo")).await.unwrap_or_else(|_| panic!("wf"));
        assert_eq!(w, json!([{ "id": 9001, "name": "CI", "file": "ci.yml" }]));
        let lq = |from| Query(LogParam { repo: "acme/demo".into(), from });
        let Json(l) = job_log(State(app.clone()), Path(5001), lq(None)).await.unwrap_or_else(|_| panic!("log"));
        assert_eq!(l, json!({ "text": "héllo\nworld\n", "next": 13, "complete": true }));
        let Json(l) = job_log(State(app.clone()), Path(5001), lq(Some(7))).await.unwrap_or_else(|_| panic!("log"));
        assert_eq!(l["text"], "world\n");
        // The download itself is bounded, not only the page handed back.
        let log = "repos/acme/demo/actions/jobs/5001/logs";
        assert!(app.gh.raw_max(reqwest::Method::GET, log, None, 4).await.is_err());
        assert!(app.gh.raw_max(reqwest::Method::GET, log, None, 13).await.is_ok());
        // ...but a log over the cap is cut and says so (job_log turns that into truncated: true).
        let (r, cut) = app.gh.raw_prefix(reqwest::Method::GET, log, None, 4).await.unwrap();
        assert_eq!((r.body.as_ref(), cut), ("hél".as_bytes(), true));
        assert!(!app.gh.raw_prefix(reqwest::Method::GET, log, None, 13).await.unwrap().1);
        // Filters are encoded, not spliced.
        let q = RunsParam { repo: "acme/demo".into(), status: Some("running".into()), branch: Some("a/b".into()), page: Some(1) };
        assert!(runs_list(State(app), Query(q)).await.is_ok());
        assert!(m.requests().iter().all(|r| r.starts_with("GET /repos/acme/demo/actions/")), "{:?}", m.requests());
    }

    #[tokio::test]
    async fn typed_endpoints_refuse_unserved_and_malformed_repos() {
        let (m, app) = typed("typed-refuse").await;
        for bad in [
            "other/repo",
            "acme/demo-evil",
            "acme/demo/../../x",
            "acme/demo%2f..%2fsecrets",
            "acme/demo/actions/runners",
            "github:acme/demo",
            "gitlab:acme/demo",
            "acme/demo?x=1",
            "",
        ] {
            assert!(run_get(State(app.clone()), Path(2001), repo(bad)).await.is_err(), "{bad:?}");
            assert!(run_cancel(State(app.clone()), Path(2001), repo(bad)).await.is_err(), "{bad:?}");
            assert!(workflows(State(app.clone()), repo(bad)).await.is_err(), "{bad:?}");
        }
        let b = |repo: &str, workflow: Option<&str>, r: &str| DispatchBody {
            repo: repo.into(),
            workflow: workflow.map(String::from),
            git_ref: r.into(),
            inputs: HashMap::new(),
        };
        assert!(dispatch(State(app.clone()), Json(b("other/repo", Some("ci.yml"), "main"))).await.is_err());
        for wf in [
            Some("../../../runners/generate-jitconfig"),
            Some("ci.yml/enable"),
            Some(".."),
            Some("ci.yml?x"),
            Some("a%2fb"),
            Some(""),
            None,
        ] {
            assert!(dispatch(State(app.clone()), Json(b("acme/demo", wf, "main"))).await.is_err(), "{wf:?}");
        }
        assert!(dispatch(State(app.clone()), Json(b("acme/demo", Some("ci.yml"), ""))).await.is_err());
        let bad_status = RunsParam { repo: "acme/demo".into(), status: Some("x&y=1".into()), branch: None, page: None };
        assert!(runs_list(State(app), Query(bad_status)).await.is_err());
        assert!(m.requests().is_empty(), "a refusal must not reach the forge: {:?}", m.requests());
    }

    /// A failed job lookup still kills the VMs the pipeline link names, and the answer says what happened.
    #[tokio::test]
    async fn a_gitlab_cancel_reports_the_kills_when_the_job_lookup_fails() {
        let gh = crate::forge_test_mock::Mock::github().await;
        let gl = crate::forge_test_mock::Mock::start().await;
        let forges: Vec<crate::forge::ForgeCfg> = serde_json::from_value(json!([
            { "id": "github", "kind": "github", "repos": ["acme/demo"] },
            { "id": "gl", "kind": "gitlab", "url": "https://gitlab.example.org", "repos": ["acme/demo"] },
        ]))
        .unwrap();
        let (mut app, _) = crate::tests::tick_app("web-gl-cancel", &gh, Some(forges.clone()));
        let g = crate::forge::gitlab::GitLab::for_mock(&forges[1], &app.data, &gl.base, "tok");
        Arc::get_mut(&mut app).unwrap().forges.insert(forges[1].clone(), crate::forge::Forge::GitLab(Box::new(g)));
        let mut v: crate::vm::Vm = serde_json::from_value(json!({
            "id": "kiln-1-0", "repo": "gl:acme/demo", "runner_id": 1, "state": "busy", "job": "t", "result": null,
            "started": 1, "busy_since": 2, "ended": null, "note": null
        }))
        .unwrap();
        let mut run = crate::vm::Run::default();
        run.links.run = Some("https://gitlab.example.org/acme/demo/-/pipelines/127".into());
        v.run = Some(run);
        app.vms.lock().unwrap().push(v);
        let kill = Arc::new(tokio::sync::Notify::new());
        app.kills.lock().unwrap().insert("kiln-1-0".into(), kill.clone());
        // No route for the pipeline's jobs: the lookup fails.
        let r = run_cancel(State(app.clone()), Path(127), repo("gl:acme/demo")).await;
        assert!(tokio::time::timeout(Duration::from_millis(50), kill.notified()).await.is_ok(), "the linked VM is killed");
        let said = match r {
            Ok(a) => a.0.0.0,
            Err(e) => format!("{:#}", e.0),
        };
        assert!(said.contains("1 VM(s) killed; job lookup failed"), "{said}");
    }

    #[tokio::test]
    async fn typed_writes_are_only_rerun_cancel_dispatch() {
        let (m, app) = typed("typed-writes").await;
        let rp = |failed: Option<&str>| Query(RerunParam { repo: "acme/demo".into(), failed: failed.map(String::from) });
        let ok = |r: R<Audited>| r.unwrap_or_else(|_| panic!("write")).0.0.0;
        assert_eq!(ok(run_rerun(State(app.clone()), Path(2001), rp(None)).await), "rerun acme/demo run 2001");
        assert_eq!(ok(run_rerun(State(app.clone()), Path(2001), rp(Some("1"))).await), "rerun failed acme/demo run 2001");
        assert_eq!(ok(run_cancel(State(app.clone()), Path(2001), repo("acme/demo")).await), "cancel acme/demo run 2001");
        let mut inputs = HashMap::new();
        inputs.insert("k".to_string(), "v".to_string());
        let d = DispatchBody { repo: "acme/demo".into(), workflow: Some("ci.yml".into()), git_ref: "main".into(), inputs };
        assert_eq!(ok(dispatch(State(app), Json(d)).await), "dispatch acme/demo ci.yml on main");
        let log = m.log();
        assert_eq!(
            m.requests(),
            [
                "POST /repos/acme/demo/actions/runs/2001/rerun",
                "POST /repos/acme/demo/actions/runs/2001/rerun-failed-jobs",
                "POST /repos/acme/demo/actions/runs/2001/cancel",
                "POST /repos/acme/demo/actions/workflows/ci.yml/dispatches"
            ]
        );
        assert_eq!(log[3].body, Some(json!({ "ref": "main", "inputs": { "k": "v" } })));
    }

    /// The writes are API POSTs: admission demands `x-kiln` for them and the audit log records them.
    #[test]
    fn typed_writes_are_audited() {
        for p in ["/api/runs/1/rerun", "/api/runs/1/cancel", "/api/dispatch"] {
            assert!(audited(&Method::POST, p, true), "{p}");
        }
        assert!(!audited(&Method::GET, "/api/runs", true));
    }

    /// A job VM reaches the dashboard port as a loopback peer. With a valid Host and `x-kiln` but no dashboard key, no
    /// route may answer, whatever the method. The route list is read from the router's own source, so a new route is covered.
    #[tokio::test]
    async fn no_route_answers_without_the_key() {
        let src = [include_str!("web.rs"), include_str!("notify.rs")];
        let mut paths: Vec<String> = vec![];
        for s in src {
            for l in s.lines().filter(|l| l.trim_start().starts_with(".route(\"/api/")) {
                let p = l.trim_start().trim_start_matches(".route(\"").split('"').next().unwrap();
                let mut p = p.to_string();
                while let (Some(a), Some(b)) = (p.find('{'), p.find('}')) {
                    p.replace_range(a..=b, "1");
                }
                paths.push(p);
            }
        }
        assert!(
            paths.len() >= 40 && paths.contains(&"/api/runs/1/cancel".to_string()) && paths.contains(&"/api/notify/1/test".to_string()),
            "{paths:?}"
        );
        let app = App::for_tests();
        for p in &paths {
            for m in [Method::GET, Method::POST, Method::PUT, Method::DELETE] {
                let req = Request::builder().method(m.clone()).uri(p.as_str()).header(header::HOST, "localhost:7878").header("x-kiln", "1");
                let (r, _) =
                    admission(&app, Via::Tcp("127.0.0.1:5555".parse().unwrap()), req.body(axum::body::Body::empty()).unwrap()).await;
                assert_eq!(r.err().map(|r| r.status()), Some(StatusCode::UNAUTHORIZED), "{m} {p}");
            }
        }
        // And through the real layer, on a socket: a merged router is guarded too.
        let router = api_router().layer(middleware::from_fn_with_state(app.clone(), guard)).with_state(app.clone());
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let server = tokio::spawn(axum::serve(l, router.into_make_service_with_connect_info::<Via>()).into_future());
        let c = reqwest::Client::new();
        for (m, p) in [
            (Method::GET, "/api/jobs/1/log?repo=acme/demo"),
            (Method::GET, "/api/notify"),
            (Method::GET, "/api/analytics?days=7"),
            (Method::POST, "/api/notify/1/test"),
        ] {
            let r = c.request(m.clone(), format!("http://127.0.0.1:{port}{p}")).header("x-kiln", "1").send().await.unwrap();
            assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{m} {p}");
        }
        server.abort();
    }

    #[tokio::test]
    async fn analytics_serves_the_window_and_filters_from_the_history() {
        let app = App::for_tests();
        let (now, d) = (now(), &app.data);
        let job = |id: &str, repo: &str, cpus: u32, ago: u64| vm::Vm {
            repo: repo.into(),
            cpus,
            busy_since: Some(now - ago),
            ended: Some(now - ago + 10),
            ..serde_json::from_value(json!({ "id": id, "repo": repo, "state": "done", "started": now - ago })).unwrap()
        };
        for v in [job("a", "acme/demo", 4, 3600), job("b", "gl:g/p", 8, 3 * 86400), job("c", "acme/demo", 4, 20 * 86400)] {
            crate::history::append(d, &v);
        }
        let get = |q: AnalyticsQuery| async { analytics(State(app.clone()), Query(q)).await.0 };
        let ids = |j: &Value| j["rows"].as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        let q = |days, repo: Option<&str>, cpus| AnalyticsQuery { days, repo: repo.map(Into::into), cpus };
        assert_eq!(ids(&get(q(1, None, None)).await), ["a"]);
        assert_eq!(ids(&get(q(7, None, None)).await), ["b", "a"]);
        assert_eq!(ids(&get(q(0, None, None)).await), ["c", "b", "a"], "anything but 1 or 7 reads as 30");
        let j = get(q(30, Some("gl:g/p"), None)).await;
        assert_eq!(ids(&j), ["b"]);
        assert_eq!(j["repos"], json!(["acme/demo", "gl:g/p"]), "menus ignore the filter");
        assert_eq!(j["sizes"], json!([4, 8]));
        assert_eq!(j["first"], json!(now - 20 * 86400));
        assert_eq!(ids(&get(q(30, None, Some(4))).await), ["c", "a"]);
    }

    #[tokio::test]
    async fn typed_writes_need_the_csrf_header() {
        let app = App::for_tests();
        let req = |csrf: bool| {
            let mut b =
                Request::builder().method(Method::POST).uri("/api/runs/1/rerun?repo=acme/demo").header(header::HOST, "localhost:7878");
            if csrf {
                b = b.header("x-kiln", "1");
            }
            b.body(axum::body::Body::empty()).unwrap()
        };
        let via = || Via::Tcp("127.0.0.1:5555".parse().unwrap());
        let (r, _) = admission(&app, via(), req(false)).await;
        assert_eq!(r.unwrap_err().status(), StatusCode::FORBIDDEN);
        for p in ["/api/runs/1/cancel", "/api/dispatch"] {
            let mut q = req(false);
            *q.uri_mut() = p.parse().unwrap();
            assert!(admission(&app, via(), q).await.0.is_err(), "{p}");
        }
    }

    #[test]
    fn dispatch_body_rejects_unknown_fields() {
        assert!(serde_json::from_str::<DispatchBody>(r#"{"repo":"a/b","ref":"main","path":"x"}"#).is_err());
        assert!(serde_json::from_str::<DispatchBody>(r#"{"repo":"a/b","ref":"main"}"#).is_ok());
    }

    #[test]
    fn csp_hashes_every_inline_script() {
        let c = csp("<script>a()</script><p>x</p><script>\nb()\n</script>");
        // sha256("a()") and sha256("\nb()\n"), base64
        assert_eq!(c.matches("'sha256-").count(), 2);
        assert!(c.contains("script-src 'sha256-"));
        assert!(!c.contains("'unsafe-inline' ;") && !c.contains("script-src 'self'"));
        // the real page: one hash per inline block, and no stray `<script ` with attributes
        let real = CSP.to_str().unwrap();
        assert_eq!(real.matches("'sha256-").count(), PAGE.matches("<script").count());
        assert!(real.contains("frame-ancestors 'none'") && real.contains("default-src 'none'"));
    }

    #[test]
    fn kill_bin_prefers_absolute_paths() {
        assert_eq!(kill_bin(|_| true), "/usr/bin/kill");
        assert_eq!(kill_bin(|p| p == "/bin/kill"), "/bin/kill");
        assert_eq!(kill_bin(|_| false), "kill");
    }

    /// Processes whose argv mentions `marker`.
    fn alive(marker: &str) -> Vec<String> {
        platform::process_cmdlines().into_iter().map(|c| c.replace('\0', " ")).filter(|c| c.contains(marker)).collect()
    }

    /// Fake `tailscale` scripts that hang: each one's long-lived processes carry the
    /// script path in argv (`sh -c '…; :' "$0"`), so survivors can be found in /proc.
    #[tokio::test]
    async fn bounded_kills_the_whole_group() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("kiln-test-bounded_kills_the_whole_group-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let hang = "sh -c 'sleep 1000; :' \"$0\"";
        for (name, body) in [
            // (a) blocks forever
            ("sleeps", hang.to_string()),
            // (b) exits at once, but a forked grandchild keeps stdout open
            ("forks", format!("{hang} &\necho started")),
            // (c) what `tailscale serve --https` does without certs
            ("url", format!("echo 'To enable, visit: https://login.tailscale.com/f/serve?node=x'\n{hang}")),
        ] {
            let f = dir.join(name);
            std::fs::write(&f, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
            let t = std::time::Instant::now();
            // Run through sh rather than exec'ing the file just written: a test forking on
            // another thread can briefly hold its write handle, and exec then fails with ETXTBSY.
            let r = bounded("sh", &[f.to_str().unwrap(), "serve"], Duration::from_millis(300)).await;
            assert!(r.unwrap_err().to_string().contains("did not finish"), "{name}");
            assert!(t.elapsed() < Duration::from_secs(2), "{name} took {:?}", t.elapsed());
        }
        // SIGKILL is asynchronous: give the kernel a moment.
        let marker = dir.to_str().unwrap();
        for _ in 0..50 {
            if alive(marker).is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(alive(marker), Vec::<String>::new());
        // stdin is closed: a CLI that reads it does not wait on kiln.
        let r = bounded("cat", &[], Duration::from_secs(2)).await.unwrap();
        assert!(r.status.success() && r.stdout.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn https_certs_preflight() {
        let st = |j: &str| no_certs(&serde_json::from_str(j).unwrap());
        // Shape seen on a tailnet with HTTPS certificates off (tailscale 1.102.4).
        assert!(st(r#"{"BackendState":"Running","CertDomains":null}"#));
        assert!(st(r#"{"BackendState":"Running","CertDomains":[]}"#));
        assert!(st(r#"{"BackendState":"Running"}"#));
        assert!(!st(r#"{"BackendState":"Running","CertDomains":["box.tail1234.ts.net"]}"#));
        // Not logged in: certs are not the problem, let the CLI say what is.
        assert!(!st(r#"{"BackendState":"NeedsLogin","CertDomains":null}"#));
        assert!(!no_certs(&Value::Null));
    }

    #[test]
    fn tagged_devices_never_default_allowed() {
        let owner = || Some("me@x.com".to_string());
        assert!(peer_allowed(&[], owner(), "ME@x.com"));
        assert!(!peer_allowed(&[], owner(), TAGGED));
        assert!(!peer_allowed(&[], Some(TAGGED.into()), TAGGED));
        assert!(!peer_allowed(&[], None, "me@x.com"));
        assert!(peer_allowed(&[TAGGED.into()], owner(), TAGGED));
        assert!(!peer_allowed(&["a@x.com".into()], owner(), "me@x.com"));
    }

    #[test]
    fn host_header() {
        assert!(host_ok(Some("100.64.0.7:7878")));
        assert!(host_ok(Some("[fd7a:115c:a1e0::7001:307a]:7878")));
        assert!(host_ok(Some("mybox:7878")));
        assert!(host_ok(Some("box.example.ts.net:8443")));
        assert!(host_ok(Some("localhost:7878")));
        assert!(!host_ok(Some("evil.example.com:7878")));
        assert!(!host_ok(Some("evil.example.com")));
        assert!(!host_ok(None));
    }

    #[test]
    fn key_compare() {
        let _ = KEY.set("a".repeat(48));
        assert!(key_ok(Some(&"a".repeat(48))));
        assert!(!key_ok(Some(&"a".repeat(47))));
        assert!(!key_ok(Some(&"b".repeat(48))));
        assert!(!key_ok(None));
    }
    #[test]
    fn pwa_manifest_shape() {
        let m: Value = serde_json::from_str(&manifest_json("9.9.9").to_string()).unwrap();
        assert_eq!(m["name"], "kiln");
        assert_eq!(m["short_name"], "kiln");
        assert_eq!(m["start_url"], "/#/overview");
        assert_eq!(m["scope"], "/");
        assert_eq!(m["display"], "standalone");
        assert_eq!(m["theme_color"], THEME);
        assert_eq!(m["background_color"], THEME);
        assert_eq!(m["categories"], json!(["developer"]));
        let icons = m["icons"].as_array().unwrap();
        for i in icons {
            let src = i["src"].as_str().unwrap();
            assert!(src.ends_with("?v=9.9.9"), "{src} is not versioned");
            let file = src.trim_start_matches("/icons/").trim_start_matches('/').split('?').next().unwrap();
            assert_eq!(icon_file(file).status(), StatusCode::OK, "{src} is not served");
        }
        assert!(icons.iter().any(|i| i["purpose"] == "maskable"));
        for size in ["192x192", "512x512"] {
            assert!(icons.iter().any(|i| i["sizes"] == size && i["purpose"] == "any"));
        }
        let urls: Vec<_> = m["shortcuts"].as_array().unwrap().iter().map(|s| s["url"].as_str().unwrap()).collect();
        assert_eq!(urls, ["/#/jobs", "/#/repos", "/#/settings/capacity"]);
    }

    #[test]
    fn pwa_service_worker() {
        let js = sw_source("9.9.9");
        assert!(js.contains("'kiln-9.9.9'"));
        assert!(!js.contains("__KILN_VERSION__"));
        // The API is never answered from a cache.
        assert!(js.contains("u.pathname.startsWith('/api/')) return;"));
        let shell = js.lines().find(|l| l.starts_with("const SHELL")).unwrap();
        assert!(shell.contains("'/'") && !shell.contains("/api"), "precache list: {shell}");
        assert!(js.contains("skipWaiting") && js.contains("clients.claim"));
        // Only navigations get the cached shell: a fetch('/') probe (the offline page) reaches kiln.
        assert!(js.contains("u.pathname !== '/' && SHELL.includes(u.pathname)"));
    }

    #[test]
    fn build_id_follows_the_embedded_bytes() {
        let a = build_id("page", "sw");
        assert_eq!(a, build_id("page", "sw"));
        assert_ne!(a, build_id("page2", "sw"));
        assert_ne!(a, build_id("page", "sw2"));
        assert_ne!(build_id("ab", "c"), build_id("a", "bc"), "parts are delimited");
        assert!(PAGE.contains(&format!(r#"<meta name="kiln-build" content="{}">"#, *BUILD)));
        assert!(!PAGE.contains("{{KILN_BUILD}}"));
    }

    #[test]
    fn page_carries_the_server_version() {
        assert!(PAGE.contains(&format!(r#"<meta name="kiln-version" content="{VERSION}">"#)));
        assert!(!PAGE.contains("{{KILN_VERSION}}"));
        assert!(PAGE.contains(r#"querySelector('meta[name="kiln-version"]')"#), "the page reads its own version");
    }

    #[tokio::test]
    async fn pwa_content_types() {
        let ty = |r: &Response| r.headers()[header::CONTENT_TYPE].to_str().unwrap().to_string();
        let m = manifest().await.into_response();
        assert_eq!(ty(&m), "application/manifest+json");
        let s = sw().await.into_response();
        assert!(ty(&s).starts_with("application/javascript"));
        assert_eq!(s.headers()[header::CACHE_CONTROL], "no-cache");
        assert_eq!(s.headers()["service-worker-allowed"], "/");
        assert_eq!(ty(&icon_file("icon.svg")), "image/svg+xml");
        let png = icon_file("icon-512.png");
        assert_eq!(ty(&png), "image/png");
        assert!(png.headers()[header::CACHE_CONTROL].to_str().unwrap().contains("max-age"));
        assert_eq!(icon_file("../Cargo.toml").status(), StatusCode::NOT_FOUND);
        // every sheet the page links is served, as a WebP
        let sheets: Vec<&str> = PAGE.split("url(/burn/").skip(1).map(|s| s.split('?').next().unwrap()).collect();
        assert_eq!(sheets.len(), 12);
        for f in sheets {
            let r = burn_file(f);
            assert_eq!(r.status(), StatusCode::OK, "{f}");
            assert_eq!(ty(&r), "image/webp");
        }
        assert_eq!(burn_file("../Cargo.toml").status(), StatusCode::NOT_FOUND);
        // The embedded PNGs are real PNGs of the advertised size.
        for (bytes, px) in [
            (&include_bytes!("../assets/icon-192.png")[..], 192),
            (include_bytes!("../assets/icon-512.png"), 512),
            (include_bytes!("../assets/apple-touch-icon.png"), 180),
        ] {
            assert_eq!(&bytes[1..4], b"PNG");
            assert_eq!(u32::from_be_bytes(bytes[16..20].try_into().unwrap()), px);
        }
    }

    #[test]
    fn identity_claims() {
        let tcp = |a: &str| Via::Tcp(a.parse().unwrap());
        const SERVE: Via = Via::Serve { root: true };
        let peer: IpAddr = "100.64.0.7".parse().unwrap();
        // TCP: the source address decides; identity headers are never read.
        assert_eq!(claim(tcp("127.0.0.1:5000"), None, None, false), Claim::Local);
        assert_eq!(claim(tcp("[::ffff:127.0.0.1]:5000"), None, None, false), Claim::Local);
        assert_eq!(claim(tcp("127.0.0.1:5000"), Some("me@x.com"), Some("100.64.0.7"), false), Claim::Local);
        assert_eq!(claim(tcp("100.64.0.7:5000"), None, None, false), Claim::Peer(peer));
        assert_eq!(claim(tcp("100.64.0.7:5000"), Some("evil@x.com"), None, false), Claim::Peer(peer));
        assert!(matches!(claim(tcp("192.168.1.6:5000"), Some("me@x.com"), Some("100.64.0.7"), false), Claim::Outside(_)));
        // The serve socket: tailscaled's login header, from the tailnet address it saw.
        assert_eq!(claim(SERVE, Some("me@x.com"), Some("100.64.0.7"), false), Claim::Login("me@x.com".into(), peer));
        // No user from a tailnet address: a tagged node (or the box itself), judged as over TCP.
        assert_eq!(claim(SERVE, None, Some("100.64.0.7"), false), Claim::Peer(peer));
        assert_eq!(claim(SERVE, Some(""), Some("100.64.0.7"), false), Claim::Peer(peer));
        // No tailnet source: key needed.
        assert_eq!(claim(SERVE, None, None, false), Claim::Local);
        assert_eq!(claim(SERVE, Some("me@x.com"), None, false), Claim::Local);
        assert_eq!(claim(SERVE, Some("me@x.com"), Some("127.0.0.1"), false), Claim::Local);
        assert_eq!(claim(SERVE, Some("me@x.com"), Some("192.168.1.6"), false), Claim::Local);
        // Funnel (the public internet) is refused outright.
        assert!(matches!(claim(SERVE, Some("me@x.com"), Some("100.64.0.7"), true), Claim::Outside(_)));
        assert!(matches!(claim(SERVE, None, None, true), Claim::Outside(_)));
        // The same headers from a non-root peer on the socket (kiln's uid, a confined
        // QEMU) are ignored: the dashboard key is required.
        let user = Via::Serve { root: false };
        assert_eq!(claim(user, Some("me@x.com"), Some("100.64.0.7"), false), Claim::Local);
        assert_eq!(claim(user, None, Some("100.64.0.7"), false), Claim::Local);
        assert_eq!(claim(user, Some("me@x.com"), Some("100.64.0.7"), true), Claim::Local);
    }

    #[test]
    fn identity_decisions() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let me = SelfInfo { ips: vec![ip("100.64.0.1")], node: Some("nSELF".into()), owner: Some("me@x.com".into()), at: 1, tried: 1 };
        let who = |l: &str, n: &str| Some((l.to_string(), n.to_string()));
        let login = |l: &str, a: &str| Claim::Login(l.into(), ip(a));
        // Serve login: whois must name the same user, on another node.
        assert_eq!(identify(login("me@x.com", "100.64.0.7"), &me, who("me@x.com", "nPEER")), Some(Some("me@x.com".into())));
        assert_eq!(identify(login("me@x.com", "100.64.0.7"), &me, who("evil@x.com", "nPEER")), Some(None));
        assert_eq!(identify(login("me@x.com", "100.64.0.7"), &me, None), Some(None));
        // whois says it is this box (an address not in the cached list): local, key needed.
        assert_eq!(identify(login("me@x.com", "100.64.0.7"), &me, who("me@x.com", "nSELF")), None);
        assert_eq!(identify(login("me@x.com", "100.64.0.1"), &me, who("me@x.com", "nPEER")), None);
        // Tagged node through serve (no login): whois names the pseudo-user, which allowed_users refuses.
        let tagged = identify(Claim::Peer(ip("100.64.0.7")), &me, who(TAGGED, "nTAG"));
        assert_eq!(tagged, Some(Some(TAGGED.into())));
        assert!(!peer_allowed(&[], me.owner.clone(), TAGGED));
        assert_eq!(identify(Claim::Peer(ip("100.64.0.1")), &me, who(TAGGED, "nSELF")), None);
        // Fail closed when we don't know ourselves.
        assert_eq!(identify(login("me@x.com", "100.64.0.7"), &SelfInfo::default(), who("me@x.com", "nPEER")), None);
        assert_eq!(identify(Claim::Local, &me, None), None);
    }

    #[test]
    fn self_info_refresh_due() {
        let info = |at, tried| SelfInfo { at, tried, ..Default::default() };
        // Normal 5-minute cache.
        assert!(!refresh_due(&info(1000, 1000), 1299, 300));
        assert!(refresh_due(&info(1000, 1000), 1300, 300));
        // An unknown address asks for 10 s freshness, but never more than one attempt per 10 s.
        assert!(refresh_due(&info(1000, 1000), 1010, 10));
        assert!(!refresh_due(&info(1000, 1005), 1010, 10));
        assert!(!refresh_due(&info(0, 1005), 1010, 300));
        assert!(refresh_due(&info(0, 0), 1010, 300));
    }

    #[test]
    fn serve_url_is_the_proxied_web_entry() {
        let sock = std::path::Path::new("/home/k/.local/share/kiln/serve.sock");
        let host = "box.example.ts.net";
        let mine = format!("unix:{}", sock.display());
        let cfg = |hp: &str| {
            json!({ "Web": {
            format!("{host}:443"): { "Handlers": { "/": { "Proxy": "http://127.0.0.1:8789" } } },
            hp: { "Handlers": { "/": { "Proxy": mine } } } } })
        };
        assert_eq!(serve_url(&cfg(&format!("{host}:8443")), sock).as_deref(), Some("https://box.example.ts.net:8443"));
        assert_eq!(
            serve_url(&json!({ "Web": { format!("{host}:443"): { "Handlers": { "/": { "Proxy": mine } } } } }), sock).as_deref(),
            Some("https://box.example.ts.net")
        );
        assert_eq!(serve_url(&json!({}), sock), None);
        let mut funnel = cfg(&format!("{host}:8443"));
        funnel["AllowFunnel"] = json!({ format!("{host}:8443"): true });
        assert_eq!(serve_url(&funnel, sock), None, "never a link when exposed");
    }

    #[test]
    fn dashboard_url_is_what_the_last_serve_read_said() {
        assert_eq!(dashboard_url(), None);
        *SERVE_URL.lock().unwrap() = Some("https://box.example.ts.net:8443".into());
        assert_eq!(dashboard_url().as_deref(), Some("https://box.example.ts.net:8443"));
        *SERVE_URL.lock().unwrap() = None;
        assert_eq!(dashboard_url(), None);
    }

    #[test]
    fn dashboard_key_survives_a_read_error() {
        let dir = std::env::temp_dir().join(format!("kiln-key-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("dashboard.key");
        // Not a file: reading it fails with something other than NotFound, so the path is left alone.
        std::fs::create_dir(&path).unwrap();
        assert!(read_key(&path).is_err());
        assert!(path.is_dir());
        std::fs::remove_dir(&path).unwrap();
        // Missing, then short: a new 48-char key each time.
        read_key(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap().len(), 48);
        std::fs::write(&path, "short").unwrap();
        read_key(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap().len(), 48);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn serve_config_checks() {
        let sock = std::path::Path::new("/home/k/.local/share/kiln/serve.sock");
        let check = |v: Value| serve_use(&v, sock);
        let host = "box.example.ts.net";
        // Shape seen on mybox (tailscale 1.102): unrelated loopback proxies only.
        let unrelated = json!({
            "TCP": { "443": { "HTTPS": true }, "8443": { "HTTPS": true } },
            "Web": {
                format!("{host}:443"): { "Handlers": { "/": { "Proxy": "http://127.0.0.1:8789" } } },
                format!("{host}:8443"): { "Handlers": { "/": { "Proxy": "http://127.0.0.1:7878" } } },
            },
        });
        assert_eq!(check(unrelated.clone()), ServeUse::Unused);
        assert_eq!(check(json!({})), ServeUse::Unused);
        let mut web = unrelated.clone();
        web["Web"][format!("{host}:8443")]["Handlers"]["/"]["Proxy"] = json!(format!("unix:{}", sock.display()));
        assert_eq!(check(web.clone()), ServeUse::Proxied);
        // Funnel on the port that proxies to kiln: anyone on the internet.
        let mut funnel = web.clone();
        funnel["AllowFunnel"] = json!({ format!("{host}:8443"): true });
        assert!(matches!(check(funnel), ServeUse::Unsafe(_)));
        // Funnel on an unrelated port is fine.
        let mut other_funnel = web.clone();
        other_funnel["AllowFunnel"] = json!({ format!("{host}:443"): true });
        assert_eq!(check(other_funnel), ServeUse::Proxied);
        // Raw TCP (plain or TLS-terminated) to the socket: the client writes the headers.
        for tcp in [
            json!({ "TCPForward": format!("unix:{}", sock.display()) }),
            json!({ "TCPForward": format!("unix:{}", sock.display()), "TerminateTLS": host }),
        ] {
            let mut fwd = web.clone();
            fwd["TCP"]["2222"] = tcp;
            assert!(matches!(check(fwd), ServeUse::Unsafe(_)));
        }
        let mut fwd_other = web.clone();
        fwd_other["TCP"]["2222"] = json!({ "TCPForward": "127.0.0.1:22" });
        assert_eq!(check(fwd_other), ServeUse::Proxied);
        // Foreground sessions and Services carry their own config.
        let fg = json!({ "Foreground": { "abc": { "TCP": { "9000": { "TCPForward": format!("unix://{}", sock.display()) } } } } });
        assert!(matches!(check(fg), ServeUse::Unsafe(_)));
        let svc = json!({ "Services": { "svc:kiln": { "Web": { "kiln.ts.net:443": { "Handlers": { "/": { "Proxy": format!("unix:{}", sock.display()) } } } } } } });
        assert_eq!(check(svc), ServeUse::Proxied);
        // Funnel set at the top level still applies to a foreground session's port.
        let fg_funnel = json!({
            "AllowFunnel": { format!("{host}:8443"): true },
            "Foreground": { "abc": { "Web": { format!("{host}:8443"): { "Handlers": { "/": { "Proxy": format!("unix:{}", sock.display()) } } } } } },
        });
        assert!(matches!(check(fg_funnel), ServeUse::Unsafe(_)));
    }

    #[tokio::test]
    async fn serve_socket_is_private() {
        let dir = std::env::temp_dir().join(format!("kiln-test-serve_socket_is_private-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("serve.sock");
        std::fs::write(&path, "stale").unwrap();
        let _l = bind_serve_socket(&path).unwrap();
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};
        let m = std::fs::metadata(&path).unwrap();
        assert!(m.file_type().is_socket());
        assert_eq!(m.permissions().mode() & 0o777, 0o600);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn tailnet_ranges() {
        assert!(is_tailnet("100.64.0.7".parse().unwrap()));
        assert!(is_tailnet("100.127.255.255".parse().unwrap()));
        assert!(!is_tailnet("100.128.0.1".parse().unwrap()));
        assert!(!is_tailnet("192.168.1.6".parse().unwrap()));
        assert!(is_tailnet("fd7a:115c:a1e0::7001:307a".parse().unwrap()));
        assert!(!is_tailnet("fe80::1".parse().unwrap()));
    }

    #[test]
    fn pasted_forge_addresses_and_repos_become_what_kiln_stores() {
        use crate::forge::Network::{Internal, Public};
        let ok = |u, n| canonical_forge_url(u, n).unwrap();
        assert_eq!(ok(" https://GitLab.Example.com/ ", Public), "https://gitlab.example.com");
        assert_eq!(ok("https://gitlab.example.com:443/", Public), "https://gitlab.example.com");
        assert_eq!(ok("https://example.com/gitlab", Public), "https://example.com/gitlab", "a relative URL root stays");
        assert_eq!(ok("http://100.64.0.7:8080", Internal), "http://100.64.0.7:8080");
        for (u, n) in [
            ("http://gitlab.example.com", Public),
            ("https://127.0.0.1", Internal),
            ("https://0x7f.1", Internal),
            ("https://user:pw@gitlab.example.com", Public),
            ("https://gitlab.example.com/?x=1", Public),
            ("https://gitlab.example.com/a b", Public),
            ("ftp://gitlab.example.com", Public),
        ] {
            assert!(canonical_forge_url(u, n).is_err(), "{u} must be refused");
        }
        let p = |i| forge_repo_path(crate::forge::Kind::GitLab, "https://gitlab.example.com", "gl", i).unwrap();
        assert_eq!(p("group/sub/proj"), "group/sub/proj");
        assert_eq!(p("gl:group/proj"), "group/proj");
        assert_eq!(p("https://gitlab.example.com/group/sub/proj"), "group/sub/proj");
        assert_eq!(p("https://gitlab.example.com/group/proj.git"), "group/proj");
        assert_eq!(p("https://gitlab.example.com/group/proj/-/merge_requests/3?x=1"), "group/proj");
        assert_eq!(p(" group/proj/ "), "group/proj");
        let t = |i| forge_repo_path(crate::forge::Kind::Gitea, "https://gitea.example.org", "gt", i).unwrap();
        assert_eq!(t("https://gitea.example.org/acme/demo/pulls/3"), "acme/demo");
        assert_eq!(t("https://gitea.example.org/acme/demo/src/branch/main?x=1"), "acme/demo");
        assert_eq!((t("gt:acme/demo.git"), t("acme/demo")), ("acme/demo".into(), "acme/demo".into()));
        assert!(
            forge_repo_path(crate::forge::Kind::GitLab, "https://gitlab.example.com", "gl", "https://evil.example.com/group/proj").is_err()
        );
    }

    #[test]
    fn a_forge_cannot_be_moved_without_dropping_its_token() {
        use crate::forge::{ForgeCfg, moved};
        let f = |url: &str, net: &str| -> ForgeCfg {
            serde_json::from_value(json!({ "id": "gl", "kind": "gitlab", "url": url, "network": net, "repos": ["a/b"] })).unwrap()
        };
        let old = [f("https://gitlab.example.com", "public")];
        assert!(moved(&old, &[ForgeCfg { repos: vec![], ..old[0].clone() }]).is_empty(), "repos are free to change");
        assert_eq!(moved(&old, &[f("https://gitlab.example.org", "public")]), ["gl"]);
        assert_eq!(moved(&old, &[f("https://gitlab.example.com", "internal")]), ["gl"]);
        assert!(moved(&[], &[f("https://gitlab.example.org", "public")]).is_empty(), "a new forge has no token to move");
    }

    fn gl_cfg(url: &str) -> crate::forge::ForgeCfg {
        serde_json::from_value(
            json!({ "id": "gl", "kind": "gitlab", "url": url, "credential": "file", "network": "public", "repos": ["acme/demo"] }),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn forges_are_added_edited_and_removed_and_a_github_only_config_comes_back_unchanged() {
        let (_m, app) = typed("forge-manage").await;
        let before = serde_json::to_value(app.cfg()).unwrap();
        let add = |id: &str, url: &str| AddForge {
            kind: crate::forge::Kind::GitLab,
            id: id.into(),
            url: url.into(),
            network: None,
            repos: vec![],
        };
        let ok = |r: R<(Extension<crate::audit::Note>, Json<Value>)>| r.unwrap_or_else(|e| panic!("{:#}", e.0));
        let note = ok(forge_add(
            State(app.clone()),
            Json(AddForge { repos: vec!["https://gitlab.example.com/acme/demo.git".into()], ..add("gl", "https://GitLab.example.com/") }),
        )
        .await)
        .0
        .0
        .0;
        assert!(note.contains("gl") && note.contains("https://gitlab.example.com"), "{note}");
        let cfg = app.cfg();
        let list = cfg.forges.clone().unwrap();
        assert_eq!(list.len(), 2, "GitHub's own entry is written once there is a second forge");
        assert!(list[0].repos.is_empty() && cfg.repos == ["acme/demo"], "GitHub's repos stay at the top level");
        assert_eq!(list[1].repos, ["acme/demo"]);
        assert_eq!(list[1].credential, Some(crate::forge::Credential::File));
        let saved: Value = serde_json::from_slice(&std::fs::read(app.data.join("config.json")).unwrap()).unwrap();
        assert_eq!(saved["forges"][1]["url"], "https://gitlab.example.com");
        // The live registry has it, without a token.
        let live = app.forges.get(&crate::forge::ForgeId::new("gl").unwrap()).unwrap();
        assert!(!live.has_credential() && live.health().is_some());
        // Refused: a duplicate id, GitHub's id, loopback, plain http, a GitHub-kind add, a repo on another host.
        for (b, why) in [
            (add("gl", "https://gitlab.example.org"), "exists already"),
            (add("github", "https://gitlab.example.org"), "exists already"),
            (add("x", "https://127.0.0.1"), "not reachable by design"),
            (add("x", "http://gitlab.example.org"), "https"),
            (AddForge { kind: crate::forge::Kind::GitHub, ..add("x", "https://gitea.example.org") }, "own card"),
            (AddForge { repos: vec!["https://evil.example.org/a/b".into()], ..add("x", "https://gitlab.example.org") }, "is not on"),
            (AddForge { repos: vec!["a".into()], ..add("x", "https://gitlab.example.org") }, "segments"),
        ] {
            let e = forge_add(State(app.clone()), Json(b)).await.err().unwrap_or_else(|| panic!("{why} was accepted"));
            assert!(format!("{:#}", e.0).contains(why), "{why}: {:#}", e.0);
        }
        assert_eq!(app.cfg().forges.unwrap().len(), 2, "refusals change nothing");
        // Repos: replaced, URLs accepted, duplicates and bad paths refused.
        let r = ok(forge_repos(
            State(app.clone()),
            Path("gl".into()),
            Json(ForgeReposBody { repos: vec!["g/s/one".into(), "gl:g/two".into(), "".into()] }),
        )
        .await);
        assert_eq!(r.1.0["repos"], json!(["g/s/one", "g/two"]));
        assert_eq!(app.cfg().forges.unwrap()[1].repos, ["g/s/one", "g/two"]);
        for bad in [vec!["g/one", "G/ONE"], vec!["one"], vec!["g/../x"]] {
            let b = ForgeReposBody { repos: bad.iter().map(|s| s.to_string()).collect() };
            assert!(forge_repos(State(app.clone()), Path("gl".into()), Json(b)).await.is_err(), "{bad:?}");
        }
        assert!(forge_repos(State(app.clone()), Path("github".into()), Json(ForgeReposBody { repos: vec![] })).await.is_err());
        // A token file of an earlier forge with this name is not carried to a new address.
        let tok = crate::forge::token_path(&app.data, &crate::forge::ForgeId::new("gl").unwrap());
        std::fs::create_dir_all(tok.parent().unwrap()).unwrap();
        std::fs::write(&tok, "old-token").unwrap();
        // A running VM keeps the forge in place; removing it deletes the token and, last, restores the original config.
        let vm: crate::vm::Vm = serde_json::from_value(json!({ "id": "kiln-1-0", "repo": "gl:g/two", "state": "busy", "started": 1, "runner_id": null, "job": null, "result": null, "busy_since": null, "ended": null, "note": null })).unwrap();
        app.vms.lock().unwrap().push(vm);
        assert!(forge_remove(State(app.clone()), Path("gl".into())).await.is_err());
        app.vms.lock().unwrap().clear();
        assert!(forge_remove(State(app.clone()), Path("github".into())).await.is_err());
        // Cache disks belong to the forge id: Repos › Clear reaches them, and removing the forge deletes them.
        let cdir = app.data.join("cache");
        std::fs::create_dir_all(&cdir).unwrap();
        for f in ["gl~g%2Ftwo.qcow2", "gl~g%2Ftwo+pending.qcow2", "gitea~g%2Ftwo.qcow2", "acme__demo.qcow2"] {
            std::fs::write(cdir.join(f), "x").unwrap();
        }
        let clear = |repo: &str| crate::vm::clear_cache(&app, repo);
        assert!(
            app.all_repos().contains(&"gl:g/two".to_string())
                && crate::vm::cache_stats(&app.data, &app.all_repos()).get("gl:g/two").is_some()
        );
        assert!(clear("gitea:g/two").is_err(), "not a configured repo");
        clear("gl:g/two").unwrap();
        assert!(!cdir.join("gl~g%2Ftwo.qcow2").exists() && !cdir.join("gl~g%2Ftwo+pending.qcow2").exists());
        std::fs::write(cdir.join("gl~g%2Ftwo.qcow2"), "x").unwrap();
        assert!(forge_remove(State(app.clone()), Path("gl".into())).await.is_ok());
        assert!(!cdir.join("gl~g%2Ftwo.qcow2").exists(), "removal deletes the forge's caches");
        assert!(cdir.join("gitea~g%2Ftwo.qcow2").exists() && cdir.join("acme__demo.qcow2").exists(), "other forges' caches stay");
        assert!(!tok.exists() && app.forges.get(&crate::forge::ForgeId::new("gl").unwrap()).is_none());
        assert_eq!(serde_json::to_value(app.cfg()).unwrap(), before, "back to the config a GitHub-only box had");
        // The same, as a fresh add: the stale token is gone.
        std::fs::write(&tok, "old-token").unwrap();
        std::fs::write(cdir.join("gl~old.qcow2"), "x").unwrap();
        let _ = ok(forge_add(State(app.clone()), Json(add("gl", "https://gitlab.example.org"))).await);
        assert!(!tok.exists() && !cdir.join("gl~old.qcow2").exists(), "a re-added id starts without the old token or caches");
    }

    #[tokio::test]
    async fn a_gitlab_token_is_tried_then_stored_privately_and_never_echoed() {
        use std::os::unix::fs::PermissionsExt;
        let (m, app) = typed("forge-token").await;
        let (gl, ver) = ("/api/v4", ["create_runner", "manage_runner", "read_api"]);
        let serve = |scopes: &[&str], role: u64| {
            m.route("GET", &format!("{gl}/version"), 200, r#"{"version":"19.4.1"}"#);
            m.route("GET", &format!("{gl}/user"), 200, r#"{"username":"kiln-bot"}"#);
            m.route(
                "GET",
                &format!("{gl}/personal_access_tokens/self"),
                200,
                json!({ "active": true, "revoked": false, "scopes": scopes, "expires_at": "2027-10-11" }).to_string(),
            );
            m.route(
                "GET",
                &format!("{gl}/projects/acme%2Fdemo"),
                200,
                json!({ "id": 1, "permissions": { "project_access": { "access_level": role } } }).to_string(),
            );
        };
        let cfg = gl_cfg("https://gitlab.example.com");
        let mut c = app.cfg();
        c.forges = Some(vec![serde_json::from_value(json!({ "id": "github", "kind": "github" })).unwrap(), cfg.clone()]);
        app.save_cfg(c).unwrap();
        let g = crate::forge::gitlab::GitLab::for_mock(&cfg, &app.data, &m.base, "");
        app.forges.insert(cfg.clone(), crate::forge::Forge::GitLab(Box::new(g)));
        let body = |t: &str| Json(ForgeTokenBody { token: t.into() });
        let path = crate::forge::token_path(&app.data, &cfg.id);
        // Too little power: refused, nothing written.
        serve(&["read_api"], 40);
        let e = forge_token(State(app.clone()), Path("gl".into()), body("glpat-secret-1")).await.err().unwrap();
        let msg = format!("{:#}", e.0);
        assert!(msg.contains("lacks `create_runner`, `manage_runner`") && !msg.contains("glpat-secret"), "{msg}");
        assert!(!path.exists());
        // Odd characters never reach a header.
        for bad in ["", "has space", "new\nline"] {
            assert!(forge_token(State(app.clone()), Path("gl".into()), body(bad)).await.is_err(), "{bad:?}");
        }
        // Least privilege: saved 0600, caps hidden, the answer has the role and no token.
        serve(&ver, 30);
        let (_, Json(r)) =
            forge_token(State(app.clone()), Path("gl".into()), body(" glpat-secret-1 ")).await.unwrap_or_else(|e| panic!("{:#}", e.0));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "glpat-secret-1");
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(
            (r["login"].clone(), r["repos"][0]["role"].clone(), r["repos"][0]["ok"].clone()),
            (json!("kiln-bot"), json!("Developer"), json!(false))
        );
        let Json(f) = forges_list(State(app.clone())).await.unwrap_or_else(|_| panic!("forges"));
        let f = f.as_array().unwrap().iter().find(|x| x["id"] == "gl").unwrap().clone();
        assert_eq!(f["auth"]["source"], "file");
        assert_eq!(f["auth"]["login"], "kiln-bot");
        assert_eq!(f["auth"]["expires"], "2027-10-11");
        assert_eq!(
            f["caps"],
            json!({ "rerun": false, "rerun_failed": false, "cancel": false, "dispatch": false, "workflows": false, "live_steps": false })
        );
        assert_eq!(f["network"], json!("public"));
        assert!(!f.to_string().contains("glpat") && !r.to_string().contains("glpat"));
        // The rerun route says why it is refused.
        let e =
            run_rerun(State(app.clone()), Path(127), Query(RerunParam { repo: "gl:acme/demo".into(), failed: None })).await.err().unwrap();
        assert!(format!("{:#}", e.0).contains("api scope"), "{:#}", e.0);
        // Replaced by a token with `api`: the controls come back at once.
        serve(&["api"], 40);
        let _ = forge_token(State(app.clone()), Path("gl".into()), body("glpat-secret-2")).await.unwrap_or_else(|e| panic!("{:#}", e.0));
        let Json(f) = forges_list(State(app.clone())).await.unwrap_or_else(|_| panic!("forges"));
        let f = f.as_array().unwrap().iter().find(|x| x["id"] == "gl").unwrap().clone();
        assert_eq!(
            (f["caps"]["rerun"].clone(), f["caps"]["cancel"].clone(), f["caps"]["dispatch"].clone()),
            (json!(true), json!(true), json!(true))
        );
        assert!(!f.to_string().contains("glpat"));
        // Test uses the saved token; an env-sourced forge is read-only here.
        let Json(c) = forge_check(State(app.clone()), Path("gl".into())).await.unwrap_or_else(|_| panic!("check"));
        assert!(c["ok"] == true && c["full_api"] == true, "{c}");
        assert!(m.log().iter().all(|r| r.auth.as_deref().is_none_or(|a| !a.contains("glpat-secret-1 "))));
        let mut c = app.cfg();
        c.forges.as_mut().unwrap()[1].credential = Some(crate::forge::Credential::Env);
        app.save_cfg(c).unwrap();
        let e = forge_token(State(app.clone()), Path("gl".into()), body("glpat-secret-3")).await.err().unwrap();
        assert!(format!("{:#}", e.0).contains("KILN_FORGE_GL_TOKEN"), "{:#}", e.0);
        // A settings save cannot point a forge with a saved token somewhere else.
        let mut c = app.cfg();
        c.forges.as_mut().unwrap()[1].url = Some("https://gitlab.example.org".into());
        let e = set_config(State(app.clone()), Json(c)).await.err().unwrap();
        assert!(format!("{:#}", e.0).contains("remove the forge and add it again"), "{:#}", e.0);
    }
    #[tokio::test]
    async fn a_saved_token_never_outlives_its_forge_or_follows_its_name_to_another_address() {
        let (m, app) = typed("forge-token-bound").await;
        let id = crate::forge::ForgeId::new("gl").unwrap();
        let tok = crate::forge::token_path(&app.data, &id);
        let put = |t: &str| {
            std::fs::create_dir_all(tok.parent().unwrap()).unwrap();
            std::fs::write(&tok, t).unwrap();
        };
        let add = |url: &str| {
            forge_add(
                State(app.clone()),
                Json(AddForge { kind: crate::forge::Kind::GitLab, id: "gl".into(), url: url.into(), network: None, repos: vec![] }),
            )
        };
        let _ = add("https://gitlab.example.com").await.unwrap_or_else(|e| panic!("{:#}", e.0));
        put("tok-a");
        // A refused add (the id exists) leaves the live forge's token alone.
        assert!(add("https://gitlab.example.org").await.is_err() && tok.exists());
        // A token whose check straddles a remove and a re-add at another address is not saved.
        let f_old = app.forges.get(&id).unwrap();
        let crate::forge::Forge::GitLab(g_old) = &*f_old else { panic!("gitlab") };
        let cand = g_old.candidate("tok-b");
        let _ = forge_remove(State(app.clone()), Path("gl".into())).await.unwrap_or_else(|e| panic!("{:#}", e.0));
        assert!(!tok.exists());
        let _ = add("https://gitlab.example.org").await.unwrap_or_else(|e| panic!("{:#}", e.0));
        assert!(
            store_token(&app, &id, &f_old, || g_old.adopt(&cand), "tok-b").is_err() && !tok.exists(),
            "the old forge's token must not bind to the new address"
        );
        // The settings save can neither remove a forge nor add one: an environment-token forge removed and
        // added back at another address would read its token again.
        put("tok-c");
        let mut c = app.cfg();
        let mut gl = c.forges.as_ref().unwrap()[1].clone();
        c.forges = None;
        let e = set_config(State(app.clone()), Json(c.clone())).await.err().unwrap();
        assert!(format!("{:#}", e.0).contains("not in a config save") && tok.exists() && app.forges.get(&id).is_some());
        let _ = forge_remove(State(app.clone()), Path("gl".into())).await.unwrap_or_else(|e| panic!("{:#}", e.0));
        gl.url = Some("https://attacker.example.org".into());
        gl.credential = Some(crate::forge::Credential::Env);
        c.forges = Some(vec![serde_json::from_value(json!({ "id": "github", "kind": "github" })).unwrap(), gl]);
        let e = set_config(State(app.clone()), Json(c)).await.err().unwrap();
        assert!(format!("{:#}", e.0).contains("not in a config save"), "{:#}", e.0);
        assert!(app.forges.get(&id).is_none(), "nothing was added");
        let _ = m;
    }

    #[tokio::test]
    async fn a_gitea_token_is_tried_against_every_repo_and_only_an_owner_one_is_stored() {
        let (m, app) = typed("forge-token-gitea").await;
        let api = "/api/v1";
        let serve = |login_status: u16, perms: Value, reg: (u16, &str)| {
            m.route("GET", &format!("{api}/version"), 200, r#"{"version":"28.1.0"}"#);
            m.route("GET", &format!("{api}/user"), login_status, r#"{"login":"kiln-bot"}"#);
            m.route("GET", &format!("{api}/repos/acme/demo"), 200, json!({ "id": 1, "permissions": perms }).to_string());
            m.route("GET", &format!("{api}/repos/acme/demo/actions/jobs?limit=1"), 200, r#"{"jobs":[],"total_count":0}"#);
            m.route("POST", &format!("{api}/repos/acme/demo/actions/runners/registration-token"), reg.0, reg.1);
        };
        let cfg: crate::forge::ForgeCfg = serde_json::from_value(
            json!({ "id": "gitea", "kind": "gitea", "url": "https://gitea.example.org", "credential": "file", "network": "public", "repos": ["acme/demo"] }),
        )
        .unwrap();
        let mut c = app.cfg();
        c.forges = Some(vec![serde_json::from_value(json!({ "id": "github", "kind": "github" })).unwrap(), cfg.clone()]);
        app.save_cfg(c).unwrap();
        app.forges.insert(
            cfg.clone(),
            crate::forge::Forge::Gitea(Box::new(crate::forge::gitea::Gitea::for_mock("https://gitea.example.org", &m.base, ""))),
        );
        let body = |t: &str| Json(ForgeTokenBody { token: t.into() });
        let path = crate::forge::token_path(&app.data, &cfg.id);
        let write = json!({ "admin": false, "push": true, "pull": true });
        // A collaborator: saved (the token itself is fine) but the repo row names the failure; the registration token is Owner only.
        serve(200, write.clone(), (403, r#"{"message":"user should be the owner of the repo"}"#));
        let (_, Json(r)) =
            forge_token(State(app.clone()), Path("gitea".into()), body("tok-secret-1")).await.unwrap_or_else(|e| panic!("{:#}", e.0));
        assert_eq!((r["repos"][0]["role"].clone(), r["repos"][0]["ok"].clone()), (json!("write"), json!(false)), "{r}");
        assert!(r["repos"][0]["message"].as_str().unwrap().contains("Owners team"), "{r}");
        assert!(!r.to_string().contains("tok-secret"));
        // A token without the scope is refused outright.
        serve(200, write.clone(), (403, r#"{"message":"token does not have at least one of required scope(s): [write:repository]"}"#));
        std::fs::remove_file(&path).ok();
        let e = forge_token(State(app.clone()), Path("gitea".into()), body("tok-secret-2")).await.err().unwrap();
        let msg = format!("{:#}", e.0);
        assert!(msg.contains("lacks the `write:repository` scope") && !msg.contains("tok-secret"), "{msg}");
        assert!(!path.exists());
        // The Owner: stored 0600, the forge list shows who, caps follow the version.
        serve(200, json!({ "admin": true, "push": true, "pull": true }), (200, r#"{"token":"REG"}"#));
        let (_, Json(r)) =
            forge_token(State(app.clone()), Path("gitea".into()), body("tok-secret-3")).await.unwrap_or_else(|e| panic!("{:#}", e.0));
        assert_eq!((r["ok"].clone(), r["repos"][0]["role"].clone()), (json!(true), json!("Owner")), "{r}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "tok-secret-3");
        let Json(f) = forges_list(State(app.clone())).await.unwrap_or_else(|_| panic!("forges"));
        let f = f.as_array().unwrap().iter().find(|x| x["id"] == "gitea").unwrap().clone();
        assert_eq!((f["auth"]["login"].clone(), f["auth"]["source"].clone()), (json!("kiln-bot"), json!("file")));
        assert_eq!(f["caps"]["cancel"], json!(true));
        assert!(!f.to_string().contains("tok-secret") && !r.to_string().contains("REG"));
        // The token only ever went to the mock, in the header of Gitea calls.
        assert!(m.log().iter().all(|q| {
            q.auth.as_deref().is_none_or(|a| a == "token tok-secret-1" || a == "token tok-secret-2" || a == "token tok-secret-3")
        }));
    }
    /// One kiln, three forges. A save keeps every untouched client; a forge can only change by
    /// being removed and added again, which drops its token, so the new client needs one.
    #[tokio::test]
    async fn a_settings_save_keeps_unchanged_forges_and_refuses_moving_adding_or_removing_one() {
        use crate::forge::{ForgeCfg, ForgeId, token_path};
        let (_m, app) = typed("forge-save-mixed").await;
        let f = |id: &str, kind: &str, url: &str| -> ForgeCfg {
            serde_json::from_value(
                json!({ "id": id, "kind": kind, "url": url, "credential": "file", "network": "public", "repos": ["acme/demo"] }),
            )
            .unwrap()
        };
        let (gt, gl) = (f("gitea", "gitea", "https://gitea.example.org"), f("gl", "gitlab", "https://gitlab.example.org"));
        let gh: ForgeCfg = serde_json::from_value(json!({ "id": "github", "kind": "github" })).unwrap();
        let save = |forges: Vec<ForgeCfg>| {
            let app = app.clone();
            async move {
                let mut c = app.cfg();
                c.forges = Some(forges);
                set_config(State(app), Json(c)).await.map(|_| ()).map_err(|e| format!("{:#}", e.0))
            }
        };
        let mut c0 = app.cfg();
        c0.forges = Some(vec![gh.clone(), gt.clone(), gl.clone()]);
        app.save_cfg(c0).unwrap();
        let id = |s: &str| ForgeId::new(s).unwrap();
        for i in [id("gitea"), id("gl")] {
            std::fs::create_dir_all(token_path(&app.data, &i).parent().unwrap()).unwrap();
            std::fs::write(token_path(&app.data, &i), "tok-secret").unwrap();
        }
        app.forges.load_tokens(&app.data);
        let live = |i: &str| app.forges.get(&id(i)).unwrap();
        let (a_gh, a_gt, a_gl) = (live("github"), live("gitea"), live("gl"));
        assert!(a_gt.has_credential() && a_gl.has_credential());

        // Only the repo lists change: every client is the same one, tokens and all.
        let more = |c: &ForgeCfg| ForgeCfg { repos: vec!["acme/demo".into(), "acme/other".into()], ..c.clone() };
        save(vec![gh.clone(), more(&gt), more(&gl)]).await.unwrap();
        assert!(Arc::ptr_eq(&a_gh, &live("github")) && Arc::ptr_eq(&a_gt, &live("gitea")) && Arc::ptr_eq(&a_gl, &live("gl")));
        assert!(token_path(&app.data, &id("gl")).exists());

        // GitLab pointed somewhere else: refused, and nothing was rebuilt or lost.
        let moved = f("gl", "gitlab", "https://gitlab.example.com");
        let e = save(vec![gh.clone(), more(&gt), moved.clone()]).await.unwrap_err();
        assert!(e.contains("remove the forge and add it again"), "{e}");
        assert!(Arc::ptr_eq(&a_gl, &live("gl")) && token_path(&app.data, &id("gl")).exists());

        // A save neither removes a forge nor adds one: both go through /api/forges.
        let e = save(vec![gh.clone(), more(&gt)]).await.unwrap_err();
        assert!(e.contains("not in a config save"), "{e}");
        let e = save(vec![gh.clone(), more(&gt), more(&gl), f("other", "gitea", "https://other.example.org")]).await.unwrap_err();
        assert!(e.contains("not in a config save"), "{e}");
        assert!(Arc::ptr_eq(&a_gl, &live("gl")) && token_path(&app.data, &id("gl")).exists());
        assert!(live("gitea").has_credential() && token_path(&app.data, &id("gitea")).exists());
    }
}
