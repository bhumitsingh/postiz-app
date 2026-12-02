//! `social-poster serve`: a local web UI over the same pipeline as the CLI,
//! plus the queue scheduler running in the background.
//!
//! Anyone who can call this API can post to your accounts, so it:
//! - listens on 127.0.0.1 by default,
//! - requires a random token generated at startup (passed in the URL
//!   fragment, which browsers never send to servers or put in logs), or a
//!   password from `SOCIAL_POSTER_PASSWORD`, typed into a login form,
//! - rejects requests whose Host isn't localhost or a name given with
//!   `--public-host`, which blocks DNS rebinding,
//! - slows down guessing: after too many wrong passwords in a minute, every
//!   request is refused until the minute is over.

use crate::{
    config::{self, Config},
    pipeline,
    platforms::{self, Ctx, Platform},
    post::{Content, Post},
    queue::{self, QueuedPost},
};
use anyhow::{Context, Result};
use axum::{
    extract::{DefaultBodyLimit, Multipart, Path, Request, State},
    http::{header, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, RwLock},
    time::{Duration, SystemTime},
};
use tokio::sync::Mutex;

const MAX_UPLOAD_BYTES: usize = 500 * 1024 * 1024;

pub struct Settings {
    pub cfg: Config,
    pub ctx: Ctx,
    pub queue: queue::Options,
    pub listen: SocketAddr,
    /// `None` turns the background scheduler off.
    pub interval: Option<Duration>,
    pub media_dir: PathBuf,
    pub config_path: PathBuf,
    /// A fixed password instead of a token printed at each start.
    pub password: Option<String>,
    /// Host names it's reached by besides localhost, behind a proxy.
    pub public_hosts: Vec<String>,
}

/// The shortest `SOCIAL_POSTER_PASSWORD` accepted: long enough that guessing
/// at [`MAX_FAILURES_PER_MINUTE`] can't get anywhere.
const MIN_PASSWORD_LEN: usize = 20;
const MAX_FAILURES_PER_MINUTE: u32 = 30;

struct App {
    /// The config and the file time it was read at; reloaded when the file changes.
    cfg: RwLock<(Arc<Config>, Option<SystemTime>)>,
    config_path: PathBuf,
    ctx: Ctx,
    queue: queue::Options,
    port: u16,
    token: String,
    /// The token came from `SOCIAL_POSTER_PASSWORD`, so it's never printed.
    password: bool,
    public_hosts: Vec<String>,
    /// Wrong tokens in the current minute: when it started, and how many.
    failures: std::sync::Mutex<(std::time::Instant, u32)>,
    media_dir: PathBuf,
    scheduler: bool,
    /// Guards the queue and state files: held by the scheduler while it reads
    /// or writes them, and by every change the UI makes.
    queue_lock: Mutex<()>,
    /// Held while the UI edits the config file, so two saves can't interleave.
    config_lock: Mutex<()>,
}

type Shared = Arc<App>;

impl App {
    /// The current config, re-read if the file changed since last time. A
    /// broken edit keeps the previous config running and logs why.
    fn config(&self) -> Arc<Config> {
        self.load_config(false)
    }

    /// `force` reloads even when the file time looks unchanged, right after
    /// the UI saved it (some file systems only keep whole seconds).
    fn load_config(&self, force: bool) -> Arc<Config> {
        let modified = std::fs::metadata(&self.config_path)
            .and_then(|m| m.modified())
            .ok();
        if !force {
            let current = self.cfg.read().unwrap_or_else(|e| e.into_inner());
            if current.1 == modified {
                return current.0.clone();
            }
        }
        let mut current = self.cfg.write().unwrap_or_else(|e| e.into_inner());
        match config::load_or_empty(&self.config_path) {
            Ok(cfg) => {
                println!("reloaded {}", self.config_path.display());
                *current = (Arc::new(cfg), modified);
            }
            Err(e) => {
                eprintln!(
                    "{} changed but wasn't reloaded: {e:#}",
                    self.config_path.display()
                );
                current.1 = modified;
            }
        }
        current.0.clone()
    }
}

pub async fn run(s: Settings) -> Result<()> {
    std::fs::create_dir_all(&s.media_dir)
        .with_context(|| format!("creating {}", s.media_dir.display()))?;
    if let Some(password) = &s.password {
        if password.chars().count() < MIN_PASSWORD_LEN {
            anyhow::bail!("SOCIAL_POSTER_PASSWORD must be at least {MIN_PASSWORD_LEN} characters");
        }
    }
    if !s.public_hosts.is_empty() && s.password.is_none() {
        anyhow::bail!(
            "--public-host makes the UI reachable from other machines: set SOCIAL_POSTER_PASSWORD \
             ({MIN_PASSWORD_LEN}+ characters) so only you can log in"
        );
    }
    if !s.listen.ip().is_loopback() && s.public_hosts.is_empty() {
        eprintln!(
            "warning: listening on {}. Anyone who can reach it and has the token can post as you; \
             only expose it to this machine (e.g. docker -p 127.0.0.1:{port}:{port}).",
            s.listen,
            port = s.listen.port()
        );
    }

    let modified = std::fs::metadata(&s.config_path)
        .and_then(|m| m.modified())
        .ok();
    let app: Shared = Arc::new(App {
        cfg: RwLock::new((Arc::new(s.cfg), modified)),
        config_path: s.config_path,
        ctx: s.ctx,
        queue: s.queue,
        port: s.listen.port(),
        password: s.password.is_some(),
        token: match s.password {
            Some(p) => p,
            None => random_hex(16)?,
        },
        public_hosts: s
            .public_hosts
            .iter()
            .map(|h| h.to_ascii_lowercase())
            .collect(),
        failures: std::sync::Mutex::new((std::time::Instant::now(), 0)),
        media_dir: s.media_dir,
        scheduler: s.interval.is_some(),
        queue_lock: Mutex::new(()),
        config_lock: Mutex::new(()),
    });

    if let Some(interval) = s.interval {
        tokio::spawn(scheduler(app.clone(), interval));
    }

    let api = Router::new()
        .route("/api/status", get(status))
        .route("/api/verify", post(verify))
        .route("/api/validate", post(validate))
        .route("/api/post", post(publish))
        .route("/api/schedule", post(schedule))
        .route("/api/queue", get(queue_list))
        .route("/api/queue/delete", post(queue_delete))
        .route("/api/queue/retry", post(queue_retry))
        .route("/api/upload", post(upload))
        .route("/api/accounts", get(accounts))
        .route("/api/accounts/save", post(accounts_save))
        .route("/api/accounts/remove", post(accounts_remove))
        .layer(DefaultBodyLimit::max(MAX_UPLOAD_BYTES))
        .route_layer(middleware::from_fn_with_state(app.clone(), authorize));
    let router = Router::new()
        .route("/", get(index))
        .route("/logos/{file}", get(logo))
        .merge(api)
        .with_state(app.clone());

    let listener = tokio::net::TcpListener::bind(s.listen)
        .await
        .with_context(|| format!("listening on {}", s.listen))?;
    if app.password {
        println!(
            "social-poster UI: http://127.0.0.1:{}/ (log in with SOCIAL_POSTER_PASSWORD)",
            app.port
        );
        for host in &app.public_hosts {
            println!("also served as https://{host}/");
        }
    } else {
        println!(
            "social-poster UI: http://127.0.0.1:{}/#{}",
            app.port, app.token
        );
    }
    if app.scheduler {
        println!(
            "scheduler: publishing due posts from {}",
            app.queue.queue.display()
        );
    }
    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown())
        .await?;
    Ok(())
}

async fn scheduler(app: Shared, interval: Duration) {
    loop {
        let cfg = app.config();
        if let Err(e) = queue::run_once(&cfg, &app.ctx, &app.queue, &app.queue_lock).await {
            eprintln!("queue pass failed: {e:#}");
        }
        tokio::time::sleep(interval).await;
    }
}

/// Ctrl-C, or SIGTERM from `docker stop` and systemd.
async fn shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

async fn authorize(State(app): State<Shared>, req: Request, next: Next) -> Response {
    let host_ok = req
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|h| is_local_host(h) || is_public_host(h, &app.public_hosts));
    {
        let mut failures = app.failures.lock().unwrap_or_else(|e| e.into_inner());
        if failures.0.elapsed() > Duration::from_secs(60) {
            *failures = (std::time::Instant::now(), 0);
        }
        if failures.1 >= MAX_FAILURES_PER_MINUTE {
            return ApiError(
                StatusCode::TOO_MANY_REQUESTS,
                "too many wrong passwords: try again in a minute".into(),
            )
            .into_response();
        }
    }
    let token_ok = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .is_some_and(|t| constant_time_eq(t.as_bytes(), app.token.as_bytes()));
    if !host_ok || !token_ok {
        if host_ok {
            app.failures.lock().unwrap_or_else(|e| e.into_inner()).1 += 1;
        }
        let hint = if app.password {
            "wrong password"
        } else {
            "missing or wrong token: open the exact URL printed by `social-poster serve`"
        };
        return ApiError(StatusCode::UNAUTHORIZED, hint.into()).into_response();
    }
    next.run(req).await
}

/// The page's only script and styles are inline; it may only talk to this
/// server, and images (previews of media URLs) may load from anywhere.
const CSP: &str = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; \
                   img-src http: https: blob:; connect-src 'self'; form-action 'none'; \
                   frame-ancestors 'none'; base-uri 'none'";

async fn index() -> impl IntoResponse {
    (
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::X_FRAME_OPTIONS, "DENY"),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::CONTENT_SECURITY_POLICY, CSP),
        ],
        Html(include_str!("ui.html")),
    )
}

/// Platform logos for the UI, built into the binary so it stays one file.
const LOGOS: &[(&str, &[u8])] = &[
    ("x.png", include_bytes!("logos/x.png")),
    ("facebook.png", include_bytes!("logos/facebook.png")),
    ("instagram.png", include_bytes!("logos/instagram.png")),
    ("reddit.png", include_bytes!("logos/reddit.png")),
    ("discord.png", include_bytes!("logos/discord.png")),
    ("telegram.png", include_bytes!("logos/telegram.png")),
    ("mastodon.png", include_bytes!("logos/mastodon.png")),
    ("bluesky.png", include_bytes!("logos/bluesky.png")),
    ("linkedin.png", include_bytes!("logos/linkedin.png")),
];

async fn logo(Path(file): Path<String>) -> Response {
    match LOGOS.iter().find(|(name, _)| *name == file) {
        Some((_, bytes)) => (
            [
                (header::CONTENT_TYPE, "image/png"),
                (header::CACHE_CONTROL, "public, max-age=86400"),
            ],
            *bytes,
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        ApiError(StatusCode::BAD_REQUEST, format!("{e:#}"))
    }
}

type ApiResult = std::result::Result<Json<Value>, ApiError>;

#[derive(Deserialize)]
struct Draft {
    #[serde(flatten)]
    content: Content,
    #[serde(default)]
    to: Vec<String>,
    /// Only for scheduling.
    at: Option<DateTime<Utc>>,
    /// Only for scheduling: the id of the queued post this replaces.
    edit: Option<String>,
}

/// The platforms a draft goes to and the post itself, once it's valid.
type Ready = (Vec<Box<dyn Platform>>, Post);

impl Draft {
    /// The targets and the post, or every reason it can't go out.
    fn check(&self, cfg: &Config) -> std::result::Result<Ready, Vec<String>> {
        // For the CLI an empty list means "all"; in the UI it means nothing was
        // picked, which must never turn into posting everywhere.
        if self.to.is_empty() {
            return Err(vec!["pick at least one platform".into()]);
        }
        let targets = platforms::select(cfg, &self.to).map_err(|e| vec![format!("{e:#}")])?;
        let post = Post::new(None, &self.content).map_err(|e| vec![format!("{e:#}")])?;
        let problems = pipeline::problems(&targets, &post);
        if problems.is_empty() {
            Ok((targets, post))
        } else {
            Err(problems)
        }
    }
}

fn bad_request(problems: Vec<String>) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, problems.join("\n"))
}

async fn status(State(app): State<Shared>) -> Json<Value> {
    let cfg = app.config();
    let configured: Vec<_> = platforms::configured(&cfg)
        .iter()
        .map(|p| p.name())
        .collect();
    let disabled: Vec<_> = cfg
        .disabled
        .iter()
        .map(|(name, reason)| json!({ "name": name, "reason": reason }))
        .collect();
    Json(json!({
        "configured": configured,
        "disabled": disabled,
        "config": app.config_path.display().to_string(),
        "queue": app.queue.queue.display().to_string(),
        "scheduler": app.scheduler,
        "notify": cfg.notify.is_some(),
    }))
}

#[derive(Deserialize)]
struct VerifyRequest {
    /// Empty means every configured platform.
    #[serde(default)]
    platforms: Vec<String>,
}

async fn verify(State(app): State<Shared>, Json(req): Json<VerifyRequest>) -> Json<Value> {
    let cfg = app.config();
    let targets: Vec<_> = platforms::configured(&cfg)
        .into_iter()
        .filter(|p| req.platforms.is_empty() || req.platforms.iter().any(|n| n == p.name()))
        .collect();
    let rows: Vec<_> = pipeline::verify(&app.ctx, &targets)
        .await
        .into_iter()
        .map(|(platform, result)| match result {
            Ok(account) => json!({ "platform": platform, "ok": true, "account": account }),
            Err(e) => json!({ "platform": platform, "ok": false, "error": format!("{e:#}") }),
        })
        .collect();
    Json(Value::from(rows))
}

async fn validate(State(app): State<Shared>, Json(draft): Json<Draft>) -> Json<Value> {
    let cfg = app.config();
    // Per platform: exactly what it will get (thread parts, overrides and
    // links included) and why it would refuse the post, if it would.
    let targets = if draft.to.is_empty() {
        Vec::new()
    } else {
        platforms::select(&cfg, &draft.to).unwrap_or_default()
    };
    let platforms: serde_json::Map<String, Value> = match Post::new(None, &draft.content) {
        Ok(post) => targets
            .iter()
            .map(|p| {
                let problem = p.validate(&post).err().map(|e| format!("{e:#}"));
                let row = json!({ "preview": p.preview(&post), "problem": problem });
                (p.name().to_string(), row)
            })
            .collect(),
        Err(_) => Default::default(),
    };
    match draft.check(&cfg) {
        Ok((targets, _)) => {
            let names: Vec<_> = targets.iter().map(|p| p.name()).collect();
            Json(json!({ "ok": true, "targets": names, "problems": [], "platforms": platforms }))
        }
        Err(problems) => Json(json!({ "ok": false, "problems": problems, "platforms": platforms })),
    }
}

async fn publish(State(app): State<Shared>, Json(draft): Json<Draft>) -> ApiResult {
    let cfg = app.config();
    let (targets, post) = draft.check(&cfg).map_err(bad_request)?;
    let outcomes = pipeline::publish(&app.ctx, &targets, &post, app.queue.attempts).await;
    let rows: Vec<_> = outcomes.iter().map(pipeline::Outcome::to_json).collect();
    Ok(Json(Value::from(rows)))
}

async fn schedule(State(app): State<Shared>, Json(draft): Json<Draft>) -> ApiResult {
    // Checked now so a broken post is caught while you're still looking at it.
    draft.check(&app.config()).map_err(bad_request)?;

    let _guard = app.queue_lock.lock().await;
    let id = match &draft.edit {
        Some(id) => {
            if let Some(reason) = queue::blocker(&app.queue, id, true)? {
                return Err(ApiError(
                    StatusCode::CONFLICT,
                    format!("can't edit '{id}': {reason}"),
                ));
            }
            id.clone()
        }
        None => format!(
            "ui-{}-{}",
            Utc::now().format("%Y%m%d-%H%M%S"),
            random_hex(2)?
        ),
    };
    let item = QueuedPost::new(id.clone(), draft.at, draft.to, draft.content);
    if draft.edit.is_some() {
        queue::replace(&app.queue.queue, &item)?;
    } else {
        queue::append(&app.queue.queue, &item)?;
    }
    Ok(Json(json!({ "id": id, "scheduler": app.scheduler })))
}

async fn queue_list(State(app): State<Shared>) -> ApiResult {
    Ok(Json(queue::snapshot(&app.queue)?))
}

#[derive(Deserialize)]
struct QueueAction {
    id: String,
}

async fn queue_delete(State(app): State<Shared>, Json(action): Json<QueueAction>) -> ApiResult {
    let _guard = app.queue_lock.lock().await;
    if let Some(reason) = queue::blocker(&app.queue, &action.id, false)? {
        return Err(ApiError(
            StatusCode::CONFLICT,
            format!("can't delete '{}': {reason}", action.id),
        ));
    }
    if !queue::remove(&app.queue.queue, &action.id)? {
        return Err(ApiError(
            StatusCode::NOT_FOUND,
            format!("no queued post '{}'", action.id),
        ));
    }
    queue::forget(&app.queue, &action.id)?;
    Ok(Json(json!({ "deleted": action.id })))
}

async fn queue_retry(State(app): State<Shared>, Json(action): Json<QueueAction>) -> ApiResult {
    let _guard = app.queue_lock.lock().await;
    let platforms = queue::retry(&app.queue, &action.id)?;
    Ok(Json(
        json!({ "retrying": platforms, "scheduler": app.scheduler }),
    ))
}

async fn upload(State(app): State<Shared>, mut form: Multipart) -> ApiResult {
    let field = form
        .next_field()
        .await
        .map_err(|e| ApiError(StatusCode::BAD_REQUEST, e.body_text()))?
        .ok_or_else(|| ApiError(StatusCode::BAD_REQUEST, "no file in the upload".into()))?;

    // The stored name is generated: only the extension of the original is kept.
    let ext: String = field
        .file_name()
        .and_then(|n| n.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()))
        .filter(|e| !e.is_empty() && e.len() <= 5 && e.chars().all(|c| c.is_ascii_alphanumeric()))
        .ok_or_else(|| {
            ApiError(
                StatusCode::BAD_REQUEST,
                "the file needs an extension like .jpg or .mp4".into(),
            )
        })?;
    let mime = mime_guess::from_ext(&ext).first_raw().unwrap_or("");
    if !mime.starts_with("image/") && !mime.starts_with("video/") {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            format!(".{ext} isn't an image or video"),
        ));
    }

    let bytes = field
        .bytes()
        .await
        .map_err(|e| ApiError(StatusCode::BAD_REQUEST, e.body_text()))?;
    let path = app.media_dir.join(format!("{}.{ext}", random_hex(8)?));
    tokio::fs::write(&path, &bytes)
        .await
        .with_context(|| format!("saving {}", path.display()))?;
    Ok(Json(
        json!({ "path": path.display().to_string(), "bytes": bytes.len() }),
    ))
}

/// Every editable config section: what it needs, how to get it, what's
/// saved (secrets only as "set") and whether it's in use.
async fn accounts(State(app): State<Shared>) -> ApiResult {
    let cfg = app.config();
    let mut stored = config::stored(&app.config_path)?;
    let sections: Vec<_> = config::SECTIONS
        .iter()
        .map(|s| {
            let disabled = cfg.disabled.iter().find(|(n, _)| n == s.name);
            let state = match (stored.contains_key(s.name), disabled) {
                (false, _) => "missing",
                (true, Some(_)) => "disabled",
                (true, None) => "active",
            };
            json!({
                "section": s,
                "platform": platforms::ALL.contains(&s.name),
                "state": state,
                "reason": disabled.map(|(_, r)| r),
                "stored": stored.remove(s.name).unwrap_or_default(),
            })
        })
        .collect();
    Ok(Json(json!({
        "file": app.config_path.display().to_string(),
        "sections": sections,
    })))
}

#[derive(Deserialize)]
struct AccountChange {
    section: String,
    #[serde(default)]
    set: BTreeMap<String, String>,
    #[serde(default)]
    unset: Vec<String>,
}

async fn accounts_save(State(app): State<Shared>, Json(change): Json<AccountChange>) -> ApiResult {
    // Tokens renewed for the old credentials aren't used with new ones: see
    // `tokens::OAuth::source`.
    let section = config::section(&change.section)?;
    {
        let _guard = app.config_lock.lock().await;
        config::save_section(&app.config_path, section.name, &change.set, &change.unset)?;
    }
    let cfg = app.load_config(true);
    let reason = cfg
        .disabled
        .iter()
        .find(|(n, _)| n == section.name)
        .map(|(_, r)| r.clone());
    Ok(Json(json!({ "saved": section.name, "disabled": reason })))
}

#[derive(Deserialize)]
struct SectionRef {
    section: String,
}

async fn accounts_remove(State(app): State<Shared>, Json(req): Json<SectionRef>) -> ApiResult {
    let removed = {
        let _guard = app.config_lock.lock().await;
        config::remove_section(&app.config_path, &req.section)?
    };
    if !removed {
        return Err(ApiError(
            StatusCode::NOT_FOUND,
            format!("'{}' isn't in the config", req.section),
        ));
    }
    app.load_config(true);
    Ok(Json(json!({ "removed": req.section })))
}

/// Only the hostname is checked, not the port, so the UI still works behind
/// a port mapping (docker -p 127.0.0.1:9000:8787). Any non-local name, as
/// used by DNS rebinding, is refused.
fn is_local_host(host: &str) -> bool {
    let name = match host.rsplit_once(':') {
        Some((name, port)) if port.chars().all(|c| c.is_ascii_digit()) => name,
        _ => host,
    };
    matches!(name, "127.0.0.1" | "localhost" | "[::1]")
}

/// A name from `--public-host`, with or without a port.
fn is_public_host(host: &str, allowed: &[String]) -> bool {
    let name = match host.rsplit_once(':') {
        Some((name, port)) if port.chars().all(|c| c.is_ascii_digit()) => name,
        _ => host,
    };
    allowed.iter().any(|a| a.eq_ignore_ascii_case(name))
}

fn random_hex(len: usize) -> Result<String> {
    let mut buf = vec![0u8; len];
    getrandom::getrandom(&mut buf).map_err(|e| anyhow::anyhow!("no system randomness: {e}"))?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    #[test]
    fn host_check_allows_local_names_on_any_port() {
        for ok in [
            "127.0.0.1:8787",
            "localhost:9000",
            "[::1]:8787",
            "localhost",
        ] {
            assert!(super::is_local_host(ok), "{ok}");
        }
        for bad in [
            "evil.example:8787",
            "127.0.0.1.evil.example",
            "[::1]x",
            "localhost.evil:80",
        ] {
            assert!(!super::is_local_host(bad), "{bad}");
        }
    }

    #[test]
    fn public_hosts_match_exactly() {
        let allowed = vec!["box.tail1.ts.net".to_string()];
        assert!(super::is_public_host("box.tail1.ts.net", &allowed));
        assert!(super::is_public_host("BOX.tail1.ts.net:443", &allowed));
        assert!(!super::is_public_host(
            "box.tail1.ts.net.evil.example",
            &allowed
        ));
        assert!(!super::is_public_host("evil.example", &allowed));
        assert!(!super::is_public_host("box.tail1.ts.net", &[]));
    }
}
