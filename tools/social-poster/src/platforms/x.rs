use super::{
    base_or, check_media_count, text_parts, video_alone, x_weighted, Ctx, Platform, Published,
};
use crate::{
    config::XConfig,
    http::{create_json, created_id, id_at, partly_posted, send_json, str_at},
    post::{Media, Post},
    tokens::OAuth,
};
use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use reqwest::multipart::{Form, Part};
use serde_json::json;
use std::time::Duration;

const API: &str = "https://api.x.com";
const CHUNK: usize = 1024 * 1024;

pub struct X(pub XConfig);

impl X {
    fn base(&self) -> &str {
        base_or(&self.0.api_base, API)
    }

    async fn token(&self, ctx: &Ctx) -> Result<String> {
        let oauth = OAuth {
            access_token: self.0.access_token.as_deref(),
            refresh_token: self.0.refresh_token.as_deref(),
            client_id: self.0.client_id.as_deref(),
            client_secret: self.0.client_secret.as_deref(),
            token_url: format!("{}/2/oauth2/token", self.base()),
            secret_in_body: false,
        };
        ctx.tokens.get(&ctx.http, "x", &oauth).await
    }

    async fn upload_image(&self, ctx: &Ctx, token: &str, m: &Media) -> Result<String> {
        let category = if m.mime == "image/gif" {
            "tweet_gif"
        } else {
            "tweet_image"
        };
        let form = Form::new().text("media_category", category).part(
            "media",
            Part::bytes(m.bytes(&ctx.http).await?.to_vec())
                .file_name(m.file_name.clone())
                .mime_str(&m.mime)?,
        );
        let v = send_json(
            ctx.http
                .post(format!("{}/2/media/upload", self.base()))
                .bearer_auth(token)
                .multipart(form),
        )
        .await?;
        id_at(&v, "/data/id")
    }

    /// Videos go up in chunks: initialize, append each chunk, finalize, then
    /// wait for X to finish processing.
    async fn upload_video(&self, ctx: &Ctx, token: &str, m: &Media) -> Result<String> {
        let base = self.base();
        let bytes = m.bytes(&ctx.http).await?;
        let init = send_json(
            ctx.http
                .post(format!("{base}/2/media/upload/initialize"))
                .bearer_auth(token)
                .json(&json!({
                    "media_type": m.mime,
                    "total_bytes": bytes.len(),
                    "media_category": "tweet_video",
                })),
        )
        .await?;
        let id = id_at(&init, "/data/id")?;

        for (index, chunk) in bytes.chunks(CHUNK).enumerate() {
            let form = Form::new()
                .text("segment_index", index.to_string())
                .part("media", Part::bytes(chunk.to_vec()).file_name("chunk"));
            send_json(
                ctx.http
                    .post(format!("{base}/2/media/upload/{id}/append"))
                    .bearer_auth(token)
                    .multipart(form),
            )
            .await
            .with_context(|| format!("uploading part {index}"))?;
        }

        let mut info = send_json(
            ctx.http
                .post(format!("{base}/2/media/upload/{id}/finalize"))
                .bearer_auth(token),
        )
        .await?;
        let mut waited = 0;
        loop {
            match str_at(&info, "/data/processing_info/state") {
                None | Some("succeeded") => return Ok(id),
                Some("failed") => bail!(
                    "x couldn't process the video: {}",
                    str_at(&info, "/data/processing_info/error/message")
                        .unwrap_or("no reason given")
                ),
                _ if waited > 600 => bail!("x was still processing the video after 10 minutes"),
                _ => {
                    let wait = info
                        .pointer("/data/processing_info/check_after_secs")
                        .and_then(|s| s.as_u64())
                        .unwrap_or(2)
                        .clamp(1, 30);
                    tokio::time::sleep(Duration::from_secs(wait)).await;
                    waited += wait;
                    info = send_json(
                        ctx.http
                            .get(format!("{base}/2/media/upload"))
                            .bearer_auth(token)
                            .query(&[("command", "STATUS"), ("media_id", id.as_str())]),
                    )
                    .await?;
                }
            }
        }
    }

    /// Alt text is nice to have: a failure here doesn't stop the post.
    async fn set_alt(&self, ctx: &Ctx, token: &str, media_id: &str, alt: &str) {
        let result = send_json(
            ctx.http
                .post(format!("{}/2/media/metadata", self.base()))
                .bearer_auth(token)
                .json(&json!({ "id": media_id, "metadata": { "alt_text": { "text": alt } } })),
        )
        .await;
        if let Err(e) = result {
            eprintln!("x: alt text not set: {e:#}");
        }
    }
}

#[async_trait]
impl Platform for X {
    fn name(&self) -> &'static str {
        "x"
    }

    fn validate(&self, post: &Post) -> Result<()> {
        text_parts("x", post, self.0.max_chars.unwrap_or(280), x_weighted)?;
        check_media_count("x", post, 4)?;
        video_alone("x", post)?;
        if post.media.len() > 1 && post.media.iter().any(|m| m.mime == "image/gif") {
            bail!("x: a GIF must be the only media in the post");
        }
        Ok(())
    }

    fn preview(&self, post: &Post) -> Vec<String> {
        text_parts("x", post, self.0.max_chars.unwrap_or(280), x_weighted)
            .unwrap_or_else(|_| vec![post.text_with_link("x")])
    }

    async fn publish(&self, ctx: &Ctx, post: &Post) -> Result<Published> {
        let token = self.token(ctx).await?;

        let mut media_ids = Vec::new();
        for m in &post.media {
            let id = if m.is_video() {
                self.upload_video(ctx, &token, m).await
            } else {
                self.upload_image(ctx, &token, m).await
            }
            .with_context(|| format!("uploading {}", m.source))?;
            if let Some(alt) = &m.alt {
                self.set_alt(ctx, &token, &id, alt).await;
            }
            media_ids.push(id);
        }

        let parts = text_parts("x", post, self.0.max_chars.unwrap_or(280), x_weighted)?;
        let mut first: Option<String> = None;
        let mut previous: Option<String> = None;
        for (i, text) in parts.iter().enumerate() {
            let mut body = json!({ "text": text });
            if i == 0 && !media_ids.is_empty() {
                body["media"] = json!({ "media_ids": media_ids });
            }
            if let Some(prev) = &previous {
                body["reply"] = json!({ "in_reply_to_tweet_id": prev });
            }
            let id = async {
                let v = create_json(
                    ctx.http
                        .post(format!("{}/2/tweets", self.base()))
                        .bearer_auth(&token)
                        .json(&body),
                )
                .await?;
                created_id(&v, "/data/id")
            }
            .await
            .with_context(|| format!("posting part {} of {}", i + 1, parts.len()))
            .map_err(|e| partly_posted(e, i, parts.len()))?;
            first.get_or_insert_with(|| id.clone());
            previous = Some(id);
        }

        let id = first.context("nothing to post")?;
        Ok(Published {
            url: Some(format!("https://x.com/i/web/status/{id}")),
            id,
        })
    }

    async fn verify(&self, ctx: &Ctx) -> Result<String> {
        let token = self.token(ctx).await?;
        let v = send_json(
            ctx.http
                .get(format!("{}/2/users/me", self.base()))
                .bearer_auth(&token),
        )
        .await?;
        Ok(format!("@{}", id_at(&v, "/data/username")?))
    }
}
