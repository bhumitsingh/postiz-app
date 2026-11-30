//! One file per platform, all behind the [`Platform`] trait. Adding a platform
//! means: a config struct in `config.rs`, a file here, and a line in
//! [`configured`].

mod bluesky;
mod discord;
mod facebook;
mod instagram;
mod linkedin;
mod mastodon;
mod reddit;
mod telegram;
mod x;

use crate::{config::Config, post::Post};
use anyhow::{bail, Result};
use async_trait::async_trait;
use reqwest::Client;

pub struct Published {
    pub id: String,
    pub url: Option<String>,
}

#[async_trait]
pub trait Platform: Send + Sync {
    fn name(&self) -> &'static str;

    /// Checks limits before anything is sent, so a post that one platform
    /// would reject doesn't go out half-published.
    fn validate(&self, post: &Post) -> Result<()>;

    async fn publish(&self, http: &Client, post: &Post) -> Result<Published>;
}

pub const ALL: &[&str] = &[
    "x",
    "facebook",
    "instagram",
    "reddit",
    "discord",
    "telegram",
    "mastodon",
    "bluesky",
    "linkedin",
];

pub fn configured(cfg: &Config) -> Vec<Box<dyn Platform>> {
    let mut out: Vec<Box<dyn Platform>> = Vec::new();
    if let Some(c) = &cfg.x {
        out.push(Box::new(x::X(c.clone())));
    }
    if let Some(c) = &cfg.facebook {
        out.push(Box::new(facebook::Facebook(c.clone())));
    }
    if let Some(c) = &cfg.instagram {
        out.push(Box::new(instagram::Instagram(c.clone())));
    }
    if let Some(c) = &cfg.reddit {
        out.push(Box::new(reddit::Reddit(c.clone())));
    }
    if let Some(c) = &cfg.discord {
        out.push(Box::new(discord::Discord(c.clone())));
    }
    if let Some(c) = &cfg.telegram {
        out.push(Box::new(telegram::Telegram(c.clone())));
    }
    if let Some(c) = &cfg.mastodon {
        out.push(Box::new(mastodon::Mastodon(c.clone())));
    }
    if let Some(c) = &cfg.bluesky {
        out.push(Box::new(bluesky::Bluesky(c.clone())));
    }
    if let Some(c) = &cfg.linkedin {
        out.push(Box::new(linkedin::LinkedIn(c.clone())));
    }
    out
}

/// The platforms a post goes to. Empty or `all` means every configured one.
pub fn select(cfg: &Config, targets: &[String]) -> Result<Vec<Box<dyn Platform>>> {
    let available = configured(cfg);
    let targets: Vec<String> = targets
        .iter()
        .map(|t| t.trim().to_lowercase())
        .filter(|t| !t.is_empty())
        .map(|t| if t == "twitter" { "x".to_string() } else { t })
        .collect();

    if targets.is_empty() || targets.iter().any(|t| t == "all") {
        if available.is_empty() {
            bail!("no platform is configured");
        }
        return Ok(available);
    }

    for t in &targets {
        if !ALL.contains(&t.as_str()) {
            bail!(
                "unknown platform '{t}', expected one of: {}",
                ALL.join(", ")
            );
        }
        if !available.iter().any(|p| p.name() == t) {
            match cfg.disabled.iter().find(|(name, _)| name == t) {
                Some((_, reason)) => bail!("{t} is disabled: {reason}"),
                None => bail!("{t} is not configured"),
            }
        }
    }
    Ok(available
        .into_iter()
        .filter(|p| targets.iter().any(|t| t == p.name()))
        .collect())
}

pub(crate) fn check_len(platform: &str, what: &str, text: &str, max: usize) -> Result<()> {
    let n = text.chars().count();
    if n > max {
        bail!("{platform}: {what} is {n} characters, the limit is {max}");
    }
    Ok(())
}

pub(crate) fn check_media_count(platform: &str, post: &Post, max: usize) -> Result<()> {
    if post.media.len() > max {
        bail!(
            "{platform}: {} media files, the limit is {max}",
            post.media.len()
        );
    }
    Ok(())
}

pub(crate) fn require_public_urls(platform: &str, post: &Post) -> Result<()> {
    if let Some(m) = post.media.iter().find(|m| m.public_url().is_none()) {
        bail!(
            "{platform}: media must be public http(s) URLs because {platform} downloads them itself; {} is a local file",
            m.source
        );
    }
    Ok(())
}

pub(crate) fn reject_video(platform: &str, post: &Post) -> Result<()> {
    if post.has_video() {
        bail!("{platform}: video is not supported by this tool, images only");
    }
    Ok(())
}
