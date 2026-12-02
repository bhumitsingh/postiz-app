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

use crate::{config::Config, post::Post, tokens::Tokens};
use anyhow::{bail, Result};
use async_trait::async_trait;
use reqwest::Client;
use std::sync::Arc;
use unicode_segmentation::UnicodeSegmentation;

/// What every publish call gets: the HTTP client and the OAuth token store.
pub struct Ctx {
    pub http: Client,
    pub tokens: Arc<Tokens>,
}

#[derive(Debug)]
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

    async fn publish(&self, ctx: &Ctx, post: &Post) -> Result<Published>;

    /// The text of each post this platform will send, for dry runs and the
    /// UI preview. More than one when it becomes a thread.
    fn preview(&self, post: &Post) -> Vec<String> {
        vec![post.text_with_link(self.name())]
    }

    /// Checks the credentials with a read-only call and returns the account
    /// name. Never posts anything.
    async fn verify(&self, ctx: &Ctx) -> Result<String>;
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

/// How a platform measures text length.
pub(crate) type Counter = fn(&str) -> usize;

pub(crate) fn chars(text: &str) -> usize {
    text.chars().count()
}

/// What people see as one character: an emoji with skin tone is one.
pub(crate) fn graphemes(text: &str) -> usize {
    text.graphemes(true).count()
}

/// X's weighting (twitter-text v3): any URL is 23, Latin and other light
/// scripts count 1 per character, everything else (CJK, emoji) counts 2.
pub(crate) fn x_weighted(text: &str) -> usize {
    fn weigh(s: &str) -> usize {
        s.graphemes(true)
            .map(|g| {
                let c = g.chars().next().map_or(0, |c| c as u32);
                let light = matches!(c, 0..=4351 | 8192..=8205 | 8208..=8223 | 8242..=8247);
                if light {
                    1
                } else {
                    2
                }
            })
            .sum()
    }
    with_urls_as(text, 23, weigh)
}

/// Mastodon counts every URL as 23 characters, whatever its length.
pub(crate) fn mastodon_chars(text: &str) -> usize {
    with_urls_as(text, 23, chars)
}

fn with_urls_as(text: &str, url_len: usize, rest: fn(&str) -> usize) -> usize {
    let mut total = 0;
    let mut last = 0;
    for (start, end) in find_urls(text) {
        total += rest(&text[last..start]) + url_len;
        last = end;
    }
    total + rest(&text[last..])
}

/// Byte ranges of the http(s) URLs in a text, without trailing punctuation.
pub(crate) fn find_urls(text: &str) -> Vec<(usize, usize)> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(pos) = text[from..].find("http") {
        let start = from + pos;
        let rest = &text[start..];
        if !rest.starts_with("https://") && !rest.starts_with("http://") {
            from = start + 4;
            continue;
        }
        let len = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let uri = rest[..len].trim_end_matches(['.', ',', ';', ':', '!', '?', ')', '"', '\'']);
        let end = start + uri.len();
        found.push((start, end));
        from = end.max(start + 4);
    }
    found
}

/// The text of each post a platform will send: one, or several when thread
/// mode is on and the text is too long. Validation and publishing both call
/// this, so they always agree.
pub(crate) fn text_parts(
    platform: &str,
    post: &Post,
    max: usize,
    count: Counter,
) -> Result<Vec<String>> {
    let text = post.text_with_link(platform);
    let n = count(&text);
    if n <= max {
        return Ok(vec![text]);
    }
    if !post.thread || max < 20 {
        bail!("{platform}: text is {n} characters, the limit is {max} (thread mode can split it)");
    }
    Ok(split_thread(&text, max, count))
}

/// Splits at word boundaries and numbers the parts (`1/3`). A single word
/// longer than a part is cut.
pub(crate) fn split_thread(text: &str, max: usize, count: Counter) -> Vec<String> {
    // Room for the " 12/34" suffix.
    let budget = max - 7;
    let mut parts: Vec<String> = Vec::new();
    let mut current = String::new();

    for word in text.split_inclusive(char::is_whitespace) {
        if count(format!("{current}{word}").trim_end()) <= budget {
            current.push_str(word);
            continue;
        }
        if !current.trim().is_empty() {
            parts.push(current.trim_end().to_string());
        }
        current = String::new();
        for g in word.graphemes(true) {
            if !current.is_empty() && count(format!("{current}{g}").trim_end()) > budget {
                parts.push(current.trim_end().to_string());
                current = String::new();
            }
            current.push_str(g);
        }
    }
    if !current.trim().is_empty() {
        parts.push(current.trim_end().to_string());
    }

    let total = parts.len();
    if total <= 1 {
        return parts;
    }
    parts
        .into_iter()
        .enumerate()
        .map(|(i, p)| format!("{p} {}/{total}", i + 1))
        .collect()
}

pub(crate) fn check_len(platform: &str, what: &str, text: &str, max: usize) -> Result<()> {
    let n = chars(text);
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
        bail!("{platform}: video is not supported here, images only");
    }
    Ok(())
}

pub(crate) fn video_alone(platform: &str, post: &Post) -> Result<()> {
    if post.has_video() && post.media.len() > 1 {
        bail!("{platform}: a video must be the only media in the post");
    }
    Ok(())
}

pub(crate) fn base_or<'a>(configured: &'a Option<String>, default: &'a str) -> &'a str {
    configured
        .as_deref()
        .unwrap_or(default)
        .trim_end_matches('/')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x_counts_urls_as_23_and_wide_characters_as_2() {
        assert_eq!(x_weighted("hello"), 5);
        assert_eq!(
            x_weighted("see https://example.com/a/very/long/path/indeed"),
            4 + 23
        );
        assert_eq!(x_weighted("日本"), 4);
        assert_eq!(x_weighted("👍🏽"), 2);
        assert_eq!(graphemes("👨‍👩‍👧"), 1);
        assert_eq!(
            mastodon_chars("a https://example.com/long-path-here"),
            2 + 23
        );
    }

    #[test]
    fn urls_drop_trailing_punctuation() {
        let text = "héllo https://a.example/x, and http://b.example.";
        let urls: Vec<&str> = find_urls(text).iter().map(|&(s, e)| &text[s..e]).collect();
        assert_eq!(urls, ["https://a.example/x", "http://b.example"]);
        assert!(find_urls("no links, just httpish words").is_empty());
    }

    #[test]
    fn threads_split_on_words_and_fit() {
        let text = "word ".repeat(100);
        let parts = split_thread(text.trim(), 50, chars);
        assert!(parts.len() > 1);
        for (i, p) in parts.iter().enumerate() {
            assert!(chars(p) <= 50, "{p:?}");
            assert!(p.ends_with(&format!(" {}/{}", i + 1, parts.len())));
            assert!(!p.contains("wo rd"));
        }
        let long_word = "a".repeat(120);
        assert!(split_thread(&long_word, 50, chars)
            .iter()
            .all(|p| chars(p) <= 50));
        assert_eq!(split_thread("short", 50, chars), ["short"]);
    }
}
