use super::{check_len, check_media_count, require_public_urls, Platform, Published};
use crate::{
    config::FacebookConfig,
    http::{id_at, send_json, str_at},
    post::Post,
};
use anyhow::{bail, Result};
use async_trait::async_trait;
use reqwest::Client;
use serde_json::{json, Value};

pub const GRAPH_VERSION: &str = "v25.0";

pub struct Facebook(pub FacebookConfig);

#[async_trait]
impl Platform for Facebook {
    fn name(&self) -> &'static str {
        "facebook"
    }

    fn validate(&self, post: &Post) -> Result<()> {
        check_len("facebook", "text", &post.text_with_link(), 63_206)?;
        check_media_count("facebook", post, 10)?;
        require_public_urls("facebook", post)?;
        if post.has_video() && post.media.len() > 1 {
            bail!("facebook: a video must be the only media in the post");
        }
        Ok(())
    }

    async fn publish(&self, http: &Client, post: &Post) -> Result<Published> {
        let version = self.0.graph_version.as_deref().unwrap_or(GRAPH_VERSION);
        let base = format!("https://graph.facebook.com/{version}/{}", self.0.page_id);
        let token = [("access_token", self.0.access_token.as_str())];

        if let [video] = post.media.as_slice() {
            if video.is_video() {
                let v = send_json(
                    http.post(format!("{base}/videos"))
                        .query(&token)
                        .json(&json!({
                            "file_url": video.public_url(),
                            "description": post.text_with_link(),
                        })),
                )
                .await?;
                let id = id_at(&v, "/id")?;
                return Ok(Published {
                    url: Some(format!("https://www.facebook.com/{id}")),
                    id,
                });
            }
        }

        // Photos are uploaded unpublished, then attached to a single feed post.
        let mut attached = Vec::new();
        for m in &post.media {
            let v = send_json(
                http.post(format!("{base}/photos"))
                    .query(&token)
                    .json(&json!({
                        "url": m.public_url(),
                        "published": false,
                    })),
            )
            .await?;
            attached.push(json!({ "media_fbid": id_at(&v, "/id")? }));
        }

        let mut body = json!({ "published": true });
        if attached.is_empty() {
            body["message"] = Value::from(post.text.clone());
            if let Some(link) = &post.link {
                body["link"] = Value::from(link.clone());
            }
        } else {
            body["message"] = Value::from(post.text_with_link());
            body["attached_media"] = Value::from(attached);
        }

        let v = send_json(
            http.post(format!("{base}/feed"))
                .query(&token)
                .query(&[("fields", "id,permalink_url")])
                .json(&body),
        )
        .await?;
        Ok(Published {
            id: id_at(&v, "/id")?,
            url: str_at(&v, "/permalink_url").map(str::to_string),
        })
    }
}
