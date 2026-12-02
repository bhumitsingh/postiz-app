//! Every platform against a local mock API: these check the exact requests a
//! publish sends (paths, auth, bodies, order), so a typo in a field name is
//! caught here instead of on a real account.

use crate::{
    config::*,
    pipeline,
    platforms::{self, Ctx, Platform},
    post::{Content, MediaSpec, Post},
    queue,
    tokens::Tokens,
};
use axum::{
    body::Bytes,
    extract::State,
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    Router,
};
use serde_json::{json, Value};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

#[derive(Clone)]
struct Seen {
    method: String,
    /// Path and query, as sent.
    target: String,
    headers: HeaderMap,
    body: String,
}

impl Seen {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
    }
}

#[derive(Clone)]
enum Reply {
    Json(Value),
    Raw(&'static str, &'static str),
}

#[derive(Clone)]
struct Route {
    method: &'static str,
    /// Exact path, a prefix ending in `*`, or a path-and-query prefix containing `?`.
    path: String,
    status: u16,
    reply: Reply,
    headers: Vec<(&'static str, &'static str)>,
    /// Only answers its first `limit` matches; later requests fall through.
    limit: Option<usize>,
    used: Arc<std::sync::atomic::AtomicUsize>,
}

fn route(method: &'static str, path: &str, reply: Value) -> Route {
    Route {
        method,
        path: path.to_string(),
        status: 200,
        reply: Reply::Json(reply),
        headers: Vec::new(),
        limit: None,
        used: Arc::default(),
    }
}

impl Route {
    fn status(mut self, status: u16) -> Self {
        self.status = status;
        self
    }
    fn header(mut self, name: &'static str, value: &'static str) -> Self {
        self.headers.push((name, value));
        self
    }
    fn once(mut self) -> Self {
        self.limit = Some(1);
        self
    }
    fn matches(&self, method: &str, uri: &Uri) -> bool {
        if self.method != method {
            return false;
        }
        let target = uri.path_and_query().map_or(uri.path(), |pq| pq.as_str());
        if self.path.contains('?') {
            target.starts_with(&self.path)
        } else if let Some(prefix) = self.path.strip_suffix('*') {
            uri.path().starts_with(prefix)
        } else {
            uri.path() == self.path
        }
    }
}

struct Mock {
    base: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Mock {
    async fn start(routes: Vec<Route>) -> Mock {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let state = (Arc::new(routes), seen.clone(), base.clone());
        let app = Router::new().fallback(handle).with_state(state);
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Mock { base, seen }
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    fn calls(&self, method: &str, path_start: &str) -> Vec<Seen> {
        self.seen()
            .into_iter()
            .filter(|s| s.method == method && s.target.starts_with(path_start))
            .collect()
    }
}

/// Routes, requests seen, and the server's own base URL (replaces `{base}` in replies).
type MockState = (Arc<Vec<Route>>, Arc<Mutex<Vec<Seen>>>, String);

async fn handle(
    State((routes, seen, base)): State<MockState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    seen.lock().unwrap().push(Seen {
        method: method.to_string(),
        target: uri
            .path_and_query()
            .map_or(uri.path().to_string(), |pq| pq.to_string()),
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    });
    let available = |r: &&Route| {
        r.limit
            .is_none_or(|limit| r.used.load(std::sync::atomic::Ordering::SeqCst) < limit)
    };
    let Some(r) = routes
        .iter()
        .filter(available)
        .find(|r| r.matches(method.as_str(), &uri))
    else {
        return (
            StatusCode::NOT_FOUND,
            axum::Json(json!({ "error": format!("no mock for {method} {uri}") })),
        )
            .into_response();
    };
    r.used.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let status = StatusCode::from_u16(r.status).unwrap();
    let mut resp = match &r.reply {
        Reply::Json(v) => {
            let body = v.to_string().replace("{base}", &base);
            (status, [("content-type", "application/json")], body).into_response()
        }
        Reply::Raw(content_type, body) => {
            (status, [("content-type", *content_type)], *body).into_response()
        }
    };
    for (name, value) in &r.headers {
        resp.headers_mut().insert(*name, value.parse().unwrap());
    }
    resp
}

/// A scratch directory for one test.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sp-mock-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn ctx(dir: &std::path::Path) -> Ctx {
    Ctx {
        http: reqwest::Client::builder().no_proxy().build().unwrap(),
        tokens: Arc::new(Tokens::new(dir.join("poster.tokens.json"))),
    }
}

fn file(dir: &std::path::Path, name: &str, len: usize) -> String {
    let path = dir.join(name);
    std::fs::write(&path, vec![7u8; len]).unwrap();
    path.display().to_string()
}

fn media(src: &str, alt: Option<&str>) -> MediaSpec {
    MediaSpec::Described {
        src: src.to_string(),
        alt: alt.map(str::to_string),
    }
}

fn cfg_with(f: impl FnOnce(&mut Config)) -> Config {
    let mut cfg = Config::default();
    f(&mut cfg);
    cfg
}

/// Validates like the CLI does, then publishes to the single configured platform.
async fn publish_one(
    cfg: &Config,
    ctx: &Ctx,
    content: &Content,
) -> anyhow::Result<platforms::Published> {
    let targets = platforms::configured(cfg);
    assert_eq!(targets.len(), 1);
    let post = Post::new(Some("key".into()), content)?;
    pipeline::validate(&targets, &post)?;
    targets[0].publish(ctx, &post).await
}

fn only(cfg: &Config) -> Box<dyn Platform> {
    platforms::configured(cfg).remove(0)
}

#[tokio::test]
async fn x_posts_images_with_alt_text_as_a_thread() {
    let dir = scratch("x");
    let mock = Mock::start(vec![
        route("POST", "/2/media/upload", json!({ "data": { "id": "m1" } })),
        route("POST", "/2/media/metadata", json!({})),
        route("POST", "/2/tweets", json!({ "data": { "id": "t1" } })),
    ])
    .await;
    let cfg = cfg_with(|c| {
        c.x = Some(XConfig {
            access_token: Some("tok".into()),
            refresh_token: None,
            client_id: None,
            client_secret: None,
            max_chars: None,
            api_base: Some(mock.base.clone()),
        })
    });
    let content = Content {
        text: "word ".repeat(80),
        media: vec![media(&file(&dir, "a.png", 10), Some("A red bike"))],
        thread: true,
        ..Default::default()
    };
    let published = publish_one(&cfg, &ctx(&dir), &content).await.unwrap();
    assert_eq!(
        published.url.as_deref(),
        Some("https://x.com/i/web/status/t1")
    );

    let upload = &mock.calls("POST", "/2/media/upload")[0];
    assert_eq!(upload.header("authorization"), "Bearer tok");
    assert!(upload.body.contains("tweet_image"));
    let alt = mock.calls("POST", "/2/media/metadata")[0].json();
    assert_eq!(alt["metadata"]["alt_text"]["text"], "A red bike");

    let tweets = mock.calls("POST", "/2/tweets");
    assert_eq!(tweets.len(), 2, "400 characters become a 2-part thread");
    assert_eq!(tweets[0].json()["media"]["media_ids"], json!(["m1"]));
    assert!(tweets[0].json()["reply"].is_null());
    assert_eq!(tweets[1].json()["reply"]["in_reply_to_tweet_id"], "t1");
    assert!(tweets[1].json()["media"].is_null());
    assert!(tweets[0].json()["text"].as_str().unwrap().ends_with(" 1/2"));
}

#[tokio::test]
async fn x_without_thread_mode_rejects_long_text_before_sending() {
    let dir = scratch("x-long");
    let mock = Mock::start(vec![]).await;
    let cfg = cfg_with(|c| {
        c.x = Some(XConfig {
            access_token: Some("tok".into()),
            refresh_token: None,
            client_id: None,
            client_secret: None,
            max_chars: None,
            api_base: Some(mock.base.clone()),
        })
    });
    let content = Content {
        text: "word ".repeat(80),
        ..Default::default()
    };
    let err = publish_one(&cfg, &ctx(&dir), &content).await.unwrap_err();
    assert!(format!("{err:#}").contains("the limit is 280"));
    assert!(mock.seen().is_empty());
}

#[tokio::test]
async fn x_refreshes_and_stores_rotating_tokens() {
    let dir = scratch("x-refresh");
    let mock = Mock::start(vec![
        route(
            "POST",
            "/2/oauth2/token",
            json!({ "access_token": "fresh", "refresh_token": "r2", "expires_in": 7200 }),
        ),
        route(
            "GET",
            "/2/users/me",
            json!({ "data": { "username": "me" } }),
        ),
    ])
    .await;
    let cfg = cfg_with(|c| {
        c.x = Some(XConfig {
            access_token: None,
            refresh_token: Some("r1".into()),
            client_id: Some("cid".into()),
            client_secret: Some("secret".into()),
            max_chars: None,
            api_base: Some(mock.base.clone()),
        })
    });
    let ctx = ctx(&dir);
    let x = only(&cfg);
    assert_eq!(x.verify(&ctx).await.unwrap(), "@me");
    assert_eq!(x.verify(&ctx).await.unwrap(), "@me");

    let refreshes = mock.calls("POST", "/2/oauth2/token");
    assert_eq!(
        refreshes.len(),
        1,
        "the stored token is reused until it expires"
    );
    assert!(refreshes[0].body.contains("grant_type=refresh_token"));
    assert!(refreshes[0].body.contains("refresh_token=r1"));
    assert!(refreshes[0].header("authorization").starts_with("Basic "));
    assert_eq!(
        mock.calls("GET", "/2/users/me")[0].header("authorization"),
        "Bearer fresh"
    );

    let saved: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("poster.tokens.json")).unwrap())
            .unwrap();
    assert_eq!(saved["x"]["refresh_token"], "r2");
}

#[tokio::test]
async fn x_uploads_video_in_chunks_and_waits_for_processing() {
    let dir = scratch("x-video");
    let mock = Mock::start(vec![
        route("POST", "/2/media/upload/initialize", json!({ "data": { "id": "v1" } })),
        route("POST", "/2/media/upload/v1/append", json!({})),
        route(
            "POST",
            "/2/media/upload/v1/finalize",
            json!({ "data": { "id": "v1", "processing_info": { "state": "pending", "check_after_secs": 1 } } }),
        ),
        route("GET", "/2/media/upload", json!({ "data": { "processing_info": { "state": "succeeded" } } })),
        route("POST", "/2/tweets", json!({ "data": { "id": "t9" } })),
    ])
    .await;
    let cfg = cfg_with(|c| {
        c.x = Some(XConfig {
            access_token: Some("tok".into()),
            refresh_token: None,
            client_id: None,
            client_secret: None,
            max_chars: None,
            api_base: Some(mock.base.clone()),
        })
    });
    let content = Content {
        text: "clip".into(),
        media: vec![media(&file(&dir, "clip.mp4", 2_500_000), None)],
        ..Default::default()
    };
    publish_one(&cfg, &ctx(&dir), &content).await.unwrap();

    let init = mock.calls("POST", "/2/media/upload/initialize")[0].json();
    assert_eq!(init["total_bytes"], 2_500_000);
    assert_eq!(init["media_category"], "tweet_video");
    let appends = mock.calls("POST", "/2/media/upload/v1/append");
    assert_eq!(appends.len(), 3);
    assert!(appends[2].body.contains("name=\"segment_index\"\r\n\r\n2"));
    assert!(
        mock.calls("GET", "/2/media/upload?command=STATUS&media_id=v1")
            .len()
            == 1
    );
    assert_eq!(
        mock.calls("POST", "/2/tweets")[0].json()["media"]["media_ids"],
        json!(["v1"])
    );
}

#[tokio::test]
async fn facebook_uploads_local_photos_and_posts_links() {
    let dir = scratch("fb");
    let mock = Mock::start(vec![
        route("POST", "/v25.0/page1/photos", json!({ "id": "p1" })),
        route(
            "POST",
            "/v25.0/page1/feed",
            json!({ "id": "f1", "permalink_url": "https://fb.example/f1" }),
        ),
    ])
    .await;
    let cfg = cfg_with(|c| {
        c.facebook = Some(FacebookConfig {
            page_id: "page1".into(),
            access_token: "pagetok".into(),
            graph_version: None,
            graph_base: Some(mock.base.clone()),
        })
    });
    let ctx = ctx(&dir);
    let with_photo = Content {
        text: "Launch".into(),
        media: vec![media(&file(&dir, "a.jpg", 10), None)],
        ..Default::default()
    };
    let published = publish_one(&cfg, &ctx, &with_photo).await.unwrap();
    assert_eq!(published.url.as_deref(), Some("https://fb.example/f1"));

    let photo = &mock.calls("POST", "/v25.0/page1/photos")[0];
    assert!(photo.target.contains("access_token=pagetok"));
    assert!(
        photo.body.contains("name=\"source\""),
        "a local file is uploaded, not linked"
    );
    assert!(photo.body.contains("name=\"published\"\r\n\r\nfalse"));
    let feed = mock.calls("POST", "/v25.0/page1/feed")[0].json();
    assert_eq!(feed["attached_media"], json!([{ "media_fbid": "p1" }]));

    let with_link = Content {
        text: "Read this".into(),
        link: Some("https://example.com/post".into()),
        ..Default::default()
    };
    publish_one(&cfg, &ctx, &with_link).await.unwrap();
    let feed = mock.calls("POST", "/v25.0/page1/feed")[1].json();
    assert_eq!(feed["link"], "https://example.com/post");
    assert_eq!(feed["message"], "Read this");
}

#[tokio::test]
async fn instagram_builds_a_carousel_and_publishes_it() {
    let dir = scratch("ig");
    let mock = Mock::start(vec![
        route("POST", "/v25.0/ig1/media", json!({ "id": "c1" })),
        route(
            "GET",
            "/v25.0/c1",
            json!({ "status_code": "FINISHED", "permalink": "https://ig.example/p/1" }),
        ),
        route("POST", "/v25.0/ig1/media_publish", json!({ "id": "c1" })),
    ])
    .await;
    let cfg = cfg_with(|c| {
        c.instagram = Some(InstagramConfig {
            user_id: "ig1".into(),
            access_token: "igtok".into(),
            graph_version: None,
            graph_base: Some(mock.base.clone()),
        })
    });
    let content = Content {
        text: "Two photos".into(),
        media: vec![
            media("https://cdn.example.com/1.jpg", None),
            media("https://cdn.example.com/2.jpg", None),
        ],
        ..Default::default()
    };
    let published = publish_one(&cfg, &ctx(&dir), &content).await.unwrap();
    assert_eq!(published.url.as_deref(), Some("https://ig.example/p/1"));

    let containers = mock.calls("POST", "/v25.0/ig1/media?");
    assert_eq!(containers.len(), 3);
    assert!(containers[0].body.contains("is_carousel_item=true"));
    assert!(containers[0]
        .body
        .contains("image_url=https%3A%2F%2Fcdn.example.com%2F1.jpg"));
    assert!(containers[2].body.contains("media_type=CAROUSEL"));
    assert!(containers[2].body.contains("children=c1%2Cc1"));
    assert!(mock.calls("POST", "/v25.0/ig1/media_publish")[0]
        .body
        .contains("creation_id=c1"));
}

#[tokio::test]
async fn reddit_submits_self_posts_and_reports_rejections() {
    let dir = scratch("reddit");
    let ok = Mock::start(vec![
        route("POST", "/api/v1/access_token", json!({ "access_token": "rt" })),
        route(
            "POST",
            "/api/submit",
            json!({ "json": { "errors": [], "data": { "name": "t3_abc", "url": "https://reddit.example/abc" } } }),
        ),
    ])
    .await;
    let reddit = |base: &str| {
        cfg_with(|c| {
            c.reddit = Some(RedditConfig {
                client_id: "cid".into(),
                client_secret: "cs".into(),
                username: "me".into(),
                password: "pw".into(),
                subreddit: "r/test".into(),
                user_agent: None,
                auth_base: Some(base.to_string()),
                api_base: Some(base.to_string()),
            })
        })
    };
    let content = Content {
        text: "Body".into(),
        title: Some("Title".into()),
        ..Default::default()
    };
    let published = publish_one(&reddit(&ok.base), &ctx(&dir), &content)
        .await
        .unwrap();
    assert_eq!(published.id, "t3_abc");
    let submit = &ok.calls("POST", "/api/submit")[0];
    assert_eq!(submit.header("authorization"), "Bearer rt");
    assert!(submit.header("user-agent").contains("(by /u/me)"));
    for field in ["kind=self", "sr=test", "title=Title", "text=Body"] {
        assert!(submit.body.contains(field), "{field} in {}", submit.body);
    }

    let rejecting = Mock::start(vec![
        route("POST", "/api/v1/access_token", json!({ "access_token": "rt" })),
        route("POST", "/api/submit", json!({ "json": { "errors": [["SUBREDDIT_NOEXIST", "that subreddit doesn't exist"]] } })),
    ])
    .await;
    let err = publish_one(&reddit(&rejecting.base), &ctx(&dir), &content)
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("SUBREDDIT_NOEXIST"));
}

#[tokio::test]
async fn discord_sends_files_with_descriptions_and_no_pings() {
    let dir = scratch("discord");
    let mock = Mock::start(vec![
        route(
            "POST",
            "/api/webhooks/1/secret",
            json!({ "id": "d1", "channel_id": "c9" }),
        ),
        route(
            "GET",
            "/api/webhooks/1/secret",
            json!({ "name": "Announcements" }),
        ),
    ])
    .await;
    let cfg = cfg_with(|c| {
        c.discord = Some(DiscordConfig {
            webhook_url: format!("{}/api/webhooks/1/secret", mock.base),
            username: None,
            guild_id: Some("g1".into()),
        })
    });
    let content = Content {
        text: "@everyone look".into(),
        title: Some("News".into()),
        media: vec![media(&file(&dir, "cat.png", 10), Some("A cat"))],
        ..Default::default()
    };
    let ctx = ctx(&dir);
    let published = publish_one(&cfg, &ctx, &content).await.unwrap();
    assert_eq!(
        published.url.as_deref(),
        Some("https://discord.com/channels/g1/c9/d1")
    );

    let call = &mock.calls("POST", "/api/webhooks/1/secret")[0];
    assert!(call.target.ends_with("?wait=true"));
    assert!(call.body.contains(r#""description":"A cat""#));
    assert!(call.body.contains(r#""allowed_mentions":{"parse":[]}"#));
    assert!(call.body.contains(r#"**News**\n@everyone look"#));
    assert!(call.body.contains("name=\"files[0]\""));
    assert_eq!(
        only(&cfg).verify(&ctx).await.unwrap(),
        "webhook \"Announcements\""
    );
}

#[tokio::test]
async fn telegram_sends_an_album_with_the_caption_on_the_first_item() {
    let dir = scratch("telegram");
    let mock = Mock::start(vec![
        route(
            "POST",
            "/botT0K/sendMediaGroup",
            json!({ "ok": true, "result": [{ "message_id": 5, "chat": { "username": "chan" } }, { "message_id": 6 }] }),
        ),
        route("GET", "/botT0K/getMe", json!({ "ok": true, "result": { "username": "poster_bot" } })),
        route("GET", "/botT0K/getChat", json!({ "ok": true, "result": { "title": "Launch channel" } })),
    ])
    .await;
    let cfg = cfg_with(|c| {
        c.telegram = Some(TelegramConfig {
            bot_token: "T0K".into(),
            chat_id: "@chan".into(),
            api_base: Some(mock.base.clone()),
        })
    });
    let content = Content {
        text: "Album".into(),
        media: vec![
            media(&file(&dir, "1.jpg", 10), None),
            media(&file(&dir, "2.mp4", 10), None),
        ],
        ..Default::default()
    };
    let ctx = ctx(&dir);
    let published = publish_one(&cfg, &ctx, &content).await.unwrap();
    assert_eq!(published.url.as_deref(), Some("https://t.me/chan/5"));

    let call = &mock.calls("POST", "/botT0K/sendMediaGroup")[0];
    assert!(call
        .body
        .contains(r#"{"caption":"Album","media":"attach://file0","type":"photo"}"#));
    assert!(call
        .body
        .contains(r#"{"media":"attach://file1","type":"video"}"#));
    assert_eq!(
        only(&cfg).verify(&ctx).await.unwrap(),
        "@poster_bot in Launch channel"
    );
}

#[tokio::test]
async fn mastodon_threads_with_alt_text_and_idempotency_keys() {
    let dir = scratch("mastodon");
    let mock = Mock::start(vec![
        route(
            "POST",
            "/api/v2/media",
            json!({ "id": "m1", "url": "https://m.example/m1.png" }),
        ),
        route(
            "POST",
            "/api/v1/statuses",
            json!({ "id": "s1", "url": "https://m.example/@me/s1" }),
        ),
    ])
    .await;
    let cfg = cfg_with(|c| {
        c.mastodon = Some(MastodonConfig {
            instance: format!("{}/", mock.base),
            access_token: "mtok".into(),
            visibility: Some("unlisted".into()),
            max_chars: None,
        })
    });
    let content = Content {
        text: "word ".repeat(150),
        media: vec![media(&file(&dir, "a.png", 10), Some("Chart of results"))],
        thread: true,
        ..Default::default()
    };
    publish_one(&cfg, &ctx(&dir), &content).await.unwrap();

    assert!(mock.calls("POST", "/api/v2/media")[0]
        .body
        .contains("Chart of results"));
    let statuses = mock.calls("POST", "/api/v1/statuses");
    assert_eq!(statuses.len(), 2);
    assert_eq!(statuses[0].json()["media_ids"], json!(["m1"]));
    assert_eq!(statuses[1].json()["in_reply_to_id"], "s1");
    assert_eq!(statuses[1].json()["visibility"], "unlisted");
    assert_eq!(statuses[0].header("idempotency-key"), "key-0");
    assert_eq!(statuses[1].header("idempotency-key"), "key-1");
}

fn bluesky_routes() -> Vec<Route> {
    vec![
        route(
            "POST",
            "/xrpc/com.atproto.server.createSession",
            json!({ "accessJwt": "jwt", "did": "did:plc:me", "handle": "me.bsky.social" }),
        ),
        route(
            "POST",
            "/xrpc/com.atproto.repo.uploadBlob",
            json!({ "blob": { "$type": "blob", "ref": { "$link": "b1" } } }),
        ),
        route(
            "POST",
            "/xrpc/com.atproto.repo.createRecord",
            json!({ "uri": "at://did:plc:me/app.bsky.feed.post/rk1", "cid": "cid1" }),
        ),
    ]
}

fn bluesky_cfg(base: &str) -> Config {
    cfg_with(|c| {
        c.bluesky = Some(BlueskyConfig {
            identifier: "me".into(),
            app_password: "app-pw".into(),
            service: Some(base.to_string()),
            video_service: Some(base.to_string()),
        })
    })
}

#[tokio::test]
async fn bluesky_posts_images_links_and_replies() {
    let dir = scratch("bluesky");
    let mock = Mock::start(bluesky_routes()).await;
    let content = Content {
        text: format!("{} see https://example.com/a", "word ".repeat(70)),
        media: vec![media(&file(&dir, "a.png", 10), Some("Team photo"))],
        thread: true,
        ..Default::default()
    };
    let published = publish_one(&bluesky_cfg(&mock.base), &ctx(&dir), &content)
        .await
        .unwrap();
    assert_eq!(
        published.url.as_deref(),
        Some("https://bsky.app/profile/me.bsky.social/post/rk1")
    );

    let records = mock.calls("POST", "/xrpc/com.atproto.repo.createRecord");
    assert_eq!(records.len(), 2);
    let first = &records[0].json()["record"];
    assert_eq!(first["embed"]["images"][0]["alt"], "Team photo");
    assert!(first["reply"].is_null());
    let second = &records[1].json()["record"];
    assert_eq!(
        second["reply"]["root"]["uri"],
        "at://did:plc:me/app.bsky.feed.post/rk1"
    );
    assert_eq!(second["reply"]["parent"]["cid"], "cid1");
    assert_eq!(
        second["facets"][0]["features"][0]["uri"],
        "https://example.com/a"
    );
    assert_eq!(records[0].header("authorization"), "Bearer jwt");
}

#[tokio::test]
async fn bluesky_builds_a_link_card_from_open_graph_tags() {
    let dir = scratch("bluesky-card");
    let mut routes = bluesky_routes();
    routes.push(Route {
        reply: Reply::Raw(
            "text/html",
            r#"<html><head><meta property="og:title" content="Launch day"><meta property="og:description" content="All the news"><meta property="og:image" content="/card.png"></head></html>"#,
        ),
        ..route("GET", "/article", Value::Null)
    });
    routes.push(Route {
        reply: Reply::Raw("image/png", "PNGDATA"),
        ..route("GET", "/card.png", Value::Null)
    });
    let mock = Mock::start(routes).await;
    let content = Content {
        text: "New post".into(),
        link: Some(format!("{}/article", mock.base)),
        ..Default::default()
    };
    publish_one(&bluesky_cfg(&mock.base), &ctx(&dir), &content)
        .await
        .unwrap();

    let record = &mock.calls("POST", "/xrpc/com.atproto.repo.createRecord")[0].json()["record"];
    let external = &record["embed"]["external"];
    assert_eq!(record["embed"]["$type"], "app.bsky.embed.external");
    assert_eq!(external["title"], "Launch day");
    assert_eq!(external["description"], "All the news");
    assert_eq!(external["thumb"]["ref"]["$link"], "b1");
    assert_eq!(
        mock.calls("POST", "/xrpc/com.atproto.repo.uploadBlob")[0].body,
        "PNGDATA"
    );
}

#[tokio::test]
async fn bluesky_uploads_video_through_the_video_service() {
    let dir = scratch("bluesky-video");
    let mut routes = bluesky_routes();
    routes.push(route(
        "GET",
        "/xrpc/com.atproto.server.getServiceAuth",
        json!({ "token": "svc" }),
    ));
    routes.push(route(
        "POST",
        "/xrpc/app.bsky.video.uploadVideo",
        json!({ "jobId": "j1", "state": "JOB_STATE_CREATED" }),
    ));
    routes.push(route(
        "GET",
        "/xrpc/app.bsky.video.getJobStatus",
        json!({ "jobStatus": { "state": "JOB_STATE_COMPLETED", "blob": { "ref": { "$link": "vid" } } } }),
    ));
    let mock = Mock::start(routes).await;
    let content = Content {
        text: "Watch".into(),
        media: vec![media(&file(&dir, "clip.mp4", 100), Some("A demo"))],
        ..Default::default()
    };
    publish_one(&bluesky_cfg(&mock.base), &ctx(&dir), &content)
        .await
        .unwrap();

    let auth = &mock.calls("GET", "/xrpc/com.atproto.server.getServiceAuth")[0];
    assert!(auth.target.contains("aud=did%3Aweb%3A127.0.0.1"));
    assert!(auth.target.contains("lxm=com.atproto.repo.uploadBlob"));
    let upload = &mock.calls("POST", "/xrpc/app.bsky.video.uploadVideo")[0];
    assert_eq!(upload.header("authorization"), "Bearer svc");
    assert!(upload.target.contains("did=did%3Aplc%3Ame"));
    let embed =
        &mock.calls("POST", "/xrpc/com.atproto.repo.createRecord")[0].json()["record"]["embed"];
    assert_eq!(embed["$type"], "app.bsky.embed.video");
    assert_eq!(embed["video"]["ref"]["$link"], "vid");
    assert_eq!(embed["alt"], "A demo");
}

fn linkedin_cfg(base: &str) -> Config {
    cfg_with(|c| {
        c.linkedin = Some(LinkedInConfig {
            access_token: Some("ltok".into()),
            author: "urn:li:person:me".into(),
            version: None,
            refresh_token: None,
            client_id: None,
            client_secret: None,
            api_base: Some(base.to_string()),
            token_url: None,
        })
    })
}

#[tokio::test]
async fn linkedin_posts_images_with_alt_text_and_escaped_text() {
    let dir = scratch("linkedin");
    let mock = Mock::start(vec![
        route(
            "POST",
            "/rest/images?action=initializeUpload",
            json!({ "value": { "uploadUrl": "{base}/upload/img1", "image": "urn:li:image:1" } }),
        ),
        route("PUT", "/upload/img1", json!({})).status(201),
        route("POST", "/rest/posts", json!({}))
            .status(201)
            .header("x-restli-id", "urn:li:share:9"),
    ])
    .await;
    let content = Content {
        text: "Hiring (remote) #rust".into(),
        media: vec![media(&file(&dir, "a.png", 10), Some("Our office"))],
        ..Default::default()
    };
    let published = publish_one(&linkedin_cfg(&mock.base), &ctx(&dir), &content)
        .await
        .unwrap();
    assert_eq!(
        published.url.as_deref(),
        Some("https://www.linkedin.com/feed/update/urn:li:share:9")
    );

    let post = &mock.calls("POST", "/rest/posts")[0];
    assert_eq!(post.header("linkedin-version"), "202601");
    assert_eq!(post.json()["commentary"], "Hiring \\(remote\\) \\#rust");
    assert_eq!(
        post.json()["content"]["media"],
        json!({ "id": "urn:li:image:1", "altText": "Our office" })
    );
    assert_eq!(mock.calls("PUT", "/upload/img1").len(), 1);
}

#[tokio::test]
async fn linkedin_uploads_video_parts_and_finalizes_with_etags() {
    let dir = scratch("linkedin-video");
    let mock = Mock::start(vec![
        route(
            "POST",
            "/rest/videos?action=initializeUpload",
            json!({ "value": {
                "video": "urn:li:video:1",
                "uploadToken": "",
                "uploadInstructions": [
                    { "uploadUrl": "{base}/up/1", "firstByte": 0, "lastByte": 9 },
                    { "uploadUrl": "{base}/up/2", "firstByte": 10, "lastByte": 19 }
                ]
            } }),
        ),
        route("POST", "/rest/videos?action=finalizeUpload", json!({})),
        route("PUT", "/up/1", json!({})).header("etag", "e1"),
        route("PUT", "/up/2", json!({})).header("etag", "e2"),
        route(
            "GET",
            "/rest/videos/urn%3Ali%3Avideo%3A1",
            json!({ "status": "AVAILABLE" }),
        ),
        route("POST", "/rest/posts", json!({}))
            .status(201)
            .header("x-restli-id", "urn:li:share:7"),
    ])
    .await;
    let content = Content {
        text: "Demo".into(),
        media: vec![media(&file(&dir, "demo.mp4", 20), None)],
        ..Default::default()
    };
    publish_one(&linkedin_cfg(&mock.base), &ctx(&dir), &content)
        .await
        .unwrap();

    let init = mock.calls("POST", "/rest/videos?action=initializeUpload")[0].json();
    assert_eq!(init["initializeUploadRequest"]["fileSizeBytes"], 20);
    assert_eq!(mock.calls("PUT", "/up/1")[0].body.len(), 10);
    let finalize = mock.calls("POST", "/rest/videos?action=finalizeUpload")[0].json();
    assert_eq!(
        finalize["finalizeUploadRequest"]["uploadedPartIds"],
        json!(["e1", "e2"])
    );
    assert_eq!(
        mock.calls("POST", "/rest/posts")[0].json()["content"]["media"]["id"],
        "urn:li:video:1"
    );
}

#[tokio::test]
async fn scheduler_records_results_notifies_failures_and_retries() {
    let dir = scratch("queue");
    let mock = Mock::start(vec![
        route("POST", "/hook", json!({ "message": "Invalid Form Body" })).status(400),
        route("POST", "/notify", json!({})),
    ])
    .await;
    let cfg = cfg_with(|c| {
        c.discord = Some(DiscordConfig {
            webhook_url: format!("{}/hook", mock.base),
            username: None,
            guild_id: None,
        });
        c.notify = Some(NotifyConfig {
            webhook_url: format!("{}/notify", mock.base),
            on: None,
        });
    });
    let queue_path = dir.join("posts.toml");
    std::fs::write(
        &queue_path,
        "[[post]]\nid = \"due\"\ntext = \"hello\"\n\n[[post]]\nid = \"later\"\nat = \"2099-01-01T00:00:00Z\"\ntext = \"later\"\n",
    )
    .unwrap();
    let opts = queue::Options {
        state: queue::default_state_path(&queue_path),
        queue: queue_path.clone(),
        attempts: 1,
        dry_run: false,
    };
    let ctx = ctx(&dir);

    assert_eq!(
        queue::run_once(&cfg, &ctx, &opts, &tokio::sync::Mutex::new(()))
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        mock.calls("POST", "/hook").len(),
        1,
        "only the due post is sent"
    );
    let note = mock.calls("POST", "/notify")[0].json();
    assert!(note["content"]
        .as_str()
        .unwrap()
        .contains("\"due\" failed on discord (attempt 1 of 3"));
    assert_eq!(note["content"], note["text"]);

    let snapshot = queue::snapshot(&opts).unwrap();
    assert_eq!(snapshot[0]["results"]["discord"]["status"], "failed");
    assert_eq!(snapshot[1]["due"], false);

    assert_eq!(
        queue::blocker(&opts, "due", true).unwrap(),
        None,
        "failed posts can be edited"
    );
    assert_eq!(queue::retry(&opts, "due").unwrap(), ["discord"]);
    assert!(queue::snapshot(&opts).unwrap()[0]["results"]
        .as_object()
        .unwrap()
        .is_empty());

    assert!(queue::remove(&queue_path, "later").unwrap());
    assert_eq!(queue::read_queue(&queue_path).unwrap().len(), 1);
}

#[tokio::test]
async fn verify_reports_each_platform_without_posting() {
    let dir = scratch("verify");
    let mock = Mock::start(vec![
        route(
            "GET",
            "/api/v1/accounts/verify_credentials",
            json!({ "acct": "me" }),
        ),
        route(
            "GET",
            "/api/webhooks/1/x",
            json!({ "message": "Unknown Webhook" }),
        )
        .status(404),
    ])
    .await;
    let cfg = cfg_with(|c| {
        c.mastodon = Some(MastodonConfig {
            instance: mock.base.clone(),
            access_token: "t".into(),
            visibility: None,
            max_chars: None,
        });
        c.discord = Some(DiscordConfig {
            webhook_url: format!("{}/api/webhooks/1/x", mock.base),
            username: None,
            guild_id: None,
        });
    });
    let results = pipeline::verify(&ctx(&dir), &platforms::configured(&cfg)).await;
    let by_name: std::collections::HashMap<_, _> = results.into_iter().collect();
    assert_eq!(by_name["mastodon"].as_ref().unwrap(), "@me");
    assert!(format!("{:#}", by_name["discord"].as_ref().unwrap_err()).contains("Unknown Webhook"));
    assert!(
        mock.seen().iter().all(|s| s.method == "GET"),
        "verify never posts"
    );
}

#[tokio::test]
async fn scheduler_never_resends_a_post_that_may_be_live() {
    let dir = scratch("queue-maybe");
    let mock = Mock::start(vec![
        route("POST", "/hook", json!({ "message": "upstream timeout" })).status(500),
        route("POST", "/notify", json!({})),
    ])
    .await;
    let cfg = cfg_with(|c| {
        c.discord = Some(DiscordConfig {
            webhook_url: format!("{}/hook", mock.base),
            username: None,
            guild_id: None,
        });
        c.notify = Some(NotifyConfig {
            webhook_url: format!("{}/notify", mock.base),
            on: None,
        });
    });
    let queue_path = dir.join("posts.toml");
    std::fs::write(&queue_path, "[[post]]\nid = \"due\"\ntext = \"hello\"\n").unwrap();
    let opts = queue::Options {
        state: queue::default_state_path(&queue_path),
        queue: queue_path.clone(),
        attempts: 3,
        dry_run: false,
    };
    let ctx = ctx(&dir);
    let lock = tokio::sync::Mutex::new(());

    queue::run_once(&cfg, &ctx, &opts, &lock).await.unwrap();
    queue::run_once(&cfg, &ctx, &opts, &lock).await.unwrap();
    assert_eq!(
        mock.calls("POST", "/hook").len(),
        1,
        "a 500 may have posted: no retry within the pass or on the next one"
    );
    let entry = &queue::snapshot(&opts).unwrap()[0]["results"]["discord"];
    assert_eq!(entry["status"], "unknown");
    assert!(entry["error"]
        .as_str()
        .unwrap()
        .contains("may have published"));
    assert!(mock.calls("POST", "/notify")[0].json()["content"]
        .as_str()
        .unwrap()
        .contains("Not retried automatically"));

    // After checking the platform, Retry sends it again.
    assert_eq!(queue::retry(&opts, "due").unwrap(), ["discord"]);
    queue::run_once(&cfg, &ctx, &opts, &lock).await.unwrap();
    assert_eq!(mock.calls("POST", "/hook").len(), 2);
}

#[tokio::test]
async fn a_thread_that_fails_partway_is_not_reposted() {
    let dir = scratch("x-partial");
    let mock = Mock::start(vec![
        route("POST", "/2/tweets", json!({ "data": { "id": "t1" } })).once(),
        route("POST", "/2/tweets", json!({ "title": "Too Many Requests" })).status(429),
    ])
    .await;
    let cfg = cfg_with(|c| {
        c.x = Some(XConfig {
            access_token: Some("tok".into()),
            refresh_token: None,
            client_id: None,
            client_secret: None,
            max_chars: None,
            api_base: Some(mock.base.clone()),
        })
    });
    let post = Post::new(
        Some("key".into()),
        &Content {
            text: "word ".repeat(80),
            thread: true,
            ..Default::default()
        },
    )
    .unwrap();
    let outcomes = pipeline::publish(&ctx(&dir), &platforms::configured(&cfg), &post, 3).await;
    let err = outcomes[0].result.as_ref().unwrap_err();

    assert!(crate::http::maybe_posted(err));
    assert!(format!("{err:#}").contains("stopped after 1 of 2 parts"));
    // Part 1 once, part 2 once: a 429 is normally retried, but not after part 1 went out.
    assert_eq!(mock.calls("POST", "/2/tweets").len(), 2);
}

#[tokio::test]
async fn bluesky_rejects_oversized_local_images_before_anything_is_sent() {
    let dir = scratch("bluesky-big");
    let mock = Mock::start(bluesky_routes()).await;
    let content = Content {
        text: "big".into(),
        media: vec![media(&file(&dir, "big.png", 1_200_000), None)],
        ..Default::default()
    };
    let err = publish_one(&bluesky_cfg(&mock.base), &ctx(&dir), &content)
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("over 1 MB"));
    assert!(mock.seen().is_empty());
}
