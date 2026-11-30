//! validate everything -> publish to every platform concurrently -> collect
//! one outcome per platform. A failure on one platform never stops the others.

use crate::{
    http::with_retry,
    platforms::{Platform, Published},
    post::Post,
};
use anyhow::{bail, Result};
use futures::future::join_all;
use reqwest::Client;

pub struct Outcome {
    pub platform: &'static str,
    pub result: Result<Published>,
}

impl Outcome {
    pub fn to_json(&self) -> serde_json::Value {
        match &self.result {
            Ok(p) => {
                serde_json::json!({ "platform": self.platform, "ok": true, "id": p.id, "url": p.url })
            }
            Err(e) => {
                serde_json::json!({ "platform": self.platform, "ok": false, "error": format!("{e:#}") })
            }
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
    http: &Client,
    platforms: &[Box<dyn Platform>],
    post: &Post,
    attempts: u32,
) -> Vec<Outcome> {
    join_all(platforms.iter().map(|p| async move {
        let result = with_retry(p.name(), attempts, || p.publish(http, post)).await;
        Outcome {
            platform: p.name(),
            result,
        }
    }))
    .await
}
