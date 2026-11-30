use super::{check_len, check_media_count, reject_video, Platform, Published};
use crate::{
    config::XConfig,
    http::{id_at, send_json},
    post::Post,
};
use anyhow::{Context, Result};
use async_trait::async_trait;
use reqwest::{
    multipart::{Form, Part},
    Client,
};
use serde_json::json;

const API: &str = "https://api.x.com/2";

pub struct X(pub XConfig);

#[async_trait]
impl Platform for X {
    fn name(&self) -> &'static str {
        "x"
    }

    fn validate(&self, post: &Post) -> Result<()> {
        // X counts every URL as 23 characters; counting real length is stricter, never looser.
        check_len(
            "x",
            "text",
            &post.text_with_link(),
            self.0.max_chars.unwrap_or(280),
        )?;
        check_media_count("x", post, 4)?;
        reject_video("x", post)
    }

    async fn publish(&self, http: &Client, post: &Post) -> Result<Published> {
        let token = &self.0.access_token;

        let mut media_ids = Vec::new();
        for m in &post.media {
            let bytes = m.bytes(http).await?;
            let form = Form::new().text("media_category", "tweet_image").part(
                "media",
                Part::bytes(bytes.to_vec())
                    .file_name(m.file_name.clone())
                    .mime_str(&m.mime)?,
            );
            let v = send_json(
                http.post(format!("{API}/media/upload"))
                    .bearer_auth(token)
                    .multipart(form),
            )
            .await
            .with_context(|| format!("uploading {}", m.source))?;
            media_ids.push(id_at(&v, "/data/id")?);
        }

        let mut body = json!({ "text": post.text_with_link() });
        if !media_ids.is_empty() {
            body["media"] = json!({ "media_ids": media_ids });
        }
        let v = send_json(
            http.post(format!("{API}/tweets"))
                .bearer_auth(token)
                .json(&body),
        )
        .await?;
        let id = id_at(&v, "/data/id")?;
        Ok(Published {
            url: Some(format!("https://x.com/i/web/status/{id}")),
            id,
        })
    }
}
