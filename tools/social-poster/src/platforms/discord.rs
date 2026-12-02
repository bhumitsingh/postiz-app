use super::{check_len, check_media_count, Ctx, Platform, Published};
use crate::{
    config::DiscordConfig,
    http::{create_json, created_id, send_json, str_at},
    post::Post,
};
use anyhow::Result;
use async_trait::async_trait;
use reqwest::multipart::{Form, Part};
use serde_json::{json, Value};

pub struct Discord(pub DiscordConfig);

impl Discord {
    /// Discord has no title field, so a title becomes a bold first line.
    fn content(&self, post: &Post) -> String {
        match &post.title {
            Some(title) => format!("**{title}**\n{}", post.text_with_link("discord")),
            None => post.text_with_link("discord"),
        }
    }
}

#[async_trait]
impl Platform for Discord {
    fn name(&self) -> &'static str {
        "discord"
    }

    fn validate(&self, post: &Post) -> Result<()> {
        check_len("discord", "message", &self.content(post), 2_000)?;
        check_media_count("discord", post, 10)
    }

    fn preview(&self, post: &Post) -> Vec<String> {
        vec![self.content(post)]
    }

    async fn publish(&self, ctx: &Ctx, post: &Post) -> Result<Published> {
        let mut payload = json!({
            "content": self.content(post),
            // Never let post text ping @everyone or roles by accident.
            "allowed_mentions": { "parse": [] },
        });
        if let Some(name) = &self.0.username {
            payload["username"] = Value::from(name.clone());
        }

        let sep = if self.0.webhook_url.contains('?') {
            '&'
        } else {
            '?'
        };
        let req = ctx
            .http
            .post(format!("{}{sep}wait=true", self.0.webhook_url));

        let req = if post.media.is_empty() {
            req.json(&payload)
        } else {
            // Alt text travels as each attachment's description.
            let attachments: Vec<Value> = post
                .media
                .iter()
                .enumerate()
                .map(|(i, m)| json!({ "id": i, "description": m.alt_or_empty() }))
                .collect();
            payload["attachments"] = Value::from(attachments);

            let mut form = Form::new().text("payload_json", payload.to_string());
            for (i, m) in post.media.iter().enumerate() {
                let bytes = m.bytes(&ctx.http).await?;
                form = form.part(
                    format!("files[{i}]"),
                    Part::bytes(bytes.to_vec())
                        .file_name(m.file_name.clone())
                        .mime_str(&m.mime)?,
                );
            }
            req.multipart(form)
        };

        let v = create_json(req).await?;
        let id = created_id(&v, "/id")?;
        let url = match (&self.0.guild_id, str_at(&v, "/channel_id")) {
            (Some(guild), Some(channel)) => Some(format!(
                "https://discord.com/channels/{guild}/{channel}/{id}"
            )),
            _ => None,
        };
        Ok(Published { id, url })
    }

    async fn verify(&self, ctx: &Ctx) -> Result<String> {
        // Reading a webhook needs only its URL, and posts nothing.
        let v = send_json(ctx.http.get(&self.0.webhook_url)).await?;
        Ok(format!(
            "webhook \"{}\"",
            str_at(&v, "/name").unwrap_or("unnamed")
        ))
    }
}
