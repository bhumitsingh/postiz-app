use super::{check_media_count, mastodon_chars, text_parts, video_alone, Ctx, Platform, Published};
use crate::{
    config::MastodonConfig,
    http::{create_json, created_id, id_at, partly_posted, send_json, str_at},
    post::Post,
};
use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use reqwest::multipart::{Form, Part};
use serde_json::{json, Value};
use std::time::Duration;

pub struct Mastodon(pub MastodonConfig);

impl Mastodon {
    fn base(&self) -> &str {
        self.0.instance.trim_end_matches('/')
    }

    fn max(&self) -> usize {
        self.0.max_chars.unwrap_or(500)
    }
}

#[async_trait]
impl Platform for Mastodon {
    fn name(&self) -> &'static str {
        "mastodon"
    }

    fn validate(&self, post: &Post) -> Result<()> {
        text_parts("mastodon", post, self.max(), mastodon_chars)?;
        check_media_count("mastodon", post, 4)?;
        video_alone("mastodon", post)
    }

    fn preview(&self, post: &Post) -> Vec<String> {
        text_parts("mastodon", post, self.max(), mastodon_chars)
            .unwrap_or_else(|_| vec![post.text_with_link("mastodon")])
    }

    async fn publish(&self, ctx: &Ctx, post: &Post) -> Result<Published> {
        let base = self.base();
        let token = &self.0.access_token;

        let mut media_ids = Vec::new();
        for m in &post.media {
            let part = Part::bytes(m.bytes(&ctx.http).await?.to_vec())
                .file_name(m.file_name.clone())
                .mime_str(&m.mime)?;
            let mut form = Form::new().part("file", part);
            if let Some(alt) = &m.alt {
                form = form.text("description", alt.clone());
            }
            let v = send_json(
                ctx.http
                    .post(format!("{base}/api/v2/media"))
                    .bearer_auth(token)
                    .multipart(form),
            )
            .await
            .with_context(|| format!("uploading {}", m.source))?;
            let id = id_at(&v, "/id")?;

            // Large files are processed in the background (url is null until
            // done); attaching them before that fails.
            let mut ready = !v["url"].is_null();
            for _ in 0..90 {
                if ready {
                    break;
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
                let s = send_json(
                    ctx.http
                        .get(format!("{base}/api/v1/media/{id}"))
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

        let parts = text_parts("mastodon", post, self.max(), mastodon_chars)?;
        let mut first: Option<Published> = None;
        let mut previous: Option<String> = None;
        for (i, text) in parts.iter().enumerate() {
            let mut body = json!({ "status": text });
            if i == 0 {
                body["media_ids"] = json!(media_ids);
            }
            if let Some(prev) = &previous {
                body["in_reply_to_id"] = Value::from(prev.clone());
            }
            if let Some(visibility) = &self.0.visibility {
                body["visibility"] = Value::from(visibility.clone());
            }
            let (v, id) = async {
                let v = create_json(
                    ctx.http
                        .post(format!("{base}/api/v1/statuses"))
                        .bearer_auth(token)
                        // Mastodon drops a repeat of the same key, so a retry can't double post.
                        .header("Idempotency-Key", format!("{}-{i}", post.key))
                        .json(&body),
                )
                .await?;
                let id = created_id(&v, "/id")?;
                Ok::<_, anyhow::Error>((v, id))
            }
            .await
            .with_context(|| format!("posting part {} of {}", i + 1, parts.len()))
            .map_err(|e| partly_posted(e, i, parts.len()))?;
            if first.is_none() {
                first = Some(Published {
                    id: id.clone(),
                    url: str_at(&v, "/url").map(str::to_string),
                });
            }
            previous = Some(id);
        }
        first.context("nothing to post")
    }

    async fn verify(&self, ctx: &Ctx) -> Result<String> {
        let v = send_json(
            ctx.http
                .get(format!(
                    "{}/api/v1/accounts/verify_credentials",
                    self.base()
                ))
                .bearer_auth(&self.0.access_token),
        )
        .await?;
        Ok(format!("@{}", id_at(&v, "/acct")?))
    }
}
