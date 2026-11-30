//! `social-poster serve`: a local web UI over the same pipeline as the CLI,
//! plus the queue scheduler running in the background.
//!
//! Anyone who can call this API can post to your accounts, so it:
//! - listens on 127.0.0.1 only,
//! - requires a random token generated at startup (passed in the URL
//!   fragment, which browsers never send to servers or put in logs),
//! - rejects requests whose Host isn't localhost, which blocks DNS rebinding.

use crate::{
    config::Config,
    pipeline,
    platforms::{self, Platform},
    post::Post,
    queue::{self, QueuedPost},
};
use anyhow::{Context, Result};
use axum::{
    extract::{DefaultBodyLimit, Multipart, Request, State},
    http::{header, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use chrono::{DateTime, Utc};
use reqwest::Client;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::Mutex;

const MAX_UPLOAD_BYTES: usize = 200 * 1024 * 1024;

pub struct Settings {
    pub cfg: Config,
    pub http: Client,
    pub queue: queue::Options,
    pub port: u16,
    /// `None` turns the background scheduler off.
    pub interval: Option<Duration>,
    pub media_dir: PathBuf,
    pub config_path: PathBuf,
}

struct App {
    cfg: Config,
    http: Client,
    queue: queue::Options,
    port: u16,
    token: String,
    media_dir: PathBuf,
    config_path: PathBuf,
    scheduler: bool,
    /// Serializes queue appends so two at once can't both pass the duplicate-id check.
    append_lock: Mutex<()>,
}

type Shared = Arc<App>;

pub async fn run(s: Settings) -> Result<()> {
    std::fs::create_dir_all(&s.media_dir)
        .with_context(|| format!("creating {}", s.media_dir.display()))?;

    let app: Shared = Arc::new(App {
        cfg: s.cfg,
        http: s.http,
        queue: s.queue,
        port: s.port,
        token: random_hex(16)?,
        media_dir: s.media_dir,
        config_path: s.config_path,
        scheduler: s.interval.is_some(),
        append_lock: Mutex::new(()),
    });

    if let Some(interval) = s.interval {
        tokio::spawn(scheduler(app.clone(), interval));
    }

    let api = Router::new()
        .route("/api/status", get(status))
        .route("/api/validate", post(validate))
        .route("/api/post", post(publish))
        .route("/api/schedule", post(schedule))
        .route("/api/queue", get(queue_list))
        .route("/api/upload", post(upload))
        .layer(DefaultBodyLimit::max(MAX_UPLOAD_BYTES))
        .route_layer(middleware::from_fn_with_state(app.clone(), authorize));
    let router = Router::new()
        .route("/", get(index))
        .merge(api)
        .with_state(app.clone());

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", app.port))
        .await
        .with_context(|| format!("listening on 127.0.0.1:{}", app.port))?;
    println!(
        "social-poster UI: http://127.0.0.1:{}/#{}",
        app.port, app.token
    );
    if app.scheduler {
        println!(
            "scheduler: publishing due posts from {}",
            app.queue.queue.display()
        );
    }
    axum::serve(listener, router)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}

async fn scheduler(app: Shared, interval: Duration) {
    loop {
        if let Err(e) = queue::run_once(&app.cfg, &app.http, &app.queue).await {
            eprintln!("queue pass failed: {e:#}");
        }
        tokio::time::sleep(interval).await;
    }
}

async fn authorize(State(app): State<Shared>, req: Request, next: Next) -> Response {
    let host_ok = req
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|h| {
            h == format!("127.0.0.1:{}", app.port) || h == format!("localhost:{}", app.port)
        });
    let token_ok = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .is_some_and(|t| constant_time_eq(t.as_bytes(), app.token.as_bytes()));
    if !host_ok || !token_ok {
        return ApiError(
            StatusCode::UNAUTHORIZED,
            "missing or wrong token: open the exact URL printed by `social-poster serve`".into(),
        )
        .into_response();
    }
    next.run(req).await
}

async fn index() -> impl IntoResponse {
    (
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::X_FRAME_OPTIONS, "DENY"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        Html(include_str!("ui.html")),
    )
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
    #[serde(default)]
    text: String,
    title: Option<String>,
    link: Option<String>,
    #[serde(default)]
    media: Vec<String>,
    #[serde(default)]
    to: Vec<String>,
    /// Only for scheduling.
    at: Option<DateTime<Utc>>,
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
        let post = Post::new(
            None,
            self.text.clone(),
            self.title.clone(),
            self.link.clone(),
            &self.media,
        )
        .map_err(|e| vec![format!("{e:#}")])?;
        let problems = pipeline::problems(&targets, &post);
        if problems.is_empty() {
            Ok((targets, post))
        } else {
            Err(problems)
        }
    }
}

async fn status(State(app): State<Shared>) -> Json<Value> {
    let configured: Vec<_> = platforms::configured(&app.cfg)
        .iter()
        .map(|p| p.name())
        .collect();
    let disabled: Vec<_> = app
        .cfg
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
    }))
}

async fn validate(State(app): State<Shared>, Json(draft): Json<Draft>) -> Json<Value> {
    let preview = Post::new(None, draft.text.clone(), None, draft.link.clone(), &[])
        .map(|p| p.text_with_link())
        .unwrap_or_default();
    match draft.check(&app.cfg) {
        Ok((targets, _)) => {
            let names: Vec<_> = targets.iter().map(|p| p.name()).collect();
            Json(json!({ "ok": true, "targets": names, "problems": [], "preview": preview }))
        }
        Err(problems) => Json(json!({ "ok": false, "problems": problems, "preview": preview })),
    }
}

async fn publish(State(app): State<Shared>, Json(draft): Json<Draft>) -> ApiResult {
    let (targets, post) = draft
        .check(&app.cfg)
        .map_err(|p| ApiError(StatusCode::BAD_REQUEST, p.join("\n")))?;
    let outcomes = pipeline::publish(&app.http, &targets, &post, app.queue.attempts).await;
    let rows: Vec<_> = outcomes.iter().map(pipeline::Outcome::to_json).collect();
    Ok(Json(Value::from(rows)))
}

async fn schedule(State(app): State<Shared>, Json(draft): Json<Draft>) -> ApiResult {
    // Checked now so a broken post is caught while you're still looking at it.
    draft
        .check(&app.cfg)
        .map_err(|p| ApiError(StatusCode::BAD_REQUEST, p.join("\n")))?;

    let _guard = app.append_lock.lock().await;
    let id = format!(
        "ui-{}-{}",
        Utc::now().format("%Y%m%d-%H%M%S"),
        random_hex(2)?
    );
    let item = QueuedPost {
        id: id.clone(),
        at: draft.at,
        to: draft.to,
        text: draft.text.trim().to_string(),
        title: draft.title.filter(|t| !t.trim().is_empty()),
        link: draft.link.filter(|l| !l.trim().is_empty()),
        media: draft.media,
    };
    queue::append(&app.queue.queue, &item)?;
    Ok(Json(json!({ "id": id, "scheduler": app.scheduler })))
}

async fn queue_list(State(app): State<Shared>) -> ApiResult {
    Ok(Json(queue::snapshot(&app.queue)?))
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

fn random_hex(len: usize) -> Result<String> {
    let mut buf = vec![0u8; len];
    getrandom::getrandom(&mut buf).map_err(|e| anyhow::anyhow!("no system randomness: {e}"))?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}
