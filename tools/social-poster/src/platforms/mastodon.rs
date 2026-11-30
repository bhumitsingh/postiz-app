use super::{check_len, check_media_count, Platform, Published};
use crate::{
    config::MastodonConfig,
    http::{id_at, send_json, str_at},
    post::Post,
};
use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use reqwest::{
    multipart::{Form, Part},
    Client,
};
use serde_json::{json, Value};
use std::time::Duration;

pub struct Mastodon(pub MastodonConfig);

#[async_trait]
impl Platform for Mastodon {
    fn name(&self) -> &'static str {
        "mastodon"
    }

    fn validate(&self, post: &Post) -> Result<()> {
        check_len(
            "mastodon",
            "text",
            &post.text_with_link(),
            self.0.max_chars.unwrap_or(500),
        )?;
        check_media_count("mastodon", post, 4)
    }

    async fn publish(&self, http: &Client, post: &Post) -> Result<Published> {
        let base = self.0.instance.trim_end_matches('/');
        let token = &self.0.access_token;

        let mut media_ids = Vec::new();
        for m in &post.media {
            let part = Part::bytes(m.bytes(http).await?.to_vec())
                .file_name(m.file_name.clone())
                .mime_str(&m.mime)?;
            let v = send_json(
                http.post(format!("{base}/api/v2/media"))
                    .bearer_auth(token)
                    .multipart(Form::new().part("file", part)),
            )
            .await
            .with_context(|| format!("uploading {}", m.source))?;
            let id = id_at(&v, "/id")?;

            // Large files are processed in the background (url is null until done);
            // attaching them before that fails.
            let mut ready = !v["url"].is_null();
            for _ in 0..90 {
                if ready {
                    break;
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
                let s = send_json(
                    http.get(format!("{base}/api/v1/media/{id}"))
                        .bearer_auth(token),
                )
                .await?;
                ready = !s["url"].is_null();
            }
            if !ready {
                bail!(
                    "mastodon: {} was still processing after 3 minutes",
                    m.source
                );
            }
            media_ids.push(id);
        }

        let mut body = json!({ "status": post.text_with_link(), "media_ids": media_ids });
        if let Some(visibility) = &self.0.visibility {
            body["visibility"] = Value::from(visibility.clone());
        }
        let v = send_json(
            http.post(format!("{base}/api/v1/statuses"))
                .bearer_auth(token)
                // Mastodon drops a repeat of the same key, so a retry can't double post.
                .header("Idempotency-Key", &post.key)
                .json(&body),
        )
        .await?;
        Ok(Published {
            id: id_at(&v, "/id")?,
            url: str_at(&v, "/url").map(str::to_string),
        })
    }
}
