use super::{base_or, check_len, check_media_count, video_alone, Ctx, Platform, Published};
use crate::{
    config::FacebookConfig,
    http::{create_json, created_id, id_at, send_json, str_at},
    post::{Media, Post},
};
use anyhow::Result;
use async_trait::async_trait;
use reqwest::{
    multipart::{Form, Part},
    RequestBuilder,
};
use serde_json::{json, Value};

pub const GRAPH_VERSION: &str = "v25.0";
pub const GRAPH_BASE: &str = "https://graph.facebook.com";

pub struct Facebook(pub FacebookConfig);

impl Facebook {
    fn base(&self) -> String {
        let version = self.0.graph_version.as_deref().unwrap_or(GRAPH_VERSION);
        format!("{}/{version}", base_or(&self.0.graph_base, GRAPH_BASE))
    }

    fn token(&self) -> [(&str, &str); 1] {
        [("access_token", self.0.access_token.as_str())]
    }

    /// Facebook fetches public URLs itself; local files are uploaded as `source`.
    async fn with_media(
        &self,
        ctx: &Ctx,
        req: RequestBuilder,
        m: &Media,
        url_field: &str,
        fields: Value,
    ) -> Result<RequestBuilder> {
        let req = req.query(&self.token());
        Ok(match m.public_url() {
            Some(url) => {
                let mut body = fields;
                body[url_field] = Value::from(url);
                req.json(&body)
            }
            None => {
                let mut form = Form::new().part(
                    "source",
                    Part::bytes(m.bytes(&ctx.http).await?.to_vec())
                        .file_name(m.file_name.clone())
                        .mime_str(&m.mime)?,
                );
                if let Value::Object(map) = fields {
                    for (k, v) in map {
                        let v = v
                            .as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| v.to_string());
                        form = form.text(k, v);
                    }
                }
                req.multipart(form)
            }
        })
    }
}

#[async_trait]
impl Platform for Facebook {
    fn name(&self) -> &'static str {
        "facebook"
    }

    fn validate(&self, post: &Post) -> Result<()> {
        check_len("facebook", "text", &post.text_with_link("facebook"), 63_206)?;
        check_media_count("facebook", post, 10)?;
        video_alone("facebook", post)
    }

    fn preview(&self, post: &Post) -> Vec<String> {
        // Without photos, the link goes in its own field and shows as a card.
        match (&post.link, post.media.is_empty()) {
            (Some(link), true) => vec![format!("{}\n\n[link card: {link}]", post.text("facebook"))],
            _ => vec![post.text_with_link("facebook")],
        }
    }

    async fn publish(&self, ctx: &Ctx, post: &Post) -> Result<Published> {
        let base = format!("{}/{}", self.base(), self.0.page_id);

        if let [video] = post.media.as_slice() {
            if video.is_video() {
                let req = ctx.http.post(format!("{base}/videos"));
                let fields = json!({ "description": post.text_with_link("facebook") });
                let v = create_json(self.with_media(ctx, req, video, "file_url", fields).await?)
                    .await?;
                let id = created_id(&v, "/id")?;
                return Ok(Published {
                    url: Some(format!("https://www.facebook.com/{id}")),
                    id,
                });
            }
        }

        // Photos are uploaded unpublished, then attached to a single feed post.
        let mut attached = Vec::new();
        for m in &post.media {
            let req = ctx.http.post(format!("{base}/photos"));
            let v = send_json(
                self.with_media(ctx, req, m, "url", json!({ "published": false }))
                    .await?,
            )
            .await?;
            attached.push(json!({ "media_fbid": id_at(&v, "/id")? }));
        }

        let mut body = json!({ "published": true });
        if attached.is_empty() {
            body["message"] = Value::from(post.text("facebook"));
            if let Some(link) = &post.link {
                body["link"] = Value::from(link.clone());
            }
        } else {
            body["message"] = Value::from(post.text_with_link("facebook"));
            body["attached_media"] = Value::from(attached);
        }

        let v = create_json(
            ctx.http
                .post(format!("{base}/feed"))
                .query(&self.token())
                .query(&[("fields", "id,permalink_url")])
                .json(&body),
        )
        .await?;
        Ok(Published {
            id: created_id(&v, "/id")?,
            url: str_at(&v, "/permalink_url").map(str::to_string),
        })
    }

    async fn verify(&self, ctx: &Ctx) -> Result<String> {
        let v = send_json(
            ctx.http
                .get(format!("{}/{}", self.base(), self.0.page_id))
                .query(&self.token())
                .query(&[("fields", "name")]),
        )
        .await?;
        Ok(id_at(&v, "/name")?)
    }
}
