use super::{check_len, check_media_count, Platform, Published};
use crate::{
    config::DiscordConfig,
    http::{id_at, send_json, str_at},
    post::Post,
};
use anyhow::Result;
use async_trait::async_trait;
use reqwest::{
    multipart::{Form, Part},
    Client,
};
use serde_json::{json, Value};

pub struct Discord(pub DiscordConfig);

#[async_trait]
impl Platform for Discord {
    fn name(&self) -> &'static str {
        "discord"
    }

    fn validate(&self, post: &Post) -> Result<()> {
        check_len("discord", "message", &self.content(post), 2_000)?;
        check_media_count("discord", post, 10)
    }

    async fn publish(&self, http: &Client, post: &Post) -> Result<Published> {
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
        let req = http.post(format!("{}{sep}wait=true", self.0.webhook_url));

        let req = if post.media.is_empty() {
            req.json(&payload)
        } else {
            let mut form = Form::new().text("payload_json", payload.to_string());
            for (i, m) in post.media.iter().enumerate() {
                let bytes = m.bytes(http).await?;
                form = form.part(
                    format!("files[{i}]"),
                    Part::bytes(bytes.to_vec())
                        .file_name(m.file_name.clone())
                        .mime_str(&m.mime)?,
                );
            }
            req.multipart(form)
        };

        let v = send_json(req).await?;
        let id = id_at(&v, "/id")?;
        let url = match (&self.0.guild_id, str_at(&v, "/channel_id")) {
            (Some(guild), Some(channel)) => Some(format!(
                "https://discord.com/channels/{guild}/{channel}/{id}"
            )),
            _ => None,
        };
        Ok(Published { id, url })
    }
}

impl Discord {
    /// Discord has no title field, so a title becomes a bold first line.
    fn content(&self, post: &Post) -> String {
        match &post.title {
            Some(title) => format!("**{title}**\n{}", post.text_with_link()),
            None => post.text_with_link(),
        }
    }
}
