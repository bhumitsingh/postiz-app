//! validate everything -> publish to every platform concurrently -> collect
//! one outcome per platform. A failure on one platform never stops the others.

use crate::{
    http::{send, with_retry},
    platforms::{Ctx, Platform, Published},
    post::Post,
};
use anyhow::{bail, Result};
use futures::future::join_all;
use serde_json::{json, Value};

pub struct Outcome {
    pub platform: &'static str,
    pub result: Result<Published>,
}

impl Outcome {
    pub fn to_json(&self) -> Value {
        match &self.result {
            Ok(p) => json!({ "platform": self.platform, "ok": true, "id": p.id, "url": p.url }),
            Err(e) => json!({ "platform": self.platform, "ok": false, "error": format!("{e:#}") }),
        }
    }
}

/// Every reason a platform would reject the post, one per platform.
pub fn problems(platforms: &[Box<dyn Platform>], post: &Post) -> Vec<String> {
    platforms
        .iter()
        .filter_map(|p| p.validate(post).err().map(|e| format!("{e:#}")))
        .collect()
}

pub fn validate(platforms: &[Box<dyn Platform>], post: &Post) -> Result<()> {
    let errors = problems(platforms, post);
    if !errors.is_empty() {
        bail!(
            "the post can't be published as is:\n  - {}",
            errors.join("\n  - ")
        );
    }
    Ok(())
}

pub async fn publish(
    ctx: &Ctx,
    platforms: &[Box<dyn Platform>],
    post: &Post,
    attempts: u32,
) -> Vec<Outcome> {
    join_all(platforms.iter().map(|p| async move {
        let result = with_retry(p.name(), attempts, || p.publish(ctx, post)).await;
        Outcome {
            platform: p.name(),
            result,
        }
    }))
    .await
}

/// Checks every platform's credentials at once, without posting.
pub async fn verify(
    ctx: &Ctx,
    platforms: &[Box<dyn Platform>],
) -> Vec<(&'static str, Result<String>)> {
    join_all(
        platforms
            .iter()
            .map(|p| async move { (p.name(), p.verify(ctx).await) }),
    )
    .await
}

/// Posts a message to a Discord or Slack incoming webhook. Never fails the
/// caller: a broken notifier must not break publishing.
pub async fn notify(ctx: &Ctx, webhook_url: &str, message: &str) {
    // Discord reads `content`, Slack reads `text`; each ignores the other.
    let body = json!({ "content": message, "text": message });
    let result = match send(ctx.http.post(webhook_url).json(&body)).await {
        Ok(resp) => crate::http::ensure_ok(resp).await.map(|_| ()),
        Err(e) => Err(e),
    };
    if let Err(e) = result {
        eprintln!("notification not sent: {e:#}");
    }
}
