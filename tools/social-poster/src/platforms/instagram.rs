use super::{
    check_len, check_media_count, facebook::GRAPH_VERSION, require_public_urls, Platform, Published,
};
use crate::{
    config::InstagramConfig,
    http::{id_at, send_json, str_at},
    post::{Media, Post},
};
use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use reqwest::Client;
use std::time::Duration;

pub struct Instagram(pub InstagramConfig);

impl Instagram {
    fn base(&self) -> String {
        let version = self.0.graph_version.as_deref().unwrap_or(GRAPH_VERSION);
        format!("https://graph.facebook.com/{version}")
    }

    fn token(&self) -> [(&str, &str); 1] {
        [("access_token", self.0.access_token.as_str())]
    }

    /// Creates a media container and waits until Instagram has processed it.
    async fn container(&self, http: &Client, params: &[(&str, &str)]) -> Result<String> {
        let base = self.base();
        let v = send_json(
            http.post(format!("{base}/{}/media", self.0.user_id))
                .query(&self.token())
                .form(params),
        )
        .await?;
        let id = id_at(&v, "/id")?;

        // Images are usually ready at once; videos take a while to transcode.
        for _ in 0..200 {
            let v = send_json(
                http.get(format!("{base}/{id}"))
                    .query(&self.token())
                    .query(&[("fields", "status_code,status")]),
            )
            .await?;
            match str_at(&v, "/status_code") {
                Some("FINISHED") | Some("PUBLISHED") => return Ok(id),
                Some("ERROR") | Some("EXPIRED") => {
                    bail!(
                        "instagram rejected the media: {}",
                        str_at(&v, "/status").unwrap_or("no reason given")
                    )
                }
                _ => tokio::time::sleep(Duration::from_secs(3)).await,
            }
        }
        bail!("instagram: media container {id} was still processing after 10 minutes")
    }

    async fn item(
        &self,
        http: &Client,
        m: &Media,
        caption: Option<&str>,
        in_carousel: bool,
    ) -> Result<String> {
        let url = m
            .public_url()
            .context("instagram needs public media URLs")?;
        let mut params: Vec<(&str, &str)> = Vec::new();
        if m.is_video() {
            params.push(("media_type", if in_carousel { "VIDEO" } else { "REELS" }));
            params.push(("video_url", url));
        } else {
            params.push(("image_url", url));
        }
        if in_carousel {
            params.push(("is_carousel_item", "true"));
        }
        if let Some(caption) = caption {
            params.push(("caption", caption));
        }
        self.container(http, &params)
            .await
            .with_context(|| format!("preparing {}", m.source))
    }
}

#[async_trait]
impl Platform for Instagram {
    fn name(&self) -> &'static str {
        "instagram"
    }

    fn validate(&self, post: &Post) -> Result<()> {
        if post.media.is_empty() {
            bail!("instagram: a post needs at least one image or video");
        }
        check_media_count("instagram", post, 10)?;
        require_public_urls("instagram", post)?;
        check_len("instagram", "caption", &post.text_with_link(), 2_200)
    }

    async fn publish(&self, http: &Client, post: &Post) -> Result<Published> {
        // Links in captions aren't clickable, but they're still useful to readers.
        let caption = post.text_with_link();

        let creation_id = match post.media.as_slice() {
            [single] => self.item(http, single, Some(&caption), false).await?,
            items => {
                let mut children = Vec::new();
                for m in items {
                    children.push(self.item(http, m, None, true).await?);
                }
                let children = children.join(",");
                self.container(
                    http,
                    &[
                        ("media_type", "CAROUSEL"),
                        ("children", children.as_str()),
                        ("caption", caption.as_str()),
                    ],
                )
                .await?
            }
        };

        let base = self.base();
        let v = send_json(
            http.post(format!("{base}/{}/media_publish", self.0.user_id))
                .query(&self.token())
                .form(&[("creation_id", creation_id.as_str())]),
        )
        .await?;
        let id = id_at(&v, "/id")?;

        // Best effort: the post is live even if this lookup fails.
        let url = send_json(
            http.get(format!("{base}/{id}"))
                .query(&self.token())
                .query(&[("fields", "permalink")]),
        )
        .await
        .ok()
        .and_then(|v| str_at(&v, "/permalink").map(str::to_string));

        Ok(Published { id, url })
    }
}
