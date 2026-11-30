use super::{check_len, reject_video, require_public_urls, Platform, Published};
use crate::{
    config::RedditConfig,
    http::{id_at, send_json, str_at},
    post::Post,
};
use anyhow::{bail, Result};
use async_trait::async_trait;
use reqwest::{header::USER_AGENT, Client};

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
}

#[async_trait]
impl Platform for Reddit {
    fn name(&self) -> &'static str {
        "reddit"
    }

    fn validate(&self, post: &Post) -> Result<()> {
        let Some(title) = &post.title else {
            bail!("reddit: a title is required (--title, or `title` in the queue)");
        };
        check_len("reddit", "title", title, 300)?;
        check_len("reddit", "text", &post.text, 40_000)?;
        reject_video("reddit", post)?;
        require_public_urls("reddit", post)?;
        if post.media.len() > 1 && post.link.is_none() {
            eprintln!("reddit: only the first image is posted (as a link post)");
        }
        Ok(())
    }

    async fn publish(&self, http: &Client, post: &Post) -> Result<Published> {
        let ua = self.user_agent();

        let auth = send_json(
            http.post("https://www.reddit.com/api/v1/access_token")
                .header(USER_AGENT, &ua)
                .basic_auth(&self.0.client_id, Some(&self.0.client_secret))
                .form(&[
                    ("grant_type", "password"),
                    ("username", self.0.username.as_str()),
                    ("password", self.0.password.as_str()),
                ]),
        )
        .await?;
        // A bad password is a 200 with an `error` field.
        let Some(token) = str_at(&auth, "/access_token") else {
            bail!(
                "reddit login failed: {}",
                str_at(&auth, "/error").unwrap_or("no token returned")
            );
        };

        let title = post.title.as_deref().unwrap_or_default();
        let mut form = vec![
            ("api_type", "json"),
            ("sr", self.subreddit()),
            ("title", title),
            ("resubmit", "true"),
        ];
        match self.link_target(post) {
            Some(url) => form.extend([("kind", "link"), ("url", url)]),
            None => form.extend([("kind", "self"), ("text", post.text.as_str())]),
        }

        let v = send_json(
            http.post("https://oauth.reddit.com/api/submit")
                .header(USER_AGENT, &ua)
                .bearer_auth(token)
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
            id: id_at(&v, "/json/data/name").or_else(|_| id_at(&v, "/json/data/id"))?,
            url: str_at(&v, "/json/data/url").map(str::to_string),
        })
    }
}
