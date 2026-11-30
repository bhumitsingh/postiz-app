//! Credentials file. Any string value written as `"${NAME}"` is read from the
//! environment, so secrets can stay out of the file. A platform whose
//! environment variables are missing is disabled (not an error) unless a post
//! explicitly targets it.

use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::Path;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub x: Option<XConfig>,
    pub facebook: Option<FacebookConfig>,
    pub instagram: Option<InstagramConfig>,
    pub reddit: Option<RedditConfig>,
    pub discord: Option<DiscordConfig>,
    pub telegram: Option<TelegramConfig>,
    pub mastodon: Option<MastodonConfig>,
    pub bluesky: Option<BlueskyConfig>,
    pub linkedin: Option<LinkedInConfig>,

    /// Platforms dropped while loading, with the reason. Not read from the file.
    #[serde(skip)]
    pub disabled: Vec<(String, String)>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct XConfig {
    /// OAuth 2.0 user-context token with `tweet.write users.read media.write`.
    pub access_token: String,
    /// 280 by default; raise it for accounts with long posts.
    pub max_chars: Option<usize>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FacebookConfig {
    pub page_id: String,
    /// Page access token with `pages_manage_posts`.
    pub access_token: String,
    pub graph_version: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstagramConfig {
    /// Instagram professional account id (not the username).
    pub user_id: String,
    /// Token with `instagram_basic` and `instagram_content_publish`.
    pub access_token: String,
    pub graph_version: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RedditConfig {
    /// A "script" app from https://www.reddit.com/prefs/apps
    pub client_id: String,
    pub client_secret: String,
    pub username: String,
    pub password: String,
    /// Default subreddit, with or without the `r/` prefix.
    pub subreddit: String,
    pub user_agent: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscordConfig {
    pub webhook_url: String,
    pub username: Option<String>,
    /// Only used to build a link to the message in the output.
    pub guild_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TelegramConfig {
    pub bot_token: String,
    /// `@channelname` or a numeric chat id.
    pub chat_id: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MastodonConfig {
    /// e.g. `https://mastodon.social`
    pub instance: String,
    pub access_token: String,
    /// public, unlisted, private or direct. Uses the account default when unset.
    pub visibility: Option<String>,
    pub max_chars: Option<usize>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlueskyConfig {
    /// Handle or email.
    pub identifier: String,
    /// An app password from Settings > App passwords, not the account password.
    pub app_password: String,
    pub service: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinkedInConfig {
    /// Token with `w_member_social` (or `w_organization_social` for pages).
    pub access_token: String,
    /// `urn:li:person:...` or `urn:li:organization:...`
    pub author: String,
    /// LinkedIn-Version header, YYYYMM.
    pub version: Option<String>,
}

pub fn load(path: &Path) -> Result<Config> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("reading config {}", path.display()))?;
    let mut value: toml::Value =
        toml::from_str(&raw).with_context(|| format!("parsing {}", path.display()))?;

    let mut disabled = Vec::new();
    if let toml::Value::Table(table) = &mut value {
        let names: Vec<String> = table.keys().cloned().collect();
        for name in names {
            let section = table.get_mut(&name).expect("key just listed");
            if let Err(reason) = resolve_env(section) {
                table.remove(&name);
                disabled.push((name, format!("{reason:#}")));
            }
        }
    }

    let mut config: Config = value
        .try_into()
        .with_context(|| format!("invalid config in {}", path.display()))?;
    config.disabled = disabled;
    Ok(config)
}

fn resolve_env(value: &mut toml::Value) -> Result<()> {
    match value {
        toml::Value::String(s) => {
            if let Some(name) = s.strip_prefix("${").and_then(|r| r.strip_suffix('}')) {
                *s = std::env::var(name)
                    .ok()
                    .filter(|v| !v.is_empty())
                    .with_context(|| format!("environment variable {name} is not set"))?;
            }
        }
        toml::Value::Table(table) => {
            for (_, v) in table.iter_mut() {
                resolve_env(v)?;
            }
        }
        toml::Value::Array(items) => {
            for v in items {
                resolve_env(v)?;
            }
        }
        _ => {}
    }
    Ok(())
}
