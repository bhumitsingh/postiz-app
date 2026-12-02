//! Credentials file. Any string value written as `"${NAME}"` is read from the
//! environment, so secrets can stay out of the file. A platform whose
//! environment variables are missing is disabled (not an error) unless a post
//! explicitly targets it.
//!
//! The `*_base` / `*_url` overrides exist for proxies and for the tests, which
//! point every platform at a local mock server.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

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
    pub notify: Option<NotifyConfig>,

    /// Platforms dropped while loading, with the reason. Not read from the file.
    #[serde(skip)]
    pub disabled: Vec<(String, String)>,
    /// Where refreshed OAuth tokens are kept: `<config>.tokens.json`.
    #[serde(skip)]
    pub tokens_path: PathBuf,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct XConfig {
    /// OAuth 2.0 user-context token with `tweet.write users.read media.write`.
    /// These expire after 2 hours: set `refresh_token` + `client_id` (scope
    /// `offline.access`) and it's renewed automatically.
    pub access_token: Option<String>,
    pub refresh_token: Option<String>,
    pub client_id: Option<String>,
    /// Only for confidential clients.
    pub client_secret: Option<String>,
    /// 280 by default; raise it for accounts with long posts.
    pub max_chars: Option<usize>,
    pub api_base: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FacebookConfig {
    pub page_id: String,
    /// Page access token with `pages_manage_posts`.
    pub access_token: String,
    pub graph_version: Option<String>,
    pub graph_base: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstagramConfig {
    /// Instagram professional account id (not the username).
    pub user_id: String,
    /// Token with `instagram_basic` and `instagram_content_publish`.
    pub access_token: String,
    pub graph_version: Option<String>,
    pub graph_base: Option<String>,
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
    pub auth_base: Option<String>,
    pub api_base: Option<String>,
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
    pub api_base: Option<String>,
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
    pub video_service: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinkedInConfig {
    /// Token with `w_member_social` (or `w_organization_social` for pages).
    /// Expires after 60 days unless `refresh_token` is set.
    pub access_token: Option<String>,
    /// `urn:li:person:...` or `urn:li:organization:...`
    pub author: String,
    /// LinkedIn-Version header, YYYYMM.
    pub version: Option<String>,
    pub refresh_token: Option<String>,
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    pub api_base: Option<String>,
    pub token_url: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotifyConfig {
    /// A Discord or Slack incoming webhook. Scheduled posts report here.
    pub webhook_url: String,
    /// `failures` (default) or `all`.
    pub on: Option<String>,
}

impl NotifyConfig {
    pub fn wants_success(&self) -> bool {
        self.on.as_deref() == Some("all")
    }
}

pub fn load(path: &Path) -> Result<Config> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("reading config {}", path.display()))?;
    parse(&raw, path)
}

/// Like [`load`], but a file that doesn't exist yet is an empty config, so
/// the UI can start before any account is added.
pub fn load_or_empty(path: &Path) -> Result<Config> {
    if path.exists() {
        return load(path);
    }
    Ok(Config {
        tokens_path: path.with_extension("tokens.json"),
        ..Config::default()
    })
}

fn parse(raw: &str, path: &Path) -> Result<Config> {
    let mut value: toml::Value =
        toml::from_str(raw).with_context(|| format!("parsing {}", path.display()))?;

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
    config.tokens_path = path.with_extension("tokens.json");
    Ok(config)
}

/// `NAME` when a value is written as `"${NAME}"`.
fn env_name(value: &str) -> Option<&str> {
    value.strip_prefix("${").and_then(|r| r.strip_suffix('}'))
}

fn resolve_env(value: &mut toml::Value) -> Result<()> {
    match value {
        toml::Value::String(s) => {
            if let Some(name) = env_name(s) {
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

/// One setting as the UI shows it. Secrets are write-only: the UI is told
/// whether one is set, never its value.
#[derive(Debug, Serialize)]
pub struct Field {
    pub key: &'static str,
    pub label: &'static str,
    pub help: &'static str,
    pub secret: bool,
    pub required: bool,
    /// Numbers are stored as TOML integers, everything else as strings.
    pub number: bool,
    /// A fixed set of values, shown as a dropdown.
    pub choices: &'static [&'static str],
    /// Overrides almost nobody needs, folded away in the UI.
    pub advanced: bool,
}

#[derive(Debug, Serialize)]
pub struct Section {
    pub name: &'static str,
    pub label: &'static str,
    /// How to get the credentials, in a sentence or two.
    pub intro: &'static str,
    pub docs: &'static str,
    /// Step-by-step setup guide shown in the UI. URLs in a step become links.
    pub steps: &'static [&'static str],
    pub fields: &'static [Field],
    /// At least one of these keys must be set (e.g. an access token or a
    /// refresh token), for credentials that come in alternatives.
    pub one_of: &'static [&'static str],
}

const fn text(key: &'static str, label: &'static str, help: &'static str) -> Field {
    Field {
        key,
        label,
        help,
        secret: false,
        required: false,
        number: false,
        choices: &[],
        advanced: false,
    }
}

const fn secret(key: &'static str, label: &'static str, help: &'static str) -> Field {
    Field {
        secret: true,
        ..text(key, label, help)
    }
}

const fn required(f: Field) -> Field {
    Field {
        required: true,
        ..f
    }
}

const fn advanced(key: &'static str, label: &'static str, help: &'static str) -> Field {
    Field {
        advanced: true,
        ..text(key, label, help)
    }
}

const fn number(f: Field) -> Field {
    Field { number: true, ..f }
}

const fn choices(f: Field, values: &'static [&'static str]) -> Field {
    Field {
        choices: values,
        ..f
    }
}

const BASE_HELP: &str = "Only for a proxy or a test server.";

/// Every section of the config the UI can edit, in display order. Each key
/// must exist on the matching struct above (checked by a test).
pub const SECTIONS: &[Section] = &[
    Section {
        name: "x",
        label: "X",
        intro: "Create a project and app in the X developer portal, turn on OAuth 2.0 with the scopes tweet.read, tweet.write, users.read, media.write and offline.access, then authorize your account. Paste the refresh token and client ID so the token renews itself, or an access token, which lasts 2 hours.",
        docs: "https://developer.x.com/en/portal/dashboard",
        steps: &[
            "Sign in at https://developer.x.com/en/portal/dashboard with the account you want to post as. Posting needs API access on your developer account, so check which plan you're on.",
            "Open your project and its app (create both if you have none), then click \"Set up\" under \"User authentication settings\".",
            "Set \"App permissions\" to \"Read and write\". Choose \"Native App\" as the type of app (no client secret needed) or \"Web App\" (it gets a client secret). Enter any callback URL you control, such as http://127.0.0.1:8080/callback, and a website URL, then save.",
            "Copy the \"OAuth 2.0 Client ID\" from the \"Keys and tokens\" tab, plus the client secret if it's a Web App.",
            "Authorize your account with the OAuth 2.0 authorization code flow with PKCE, asking for the scopes tweet.read tweet.write users.read media.write offline.access. X's own command-line tool xurl does this (https://github.com/xdevplatform/xurl), and so does the OAuth 2.0 helper in Postman.",
            "Paste the refresh token and the client ID below (and the secret for a Web App). The tool renews the access token itself. An access token alone works too, but stops after 2 hours.",
        ],
        fields: &[
            secret("refresh_token", "Refresh token", "Renewed automatically; the newest one is kept in poster.tokens.json."),
            text("client_id", "Client ID", "OAuth 2.0 client ID of your app. Needed with a refresh token."),
            secret("client_secret", "Client secret", "Only for confidential clients."),
            secret("access_token", "Access token", "Instead of a refresh token. Expires after 2 hours."),
            number(advanced("max_chars", "Character limit", "280 unless the account can write long posts.")),
            advanced("api_base", "API base URL", BASE_HELP),
        ],
        one_of: &["access_token", "refresh_token"],
    },
    Section {
        name: "facebook",
        label: "Facebook Page",
        intro: "In the Graph API Explorer, pick your app, ask for pages_manage_posts and pages_read_engagement, then choose the Page under \"User or Page\" to get a Page access token. Exchange it for a long-lived one so it doesn't expire after an hour.",
        docs: "https://developers.facebook.com/tools/explorer/",
        steps: &[
            "At https://developers.facebook.com/apps, create an app (the \"Other\" use case, type \"Business\") while signed in as someone who manages the Page.",
            "Open the Graph API Explorer (https://developers.facebook.com/tools/explorer/) and pick your app under \"Meta App\".",
            "Under \"Permissions\", add pages_show_list, pages_read_engagement and pages_manage_posts, then click \"Generate Access Token\" and allow access to your Page.",
            "Make the token last: copy it into the Access Token Debugger (https://developers.facebook.com/tools/debug/accesstoken/), click \"Debug\", then \"Extend Access Token\", and copy the long-lived token it shows.",
            "Back in the Explorer, paste the long-lived token, run the query me/accounts and find your Page in the result. Its \"access_token\" is a Page token that doesn't expire, and its \"id\" is the Page ID.",
            "Paste both below. A user token won't work: it has to be the Page's own token.",
        ],
        fields: &[
            required(text("page_id", "Page ID", "Shown in the Page's About section, or as \"id\" in the Explorer.")),
            required(secret("access_token", "Page access token", "A Page token, not your user token.")),
            advanced("graph_version", "Graph API version", "e.g. v25.0."),
            advanced("graph_base", "Graph base URL", BASE_HELP),
        ],
        one_of: &[],
    },
    Section {
        name: "instagram",
        label: "Instagram",
        intro: "The Instagram account must be a professional account linked to a Facebook Page. In the Graph API Explorer ask for instagram_basic and instagram_content_publish; the account ID is \"instagram_business_account\" on the Page.",
        docs: "https://developers.facebook.com/tools/explorer/",
        steps: &[
            "In the Instagram app, switch the account to a professional one (Settings > Account type and tools > Switch to professional account). Creator and Business both work.",
            "Link it to a Facebook Page you manage: in the Page's settings, open \"Linked accounts\" and connect Instagram.",
            "Follow the Facebook Page steps up to the long-lived token, adding the permissions instagram_basic and instagram_content_publish when you generate it.",
            "In the Graph API Explorer, with that token, run me/accounts?fields=name,instagram_business_account and copy the \"id\" inside \"instagram_business_account\" for your Page. That number is the account ID, not your @username.",
            "Paste the account ID and the token below. Instagram fetches media from public https:// URLs, so posts need image or video links it can reach.",
        ],
        fields: &[
            required(text("user_id", "Instagram account ID", "A number, not the @username.")),
            required(secret("access_token", "Access token", "With instagram_basic and instagram_content_publish.")),
            advanced("graph_version", "Graph API version", "e.g. v25.0."),
            advanced("graph_base", "Graph base URL", BASE_HELP),
        ],
        one_of: &[],
    },
    Section {
        name: "reddit",
        label: "Reddit",
        intro: "At reddit.com/prefs/apps, create an app of type \"script\" (any redirect URI works). The client ID is the string under the app's name.",
        docs: "https://www.reddit.com/prefs/apps",
        steps: &[
            "Sign in to Reddit as the account that should post, then open https://www.reddit.com/prefs/apps.",
            "Click \"create another app\" (or \"are you a developer? create an app\").",
            "Give it a name, select \"script\", and enter http://localhost:8080 as the redirect URI. It's never used. Click \"create app\".",
            "The client ID is the short string under \"personal use script\" below the app's name. The client secret is next to \"secret\".",
            "Enter the account's username and password. Script apps don't work with two-factor login, so use an account without it, ideally one made for posting.",
            "Choose the subreddit. The account has to be allowed to post there, and many subreddits restrict new accounts, so try a test subreddit of your own first.",
        ],
        fields: &[
            required(text("client_id", "Client ID", "Under \"personal use script\".")),
            required(secret("client_secret", "Client secret", "")),
            required(text("username", "Username", "The account the app belongs to.")),
            required(secret("password", "Password", "Accounts with two-factor login can't use script apps.")),
            required(text("subreddit", "Subreddit", "Where posts go, e.g. test or r/test.")),
            advanced("user_agent", "User agent", "Sent to Reddit; defaults to social-poster/<version> by u/<username>."),
            advanced("auth_base", "Auth base URL", BASE_HELP),
            advanced("api_base", "API base URL", BASE_HELP),
        ],
        one_of: &[],
    },
    Section {
        name: "discord",
        label: "Discord",
        intro: "In the channel's settings, open Integrations > Webhooks > New Webhook and copy its URL. Anyone with the URL can post to the channel, so it's treated as a secret.",
        docs: "https://support.discord.com/hc/en-us/articles/228383668",
        steps: &[
            "You need the \"Manage Webhooks\" permission on the server.",
            "Open the channel's settings (the gear next to its name), then Integrations > Webhooks > New Webhook.",
            "Give the webhook a name and avatar if you like, check the channel, and click \"Copy Webhook URL\".",
            "Paste it below. Anyone with this URL can post to the channel, so keep it private.",
            "Optional: to link to posted messages, turn on Developer Mode (User Settings > Advanced), right-click the server icon and choose \"Copy Server ID\".",
        ],
        fields: &[
            required(secret("webhook_url", "Webhook URL", "https://discord.com/api/webhooks/…")),
            text("username", "Display name", "Overrides the webhook's name on each message."),
            text("guild_id", "Server ID", "Only used to link to the posted message."),
        ],
        one_of: &[],
    },
    Section {
        name: "telegram",
        label: "Telegram",
        intro: "Message @BotFather, send /newbot and copy the token. Add the bot to your channel as an admin that can post.",
        docs: "https://t.me/BotFather",
        steps: &[
            "Open a chat with @BotFather (https://t.me/BotFather) and send /newbot.",
            "Choose a display name, then a username ending in \"bot\". BotFather replies with the token, which looks like 123456789:AA…",
            "Add the bot to your channel as an administrator with the \"Post messages\" right (channel info > Administrators > Add Admin). For a group, add it as a member.",
            "For a public channel, the chat is its @username. For a private channel or a group, post a message there after adding the bot, then open api.telegram.org/bot<token>/getUpdates in your browser with your token in place of <token>, and copy the \"id\" under \"chat\". It's a negative number like -1001234567890.",
            "Paste the token and the chat below.",
        ],
        fields: &[
            required(secret("bot_token", "Bot token", "Looks like 123456:ABC-…")),
            required(text("chat_id", "Chat", "@channelname, or a numeric chat ID for groups.")),
            advanced("api_base", "API base URL", BASE_HELP),
        ],
        one_of: &[],
    },
    Section {
        name: "mastodon",
        label: "Mastodon",
        intro: "On your server, open Preferences > Development > New application, tick write:statuses, write:media and read:accounts, save, and copy \"Your access token\".",
        docs: "https://docs.joinmastodon.org/client/token/",
        steps: &[
            "Sign in on your Mastodon server's website and open Preferences > Development.",
            "Click \"New application\" and give it a name such as social-poster. The redirect URI can stay as it is.",
            "Under \"Scopes\", tick read:accounts, write:statuses and write:media. You can untick everything else.",
            "Click \"Submit\", open the application, and copy \"Your access token\".",
            "Below, enter your server's address (such as https://mastodon.social) and the token.",
        ],
        fields: &[
            required(text("instance", "Server", "e.g. https://mastodon.social")),
            required(secret("access_token", "Access token", "")),
            choices(text("visibility", "Visibility", "The account default when not set."), &["public", "unlisted", "private", "direct"]),
            number(advanced("max_chars", "Character limit", "500 unless your server allows more.")),
        ],
        one_of: &[],
    },
    Section {
        name: "bluesky",
        label: "Bluesky",
        intro: "In Settings > Privacy and security > App passwords, add an app password. Don't use your account password.",
        docs: "https://bsky.app/settings/app-passwords",
        steps: &[
            "Open https://bsky.app/settings/app-passwords (Settings > Privacy and security > App passwords).",
            "Click \"Add App Password\", name it social-poster, and leave direct message access off.",
            "Copy the password. It's shown only once and looks like xxxx-xxxx-xxxx-xxxx.",
            "Below, enter your handle without the @ (such as you.bsky.social) and the app password. Never enter your main account password here.",
            "On a self-hosted PDS, also set its address under Advanced.",
        ],
        fields: &[
            required(text("identifier", "Handle", "e.g. you.bsky.social, or the account email.")),
            required(secret("app_password", "App password", "xxxx-xxxx-xxxx-xxxx")),
            advanced("service", "PDS server", "Your PDS, if it isn't bsky.social."),
            advanced("video_service", "Video service URL", BASE_HELP),
        ],
        one_of: &[],
    },
    Section {
        name: "linkedin",
        label: "LinkedIn",
        intro: "Create an app at linkedin.com/developers, add the \"Share on LinkedIn\" product, and generate a token with w_member_social in the OAuth token tool. Tokens last 60 days; apps approved for refresh tokens can renew automatically.",
        docs: "https://www.linkedin.com/developers/tools/oauth/token-generator",
        steps: &[
            "At https://www.linkedin.com/developers/apps, click \"Create app\". LinkedIn asks for a Page to associate it with; any Page you admin works.",
            "On the app's \"Products\" tab, request \"Share on LinkedIn\" and \"Sign In with LinkedIn using OpenID Connect\".",
            "Open the token generator (https://www.linkedin.com/developers/tools/oauth/token-generator), pick your app, tick openid, profile and w_member_social, and click \"Request access token\".",
            "Copy the token. To find your author ID, call https://api.linkedin.com/v2/userinfo with the token as a Bearer header (for example with curl). The \"sub\" value goes after urn:li:person:, giving urn:li:person:<sub>.",
            "Paste the author and token below. Tokens last 60 days, so set a reminder to make a new one. Posting as a company Page needs w_organization_social, which LinkedIn grants only after reviewing your app.",
        ],
        fields: &[
            required(text("author", "Author", "urn:li:person:… for you, or urn:li:organization:… for a page.")),
            secret("access_token", "Access token", "With w_member_social."),
            secret("refresh_token", "Refresh token", "Only for apps LinkedIn approved for refresh tokens."),
            text("client_id", "Client ID", "Needed with a refresh token."),
            secret("client_secret", "Client secret", "Needed with a refresh token."),
            advanced("version", "API version", "LinkedIn-Version header, YYYYMM."),
            advanced("api_base", "API base URL", BASE_HELP),
            advanced("token_url", "Token URL", BASE_HELP),
        ],
        one_of: &["access_token", "refresh_token"],
    },
    Section {
        name: "notify",
        label: "Failure alerts",
        intro: "Get a message in Discord or Slack when a scheduled post fails or may need checking. Paste an incoming webhook URL.",
        docs: "https://api.slack.com/messaging/webhooks",
        steps: &[
            "Discord: in the channel for alerts, open Edit Channel > Integrations > Webhooks > New Webhook and click \"Copy Webhook URL\".",
            "Slack: at https://api.slack.com/apps, click \"Create New App\" > \"From scratch\", open \"Incoming Webhooks\", turn it on, click \"Add New Webhook to Workspace\", pick the channel, and copy the URL.",
            "Paste the URL below. Alerts cover scheduled posts only; choose \"all\" to also hear about successes.",
        ],
        fields: &[
            required(secret("webhook_url", "Webhook URL", "A Discord or Slack incoming webhook.")),
            choices(text("on", "Report", "failures (default), or all to also report successes."), &["failures", "all"]),
        ],
        one_of: &[],
    },
];

pub fn section(name: &str) -> Result<&'static Section> {
    SECTIONS
        .iter()
        .find(|s| s.name == name)
        .with_context(|| format!("unknown section '{name}'"))
}

/// What the file holds for one setting, without giving secrets away.
#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Stored {
    /// Read from this environment variable (`"${NAME}"`).
    Env(String),
    /// A secret is saved in the file.
    Secret,
    Value(String),
}

/// The sections present in the config file and what each field holds.
pub fn stored(path: &Path) -> Result<BTreeMap<&'static str, BTreeMap<&'static str, Stored>>> {
    let doc = read_doc(path)?;
    let mut out = BTreeMap::new();
    for s in SECTIONS {
        let Some(table) = doc.get(s.name).and_then(|i| i.as_table_like()) else {
            continue;
        };
        let fields = s
            .fields
            .iter()
            .filter_map(|f| {
                let item = table.get(f.key)?;
                let value = match item.as_str() {
                    Some(v) => match env_name(v) {
                        Some(name) => Stored::Env(name.to_string()),
                        None if f.secret => Stored::Secret,
                        None => Stored::Value(v.to_string()),
                    },
                    None if f.secret => Stored::Secret,
                    None => Stored::Value(item.as_integer()?.to_string()),
                };
                Some((f.key, value))
            })
            .collect();
        out.insert(s.name, fields);
    }
    Ok(out)
}

/// Sets and removes fields of one section, keeping the rest of the file
/// (comments included) as it was. The result must load, or nothing is written.
pub fn save_section(
    path: &Path,
    name: &str,
    set: &BTreeMap<String, String>,
    unset: &[String],
) -> Result<()> {
    let sec = section(name)?;
    let mut doc = read_doc(path)?;
    if doc.get(name).is_none() {
        doc.insert(name, toml_edit::table());
    }
    let table = doc[name]
        .as_table_like_mut()
        .with_context(|| format!("[{name}] in {} isn't a table", path.display()))?;

    for key in unset {
        field(sec, key)?;
        table.remove(key);
    }
    for (key, value) in set {
        let f = field(sec, key)?;
        let value = value.trim();
        if value.is_empty() {
            bail!("{}: {} is empty", sec.label, f.label);
        }
        if !f.choices.is_empty() && !f.choices.contains(&value) {
            bail!(
                "{}: {} must be one of {}",
                sec.label,
                f.label,
                f.choices.join(", ")
            );
        }
        let item = if f.number {
            let n: i64 =
                value.parse().ok().filter(|n| *n > 0).with_context(|| {
                    format!("{}: {} must be a whole number", sec.label, f.label)
                })?;
            toml_edit::value(n)
        } else {
            toml_edit::value(value)
        };
        // Keep a comment written after the old value on the same line.
        let mut item = item;
        if let (Some(old), Some(new)) = (
            table
                .get(key)
                .and_then(|old| old.as_value())
                .map(|v| v.decor().clone()),
            item.as_value_mut(),
        ) {
            *new.decor_mut() = old;
        }
        table.insert(key, item);
    }

    let missing: Vec<_> = sec
        .fields
        .iter()
        .filter(|f| f.required && table.get(f.key).is_none())
        .map(|f| f.label)
        .collect();
    if !missing.is_empty() {
        bail!(
            "{}: {} required",
            sec.label,
            missing.join(", ") + if missing.len() == 1 { " is" } else { " are" }
        );
    }

    if !sec.one_of.is_empty() && !sec.one_of.iter().any(|k| table.get(k).is_some()) {
        let labels: Vec<_> = sec
            .one_of
            .iter()
            .filter_map(|k| sec.fields.iter().find(|f| f.key == *k))
            .map(|f| f.label)
            .collect();
        bail!("{}: set the {}", sec.label, labels.join(" or the "));
    }
    if table.is_empty() {
        bail!("{}: nothing to save", sec.label);
    }

    let raw = doc.to_string();
    // Serde's message can quote a value from any section, maybe a secret.
    if let Err(e) = parse(&raw, path) {
        eprintln!("not saving {}: {e:#}", path.display());
        bail!(
            "the file wouldn't load after this change: a setting in {} has the wrong type; fix it in an editor",
            path.display()
        );
    }
    write_private(path, raw.as_bytes())
}

/// Removes a whole section. Returns false when it wasn't there.
pub fn remove_section(path: &Path, name: &str) -> Result<bool> {
    section(name)?;
    let mut doc = read_doc(path)?;
    if doc.remove(name).is_none() {
        return Ok(false);
    }
    write_private(path, doc.to_string().as_bytes())?;
    Ok(true)
}

fn field(section: &Section, key: &str) -> Result<&'static Field> {
    section
        .fields
        .iter()
        .find(|f| f.key == key)
        .with_context(|| format!("{} has no setting '{key}'", section.label))
}

fn read_doc(path: &Path) -> Result<toml_edit::DocumentMut> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    // The parser's message quotes the broken line, which may hold a secret.
    raw.parse().map_err(|e: toml_edit::TomlError| {
        let line = e.span().map(|s| raw[..s.start].lines().count().max(1));
        anyhow::anyhow!(
            "{} has a syntax error{}; fix it in an editor first",
            path.display(),
            line.map(|l| format!(" on line {l}")).unwrap_or_default()
        )
    })
}

/// Writes a file only its owner can read, created that way from the start so
/// it's never readable by others, then moved into place in one step.
pub fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;

    // Per process, so two processes writing the same file never share one.
    let mut tmp_name = path.as_os_str().to_owned();
    tmp_name.push(format!(".{}.tmp", std::process::id()));
    let tmp = PathBuf::from(tmp_name);
    let _ = std::fs::remove_file(&tmp);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(&tmp)
        .and_then(|mut f| f.write_all(bytes))
        .with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sp-config-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("poster.toml")
    }

    #[test]
    fn every_editable_field_exists_in_the_config_structs() {
        let mut raw = String::new();
        for s in SECTIONS {
            raw.push_str(&format!("[{}]\n", s.name));
            for f in s.fields {
                let value = match (f.number, f.choices.first()) {
                    (true, _) => "5".to_string(),
                    (_, Some(c)) => format!("\"{c}\""),
                    _ => "\"v\"".to_string(),
                };
                raw.push_str(&format!("{} = {value}\n", f.key));
            }
        }
        let cfg = parse(&raw, Path::new("test.toml")).unwrap();
        assert!(cfg.disabled.is_empty());
        assert_eq!(SECTIONS.len(), crate::platforms::ALL.len() + 1);
    }

    #[test]
    fn saving_keeps_comments_and_never_reports_secret_values() {
        let path = scratch("save");
        std::fs::write(
            &path,
            "# my accounts\n[discord]\nwebhook_url = \"${HOOK}\" # from env\n\n[telegram]\nbot_token = \"123:abc\"\nchat_id = \"@me\"\n",
        )
        .unwrap();

        let set = BTreeMap::from([
            ("identifier".to_string(), "me.bsky.social".to_string()),
            ("app_password".to_string(), " abcd-efgh ".to_string()),
        ]);
        save_section(&path, "bluesky", &set, &[]).unwrap();
        save_section(&path, "telegram", &BTreeMap::new(), &[]).unwrap();

        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(
            raw.starts_with("# my accounts\n[discord]\nwebhook_url = \"${HOOK}\" # from env\n"),
            "{raw}"
        );
        assert!(raw.contains("app_password = \"abcd-efgh\""), "{raw}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        let stored = stored(&path).unwrap();
        assert!(matches!(&stored["discord"]["webhook_url"], Stored::Env(n) if n == "HOOK"));
        assert!(matches!(stored["telegram"]["bot_token"], Stored::Secret));
        assert!(matches!(&stored["telegram"]["chat_id"], Stored::Value(v) if v == "@me"));
        assert!(matches!(stored["bluesky"]["app_password"], Stored::Secret));
        let json = serde_json::to_string(&stored).unwrap();
        assert!(
            !json.contains("123:abc") && !json.contains("abcd-efgh"),
            "{json}"
        );
    }

    #[test]
    fn a_save_that_would_break_the_config_writes_nothing() {
        let path = scratch("reject");
        let before = "[telegram]\nbot_token = \"t\"\nchat_id = \"@me\"\n";
        std::fs::write(&path, before).unwrap();
        let one = |k: &str, v: &str| BTreeMap::from([(k.to_string(), v.to_string())]);

        let err =
            save_section(&path, "telegram", &BTreeMap::new(), &["chat_id".into()]).unwrap_err();
        assert!(format!("{err:#}").contains("Chat is required"), "{err:#}");
        let err = save_section(&path, "telegram", &one("password", "x"), &[]).unwrap_err();
        assert!(
            format!("{err:#}").contains("no setting 'password'"),
            "{err:#}"
        );
        let err = save_section(&path, "facebook", &one("page_id", "1"), &[]).unwrap_err();
        assert!(
            format!("{err:#}").contains("Page access token is required"),
            "{err:#}"
        );
        let err = save_section(&path, "mastodon", &one("visibility", "everyone"), &[]).unwrap_err();
        assert!(format!("{err:#}").contains("must be one of"), "{err:#}");
        assert!(save_section(&path, "nope", &BTreeMap::new(), &[]).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);

        assert!(remove_section(&path, "telegram").unwrap());
        assert!(!remove_section(&path, "telegram").unwrap());
        assert!(parse(&std::fs::read_to_string(&path).unwrap(), &path)
            .unwrap()
            .telegram
            .is_none());
    }

    #[test]
    fn edits_keep_inline_comments_and_numbers_show_as_numbers() {
        let path = scratch("inline");
        std::fs::write(
            &path,
            "[mastodon]\ninstance = \"https://a.example\" # main\naccess_token = \"t\"\nmax_chars = 1000 # long posts\n",
        )
        .unwrap();
        let set = BTreeMap::from([("instance".to_string(), "https://b.example".to_string())]);
        save_section(&path, "mastodon", &set, &[]).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(
            raw.contains("instance = \"https://b.example\" # main\n"),
            "{raw}"
        );
        let stored = stored(&path).unwrap();
        assert!(matches!(&stored["mastodon"]["max_chars"], Stored::Value(v) if v == "1000"));
    }

    #[test]
    fn credentials_that_come_in_alternatives_need_one_of_them() {
        let path = scratch("one-of");
        let one = |k: &str, v: &str| BTreeMap::from([(k.to_string(), v.to_string())]);
        let err = save_section(&path, "x", &BTreeMap::new(), &[]).unwrap_err();
        assert!(
            format!("{err:#}").contains("set the Access token or the Refresh token"),
            "{err:#}"
        );
        assert!(save_section(&path, "x", &one("client_id", "c"), &[]).is_err());
        assert!(!path.exists());
        save_section(&path, "x", &one("access_token", "a"), &[]).unwrap();
    }

    #[test]
    fn a_broken_section_elsewhere_is_reported_without_its_value() {
        let path = scratch("other-broken");
        std::fs::write(&path, "[reddit]\npassword = 12345\n").unwrap();
        let set = BTreeMap::from([
            ("bot_token".to_string(), "t".to_string()),
            ("chat_id".to_string(), "@me".to_string()),
        ]);
        let err = format!(
            "{:#}",
            save_section(&path, "telegram", &set, &[]).unwrap_err()
        );
        assert!(
            err.contains("wrong type") && !err.contains("12345"),
            "{err}"
        );
    }

    #[test]
    fn syntax_errors_are_reported_without_quoting_the_file() {
        let path = scratch("syntax");
        std::fs::write(&path, "[x]\naccess_token = \"secret-value\nclient_id = 1\n").unwrap();
        let err = format!("{:#}", stored(&path).unwrap_err());
        assert!(err.contains("syntax error on line"), "{err}");
        assert!(!err.contains("secret-value"), "{err}");
    }

    #[test]
    fn a_missing_file_is_an_empty_config_for_the_ui() {
        let path = scratch("missing");
        let cfg = load_or_empty(&path).unwrap();
        assert!(cfg.x.is_none() && cfg.disabled.is_empty());
        assert!(stored(&path).unwrap().is_empty());
        assert!(load(&path).is_err());
    }
}
