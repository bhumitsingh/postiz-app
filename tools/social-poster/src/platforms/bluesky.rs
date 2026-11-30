use super::{check_len, check_media_count, reject_video, Platform, Published};
use crate::{
    config::BlueskyConfig,
    http::{id_at, send_json},
    post::Post,
};
use anyhow::{bail, Result};
use async_trait::async_trait;
use chrono::{SecondsFormat, Utc};
use reqwest::{header::CONTENT_TYPE, Client};
use serde_json::{json, Value};

const MAX_IMAGE_BYTES: usize = 1_000_000;

pub struct Bluesky(pub BlueskyConfig);

#[async_trait]
impl Platform for Bluesky {
    fn name(&self) -> &'static str {
        "bluesky"
    }

    fn validate(&self, post: &Post) -> Result<()> {
        // The real limit is 300 graphemes; chars is a slightly stricter count.
        check_len("bluesky", "text", &post.text_with_link(), 300)?;
        check_media_count("bluesky", post, 4)?;
        reject_video("bluesky", post)
    }

    async fn publish(&self, http: &Client, post: &Post) -> Result<Published> {
        let service = self
            .0
            .service
            .as_deref()
            .unwrap_or("https://bsky.social")
            .trim_end_matches('/');

        let session = send_json(
            http.post(format!("{service}/xrpc/com.atproto.server.createSession"))
                .json(&json!({ "identifier": self.0.identifier, "password": self.0.app_password })),
        )
        .await?;
        let jwt = id_at(&session, "/accessJwt")?;
        let did = id_at(&session, "/did")?;
        let handle = id_at(&session, "/handle")?;

        let mut images = Vec::new();
        for m in &post.media {
            let bytes = m.bytes(http).await?;
            if bytes.len() > MAX_IMAGE_BYTES {
                bail!(
                    "bluesky: {} is {} KB, images must be under 1 MB",
                    m.source,
                    bytes.len() / 1000
                );
            }
            let v = send_json(
                http.post(format!("{service}/xrpc/com.atproto.repo.uploadBlob"))
                    .bearer_auth(&jwt)
                    .header(CONTENT_TYPE, &m.mime)
                    .body(bytes.clone()),
            )
            .await?;
            images.push(json!({ "alt": "", "image": v["blob"] }));
        }

        let text = post.text_with_link();
        let mut record = json!({
            "$type": "app.bsky.feed.post",
            "text": text,
            "createdAt": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        });
        let facets = link_facets(&text);
        if !facets.is_empty() {
            record["facets"] = Value::from(facets);
        }
        if !images.is_empty() {
            record["embed"] = json!({ "$type": "app.bsky.embed.images", "images": images });
        }

        let v = send_json(
            http.post(format!("{service}/xrpc/com.atproto.repo.createRecord"))
                .bearer_auth(&jwt)
                .json(
                    &json!({ "repo": did, "collection": "app.bsky.feed.post", "record": record }),
                ),
        )
        .await?;
        let uri = id_at(&v, "/uri")?;
        let rkey = uri.rsplit('/').next().unwrap_or_default().to_string();
        Ok(Published {
            url: Some(format!("https://bsky.app/profile/{handle}/post/{rkey}")),
            id: uri,
        })
    }
}

/// Bluesky doesn't auto-link URLs: each one needs a facet with UTF-8 byte offsets.
fn link_facets(text: &str) -> Vec<Value> {
    let mut facets = Vec::new();
    let mut from = 0;
    while let Some(found) = text[from..].find("http") {
        let start = from + found;
        let rest = &text[start..];
        if !rest.starts_with("https://") && !rest.starts_with("http://") {
            from = start + 4;
            continue;
        }
        let len = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let uri = rest[..len].trim_end_matches(['.', ',', ';', ':', '!', '?', ')', '"', '\'']);
        let end = start + uri.len();
        facets.push(json!({
            "index": { "byteStart": start, "byteEnd": end },
            "features": [{ "$type": "app.bsky.richtext.facet#link", "uri": uri }],
        }));
        from = end.max(start + 4);
    }
    facets
}

#[cfg(test)]
mod tests {
    use super::link_facets;

    #[test]
    fn facets_use_byte_offsets_and_drop_trailing_punctuation() {
        let text = "héllo https://a.example/x, and http://b.example.";
        let facets = link_facets(text);
        assert_eq!(facets.len(), 2);
        let start = facets[0]["index"]["byteStart"].as_u64().unwrap() as usize;
        let end = facets[0]["index"]["byteEnd"].as_u64().unwrap() as usize;
        assert_eq!(&text[start..end], "https://a.example/x");
        assert_eq!(facets[1]["features"][0]["uri"], "http://b.example");
        assert!(link_facets("no links, just httpish words").is_empty());
    }
}
