use super::{base_or, check_len, check_media_count, Ctx, Platform, Published};
use crate::{
    config::TelegramConfig,
    http::{create_json, created_id, id_at, send_json, str_at},
    post::{Media, Post},
};
use anyhow::Result;
use async_trait::async_trait;
use reqwest::{
    multipart::{Form, Part},
    Client,
};
use serde_json::{json, Value};

pub struct Telegram(pub TelegramConfig);

impl Telegram {
    /// The token is in the path; http::send strips URLs from errors.
    fn base(&self) -> String {
        format!(
            "{}/bot{}",
            base_or(&self.0.api_base, "https://api.telegram.org"),
            self.0.bot_token
        )
    }
}

fn kind(m: &Media) -> &'static str {
    if m.is_video() {
        "video"
    } else {
        "photo"
    }
}

async fn file_part(http: &Client, m: &Media) -> Result<Part> {
    Ok(Part::bytes(m.bytes(http).await?.to_vec())
        .file_name(m.file_name.clone())
        .mime_str(&m.mime)?)
}

#[async_trait]
impl Platform for Telegram {
    fn name(&self) -> &'static str {
        "telegram"
    }

    fn validate(&self, post: &Post) -> Result<()> {
        let limit = if post.media.is_empty() { 4_096 } else { 1_024 };
        check_len("telegram", "text", &post.text_with_link("telegram"), limit)?;
        check_media_count("telegram", post, 10)
    }

    async fn publish(&self, ctx: &Ctx, post: &Post) -> Result<Published> {
        let base = self.base();
        let chat_id = self.0.chat_id.as_str();
        let text = post.text_with_link("telegram");

        let v = match post.media.as_slice() {
            [] => {
                create_json(
                    ctx.http
                        .post(format!("{base}/sendMessage"))
                        .json(&json!({ "chat_id": chat_id, "text": text })),
                )
                .await?
            }
            [m] => {
                let method = if m.is_video() {
                    "sendVideo"
                } else {
                    "sendPhoto"
                };
                let form = Form::new()
                    .text("chat_id", chat_id.to_string())
                    .text("caption", text)
                    .part(kind(m), file_part(&ctx.http, m).await?);
                create_json(ctx.http.post(format!("{base}/{method}")).multipart(form)).await?
            }
            items => {
                let mut form = Form::new().text("chat_id", chat_id.to_string());
                let mut group = Vec::new();
                for (i, m) in items.iter().enumerate() {
                    let mut entry =
                        json!({ "type": kind(m), "media": format!("attach://file{i}") });
                    if i == 0 {
                        entry["caption"] = Value::from(text.clone());
                    }
                    group.push(entry);
                    form = form.part(format!("file{i}"), file_part(&ctx.http, m).await?);
                }
                let form = form.text("media", Value::from(group).to_string());
                create_json(
                    ctx.http
                        .post(format!("{base}/sendMediaGroup"))
                        .multipart(form),
                )
                .await?
            }
        };

        // sendMediaGroup returns an array of messages; the first carries the caption.
        let message = match v.pointer("/result") {
            Some(Value::Array(list)) => list.first().cloned().unwrap_or(Value::Null),
            Some(single) => single.clone(),
            None => Value::Null,
        };
        let id = created_id(&message, "/message_id")?;
        let url = str_at(&message, "/chat/username").map(|u| format!("https://t.me/{u}/{id}"));
        Ok(Published { id, url })
    }

    async fn verify(&self, ctx: &Ctx) -> Result<String> {
        let base = self.base();
        let me = send_json(ctx.http.get(format!("{base}/getMe"))).await?;
        // getChat also proves the bot can see the target chat.
        let chat = send_json(
            ctx.http
                .get(format!("{base}/getChat"))
                .query(&[("chat_id", self.0.chat_id.as_str())]),
        )
        .await?;
        let chat_name = str_at(&chat, "/result/title")
            .or_else(|| str_at(&chat, "/result/username"))
            .unwrap_or(&self.0.chat_id);
        Ok(format!(
            "@{} in {chat_name}",
            id_at(&me, "/result/username")?
        ))
    }
}
