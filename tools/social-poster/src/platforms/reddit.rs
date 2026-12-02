use super::{base_or, check_len, reject_video, require_public_urls, Ctx, Platform, Published};
use crate::{
    config::RedditConfig,
    http::{create_json, created_id, id_at, send_json, str_at},
    post::Post,
};
use anyhow::{bail, Result};
use async_trait::async_trait;
use reqwest::header::USER_AGENT;

pub struct Reddit(pub RedditConfig);

impl Reddit {
    fn user_agent(&self) -> String {
        // Reddit throttles generic user agents hard; it asks for this format.
        self.0.user_agent.clone().unwrap_or_else(|| {
            format!(
                "rust:social-poster:v{} (by /u/{})",
                env!("CARGO_PKG_VERSION"),
                self.0.username
            )
        })
    }

    fn api(&self) -> &str {
        base_or(&self.0.api_base, "https://oauth.reddit.com")
    }

    fn subreddit(&self) -> &str {
        self.0
            .subreddit
            .trim()
            .trim_start_matches('/')
            .trim_start_matches("r/")
            .trim_end_matches('/')
    }

    /// The URL of a link post: the post's link, else its first image.
    fn link_target<'a>(&self, post: &'a Post) -> Option<&'a str> {
        post.link
            .as_deref()
            .or_else(|| post.media.first().and_then(|m| m.public_url()))
    }

    async fn login(&self, ctx: &Ctx, ua: &str) -> Result<String> {
        let auth = base_or(&self.0.auth_base, "https://www.reddit.com");
        let v = send_json(
            ctx.http
                .post(format!("{auth}/api/v1/access_token"))
                .header(USER_AGENT, ua)
                .basic_auth(&self.0.client_id, Some(&self.0.client_secret))
                .form(&[
                    ("grant_type", "password"),
                    ("username", self.0.username.as_str()),
                    ("password", self.0.password.as_str()),
                ]),
        )
        .await?;
        // A bad password is a 200 with an `error` field.
        match str_at(&v, "/access_token") {
            Some(token) => Ok(token.to_string()),
            None => bail!(
                "reddit login failed: {}",
                str_at(&v, "/error").unwrap_or("no token returned")
            ),
        }
    }
}

#[async_trait]
impl Platform for Reddit {
    fn name(&self) -> &'static str {
        "reddit"
    }

    fn validate(&self, post: &Post) -> Result<()> {
        let Some(title) = &post.title else {
            bail!("reddit: a title is required");
        };
        check_len("reddit", "title", title, 300)?;
        check_len("reddit", "text", post.text("reddit"), 40_000)?;
        reject_video("reddit", post)?;
        require_public_urls("reddit", post)?;
        if post.media.len() > 1 && post.link.is_none() {
            eprintln!("reddit: only the first image is posted (as a link post)");
        }
        Ok(())
    }

    fn preview(&self, post: &Post) -> Vec<String> {
        let title = post.title.as_deref().unwrap_or("(no title)");
        // A link post has no body on Reddit: the text isn't sent.
        match self.link_target(post) {
            Some(url) => vec![format!("{title}\n\n[link post: {url}]")],
            None => vec![format!("{title}\n\n{}", post.text("reddit"))],
        }
    }

    async fn publish(&self, ctx: &Ctx, post: &Post) -> Result<Published> {
        let ua = self.user_agent();
        let token = self.login(ctx, &ua).await?;

        let title = post.title.as_deref().unwrap_or_default();
        let mut form = vec![
            ("api_type", "json"),
            ("sr", self.subreddit()),
            ("title", title),
            ("resubmit", "true"),
        ];
        match self.link_target(post) {
            Some(url) => form.extend([("kind", "link"), ("url", url)]),
            None => form.extend([("kind", "self"), ("text", post.text("reddit"))]),
        }

        let v = create_json(
            ctx.http
                .post(format!("{}/api/submit", self.api()))
                .header(USER_AGENT, &ua)
                .bearer_auth(&token)
                .form(&form),
        )
        .await?;

        // Rejections come back as a 200 with an errors array.
        if let Some(errors) = v.pointer("/json/errors").and_then(|e| e.as_array()) {
            if !errors.is_empty() {
                let reasons: Vec<String> = errors
                    .iter()
                    .map(|e| {
                        let code = e.get(0).and_then(|c| c.as_str()).unwrap_or("");
                        let msg = e.get(1).and_then(|c| c.as_str()).unwrap_or("");
                        format!("{code} {msg}").trim().to_string()
                    })
                    .collect();
                bail!(
                    "reddit rejected the post to r/{}: {}",
                    self.subreddit(),
                    reasons.join("; ")
                );
            }
        }

        Ok(Published {
            id: id_at(&v, "/json/data/name").or_else(|_| created_id(&v, "/json/data/id"))?,
            url: str_at(&v, "/json/data/url").map(str::to_string),
        })
    }

    async fn verify(&self, ctx: &Ctx) -> Result<String> {
        let ua = self.user_agent();
        let token = self.login(ctx, &ua).await?;
        let v = send_json(
            ctx.http
                .get(format!("{}/api/v1/me", self.api()))
                .header(USER_AGENT, &ua)
                .bearer_auth(&token),
        )
        .await?;
        Ok(format!(
            "u/{} → r/{}",
            id_at(&v, "/name")?,
            self.subreddit()
        ))
    }
}
