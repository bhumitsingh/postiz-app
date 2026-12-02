//! OAuth 2.0 access tokens that expire (X: 2 hours, LinkedIn: 60 days).
//!
//! Refreshed tokens are written to `<config>.tokens.json`, because refresh
//! tokens rotate: once used, the one in the config file stops working, so the
//! newest one must survive restarts. Only one process should refresh a given
//! account at a time (don't run `serve` and `run --watch` side by side).

use crate::http::{send_json, str_at};
use anyhow::{bail, Context, Result};
use chrono::{DateTime, Duration, Utc};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf};
use tokio::sync::Mutex;

pub struct Tokens {
    path: PathBuf,
    /// Held while refreshing, so concurrent posts don't burn the refresh token twice.
    lock: Mutex<()>,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    access_token: String,
    refresh_token: Option<String>,
    expires_at: DateTime<Utc>,
    /// Which configured credentials this came from ([`OAuth::source`]).
    /// When they change (another account, a new refresh token) the entry is
    /// ignored instead of posting as the old account. Missing in files
    /// written before it existed, which are trusted.
    #[serde(default)]
    source: Option<String>,
}

/// What a platform's config says about its token.
pub struct OAuth<'a> {
    pub access_token: Option<&'a str>,
    pub refresh_token: Option<&'a str>,
    pub client_id: Option<&'a str>,
    pub client_secret: Option<&'a str>,
    pub token_url: String,
    /// X takes the secret as HTTP basic auth, LinkedIn in the form body.
    pub secret_in_body: bool,
}

impl OAuth<'_> {
    /// A fingerprint of the client ID and configured refresh token: an
    /// FNV-1a hash, stable across builds, that reveals neither.
    fn source(&self) -> String {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        let parts = [
            self.client_id.unwrap_or(""),
            "\n",
            self.refresh_token.unwrap_or(""),
        ];
        for byte in parts.iter().flat_map(|p| p.bytes()) {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
        format!("{hash:016x}")
    }
}

impl Tokens {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            lock: Mutex::new(()),
        }
    }

    /// A usable access token for `account`, refreshing it when it's about to expire.
    pub async fn get(&self, http: &Client, account: &str, oauth: &OAuth<'_>) -> Result<String> {
        let source = oauth.source();
        let ours = |s: &Saved| s.source.as_ref().is_none_or(|f| *f == source);
        let can_refresh = oauth.client_id.is_some()
            && (oauth.refresh_token.is_some() || self.read()?.get(account).is_some_and(ours));
        if !can_refresh {
            return oauth.access_token.map(str::to_string).with_context(|| {
                format!("{account}: set access_token, or refresh_token and client_id")
            });
        }

        let _guard = self.lock.lock().await;
        let mut saved = self.read()?;
        if saved.get(account).is_some_and(|s| !ours(s)) {
            saved.remove(account);
        }
        if let Some(s) = saved.get(account) {
            if s.expires_at > Utc::now() + Duration::minutes(2) {
                return Ok(s.access_token.clone());
            }
        }

        // The stored refresh token is newer than the config's, which may have
        // rotated away. If it was revoked, the config may hold a fresh one.
        let stored = saved.get(account).and_then(|s| s.refresh_token.clone());
        let mut candidates: Vec<String> = stored.into_iter().collect();
        if let Some(configured) = oauth.refresh_token {
            if !candidates.iter().any(|c| c == configured) {
                candidates.push(configured.to_string());
            }
        }

        let mut last_error = None;
        for refresh_token in candidates {
            match refresh(http, oauth, &refresh_token).await {
                Ok(fresh) => {
                    let token = fresh.access_token.clone();
                    let fresh = Saved {
                        // Some providers only rotate sometimes: keep the old one then.
                        refresh_token: fresh.refresh_token.or(Some(refresh_token)),
                        source: Some(source.clone()),
                        ..fresh
                    };
                    saved.insert(account.to_string(), fresh);
                    self.write(&saved)?;
                    return Ok(token);
                }
                Err(e) => last_error = Some(e),
            }
        }
        match last_error {
            Some(e) => Err(e.context(format!("{account}: refreshing the access token failed"))),
            None => bail!("{account}: no refresh token available"),
        }
    }

    fn read(&self) -> Result<BTreeMap<String, Saved>> {
        match std::fs::read_to_string(&self.path) {
            Ok(raw) => serde_json::from_str(&raw)
                .with_context(|| format!("parsing {}", self.path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(e) => Err(e).with_context(|| format!("reading {}", self.path.display())),
        }
    }

    fn write(&self, saved: &BTreeMap<String, Saved>) -> Result<()> {
        crate::config::write_private(&self.path, &serde_json::to_vec_pretty(saved)?)
    }
}

async fn refresh(http: &Client, oauth: &OAuth<'_>, refresh_token: &str) -> Result<Saved> {
    let client_id = oauth
        .client_id
        .context("client_id is required to refresh")?;
    let mut form = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("client_id", client_id),
    ];
    let mut req = http.post(&oauth.token_url);
    match (oauth.client_secret, oauth.secret_in_body) {
        (Some(secret), true) => form.push(("client_secret", secret)),
        (Some(secret), false) => req = req.basic_auth(client_id, Some(secret)),
        (None, _) => {}
    }
    let v = send_json(req.form(&form)).await?;
    let access_token = str_at(&v, "/access_token")
        .with_context(|| format!("no access_token in the refresh response: {v}"))?
        .to_string();
    let expires_in = v.get("expires_in").and_then(|e| e.as_i64()).unwrap_or(3600);
    Ok(Saved {
        access_token,
        refresh_token: str_at(&v, "/refresh_token").map(str::to_string),
        expires_at: Utc::now() + Duration::seconds(expires_in),
        source: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn oauth<'a>(refresh_token: &'a str) -> OAuth<'a> {
        OAuth {
            access_token: None,
            refresh_token: Some(refresh_token),
            client_id: Some("client"),
            client_secret: None,
            // Nothing listens here: a refresh attempt fails at once.
            token_url: "http://127.0.0.1:9/token".into(),
            secret_in_body: false,
        }
    }

    #[tokio::test]
    async fn a_token_renewed_for_other_credentials_is_never_used() {
        let dir = std::env::temp_dir().join(format!("sp-tokens-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let tokens = Tokens::new(dir.join("poster.tokens.json"));
        let old = oauth("old-refresh");
        let saved = BTreeMap::from([(
            "x".to_string(),
            Saved {
                access_token: "old-account-token".into(),
                refresh_token: Some("rotated".into()),
                expires_at: Utc::now() + Duration::hours(1),
                source: Some(old.source()),
            },
        )]);
        tokens.write(&saved).unwrap();
        let http = Client::new();

        // Same credentials: the stored token is used.
        assert_eq!(
            tokens.get(&http, "x", &old).await.unwrap(),
            "old-account-token"
        );
        // A new refresh token was pasted: the stored one belongs to the old
        // credentials, so it refreshes with the new one instead.
        let err = tokens
            .get(&http, "x", &oauth("new-refresh"))
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("refreshing the access token failed"),
            "{err:#}"
        );
        assert!(!old.source().contains("old-refresh"));
    }
}
