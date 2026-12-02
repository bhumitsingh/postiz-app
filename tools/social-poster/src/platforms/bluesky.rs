use super::{
    base_or, check_media_count, find_urls, graphemes, text_parts, video_alone, Ctx, Platform,
    Published,
};
use crate::{
    config::BlueskyConfig,
    http::{create_json, created_id, ensure_ok, id_at, partly_posted, send, send_json, str_at},
    post::{Media, Post},
};
use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use chrono::{SecondsFormat, Utc};
use reqwest::header::CONTENT_TYPE;
use serde_json::{json, Value};
use std::time::Duration;

const MAX_IMAGE_BYTES: usize = 1_000_000;
const MAX_VIDEO_BYTES: usize = 100_000_000;

pub struct Bluesky(pub BlueskyConfig);

struct Session {
    jwt: String,
    did: String,
    handle: String,
    /// The account's own PDS, which video upload tokens must be issued for.
    pds: String,
}

impl Bluesky {
    fn service(&self) -> &str {
        base_or(&self.0.service, "https://bsky.social")
    }

    async fn session(&self, ctx: &Ctx) -> Result<Session> {
        let v = send_json(
            ctx.http
                .post(format!(
                    "{}/xrpc/com.atproto.server.createSession",
                    self.service()
                ))
                .json(&json!({ "identifier": self.0.identifier, "password": self.0.app_password })),
        )
        .await?;
        let pds = v
            .pointer("/didDoc/service")
            .and_then(Value::as_array)
            .and_then(|services| {
                services
                    .iter()
                    .find(|s| str_at(s, "/id").is_some_and(|id| id.ends_with("#atproto_pds")))
            })
            .and_then(|s| str_at(s, "/serviceEndpoint"))
            .unwrap_or(self.service())
            .to_string();
        Ok(Session {
            jwt: id_at(&v, "/accessJwt")?,
            did: id_at(&v, "/did")?,
            handle: id_at(&v, "/handle")?,
            pds,
        })
    }

    async fn upload_blob(
        &self,
        ctx: &Ctx,
        s: &Session,
        mime: &str,
        bytes: bytes::Bytes,
    ) -> Result<Value> {
        let v = send_json(
            ctx.http
                .post(format!(
                    "{}/xrpc/com.atproto.repo.uploadBlob",
                    self.service()
                ))
                .bearer_auth(&s.jwt)
                .header(CONTENT_TYPE, mime)
                .body(bytes),
        )
        .await?;
        Ok(v["blob"].clone())
    }

    /// Video goes to Bluesky's video service with a short-lived token issued
    /// for the account's PDS, then is processed before it can be attached.
    async fn upload_video(&self, ctx: &Ctx, s: &Session, m: &Media) -> Result<Value> {
        let bytes = m.bytes(&ctx.http).await?;
        if bytes.len() > MAX_VIDEO_BYTES {
            bail!("bluesky: {} is over 100 MB", m.source);
        }
        let host = s
            .pds
            .split("://")
            .last()
            .unwrap_or_default()
            .split(['/', ':'])
            .next()
            .unwrap_or_default();
        let exp = (Utc::now().timestamp() + 30 * 60).to_string();
        let auth = send_json(
            ctx.http
                .get(format!(
                    "{}/xrpc/com.atproto.server.getServiceAuth",
                    self.service()
                ))
                .bearer_auth(&s.jwt)
                .query(&[
                    ("aud", format!("did:web:{host}").as_str()),
                    ("lxm", "com.atproto.repo.uploadBlob"),
                    ("exp", exp.as_str()),
                ]),
        )
        .await?;
        let service_token = id_at(&auth, "/token")?;

        let video = base_or(&self.0.video_service, "https://video.bsky.app");
        let resp = send(
            ctx.http
                .post(format!("{video}/xrpc/app.bsky.video.uploadVideo"))
                .query(&[("did", s.did.as_str()), ("name", m.file_name.as_str())])
                .bearer_auth(&service_token)
                .header(CONTENT_TYPE, &m.mime)
                .body(bytes.clone()),
        )
        .await?;
        // A video uploaded before comes back as an error that still carries its job.
        let status = resp.status();
        let job: Value = resp.json().await.unwrap_or(Value::Null);
        let job_id = match str_at(&job, "/jobId") {
            Some(id) => id.to_string(),
            None => bail!("bluesky video upload failed (HTTP {status}): {job}"),
        };

        let mut blob = job.get("blob").cloned().filter(|b| !b.is_null());
        for _ in 0..120 {
            if let Some(blob) = blob {
                return Ok(blob);
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
            let v = send_json(
                ctx.http
                    .get(format!("{video}/xrpc/app.bsky.video.getJobStatus"))
                    .query(&[("jobId", job_id.as_str())]),
            )
            .await?;
            if str_at(&v, "/jobStatus/state") == Some("JOB_STATE_FAILED") {
                bail!(
                    "bluesky couldn't process the video: {}",
                    str_at(&v, "/jobStatus/error").unwrap_or("no reason given")
                );
            }
            blob = v
                .pointer("/jobStatus/blob")
                .cloned()
                .filter(|b| !b.is_null());
        }
        bail!("bluesky was still processing the video after 10 minutes")
    }

    /// A preview card for a link, like the Bluesky app makes. Best effort:
    /// without one the link is still clickable.
    async fn link_card(&self, ctx: &Ctx, s: &Session, url: &str) -> Option<Value> {
        let page = async {
            let resp =
                ensure_ok(send(ctx.http.get(url).timeout(Duration::from_secs(10))).await?).await?;
            let bytes = resp.bytes().await?;
            Ok::<_, anyhow::Error>(
                String::from_utf8_lossy(&bytes[..bytes.len().min(2_000_000)]).into_owned(),
            )
        }
        .await;
        let html = match page {
            Ok(html) => html,
            Err(e) => {
                eprintln!("bluesky: no link preview for {url}: {e:#}");
                return None;
            }
        };

        let title = meta_content(&html, "og:title")
            .or_else(|| title_tag(&html))
            .unwrap_or_else(|| url.to_string());
        let description = meta_content(&html, "og:description")
            .or_else(|| meta_content(&html, "description"))
            .unwrap_or_default();
        let mut external = json!({
            "uri": url,
            "title": truncate(&title, 300),
            "description": truncate(&description, 1000),
        });

        if let Some(image) = meta_content(&html, "og:image").and_then(|i| absolute(url, &i)) {
            let thumb = async {
                let resp =
                    ensure_ok(send(ctx.http.get(&image).timeout(Duration::from_secs(10))).await?)
                        .await?;
                let mime = resp
                    .headers()
                    .get(CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("image/jpeg")
                    .to_string();
                let bytes = resp.bytes().await?;
                if !mime.starts_with("image/") || bytes.len() > MAX_IMAGE_BYTES {
                    bail!("preview image is not an image under 1 MB");
                }
                self.upload_blob(ctx, s, &mime, bytes).await
            }
            .await;
            match thumb {
                Ok(blob) => external["thumb"] = blob,
                Err(e) => eprintln!("bluesky: link preview without image: {e:#}"),
            }
        }
        Some(json!({ "$type": "app.bsky.embed.external", "external": external }))
    }

    async fn embed(&self, ctx: &Ctx, s: &Session, post: &Post) -> Result<Option<Value>> {
        if let [m] = post.media.as_slice() {
            if m.is_video() {
                let blob = self
                    .upload_video(ctx, s, m)
                    .await
                    .with_context(|| format!("uploading {}", m.source))?;
                let mut embed = json!({ "$type": "app.bsky.embed.video", "video": blob });
                if let Some(alt) = &m.alt {
                    embed["alt"] = Value::from(alt.clone());
                }
                return Ok(Some(embed));
            }
        }
        if !post.media.is_empty() {
            let mut images = Vec::new();
            for m in &post.media {
                let bytes = m.bytes(&ctx.http).await?;
                if bytes.len() > MAX_IMAGE_BYTES {
                    bail!(
                        "bluesky: {} is {} KB, images must be under 1 MB",
                        m.source,
                        bytes.len() / 1000
                    );
                }
                let blob = self.upload_blob(ctx, s, &m.mime, bytes.clone()).await?;
                images.push(json!({ "alt": m.alt_or_empty(), "image": blob }));
            }
            return Ok(Some(
                json!({ "$type": "app.bsky.embed.images", "images": images }),
            ));
        }
        let text = post.text_with_link("bluesky");
        let url = post.link.clone().or_else(|| {
            find_urls(&text)
                .first()
                .map(|&(a, b)| text[a..b].to_string())
        });
        Ok(match url {
            Some(url) => self.link_card(ctx, s, &url).await,
            None => None,
        })
    }
}

#[async_trait]
impl Platform for Bluesky {
    fn name(&self) -> &'static str {
        "bluesky"
    }

    fn validate(&self, post: &Post) -> Result<()> {
        text_parts("bluesky", post, 300, graphemes)?;
        check_media_count("bluesky", post, 4)?;
        video_alone("bluesky", post)?;
        // Local sizes are known now; URLs are only checked once downloaded.
        for m in &post.media {
            let (max, label) = if m.is_video() {
                (MAX_VIDEO_BYTES, "100 MB")
            } else {
                (MAX_IMAGE_BYTES, "1 MB")
            };
            if m.local_size().is_some_and(|size| size > max as u64) {
                bail!("bluesky: {} is over {label}", m.source);
            }
        }
        Ok(())
    }

    fn preview(&self, post: &Post) -> Vec<String> {
        text_parts("bluesky", post, 300, graphemes)
            .unwrap_or_else(|_| vec![post.text_with_link("bluesky")])
    }

    async fn publish(&self, ctx: &Ctx, post: &Post) -> Result<Published> {
        let s = self.session(ctx).await?;
        let embed = self.embed(ctx, &s, post).await?;
        let parts = text_parts("bluesky", post, 300, graphemes)?;

        let mut root: Option<Value> = None;
        let mut parent: Option<Value> = None;
        for (i, text) in parts.iter().enumerate() {
            let mut record = json!({
                "$type": "app.bsky.feed.post",
                "text": text,
                "createdAt": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            });
            let facets = link_facets(text);
            if !facets.is_empty() {
                record["facets"] = Value::from(facets);
            }
            if i == 0 {
                if let Some(embed) = &embed {
                    record["embed"] = embed.clone();
                }
            }
            if let (Some(root), Some(parent)) = (&root, &parent) {
                record["reply"] = json!({ "root": root, "parent": parent });
            }
            let reference = async {
                let v = create_json(
                    ctx.http
                        .post(format!("{}/xrpc/com.atproto.repo.createRecord", self.service()))
                        .bearer_auth(&s.jwt)
                        .json(&json!({ "repo": s.did, "collection": "app.bsky.feed.post", "record": record })),
                )
                .await?;
                Ok::<_, anyhow::Error>(json!({ "uri": created_id(&v, "/uri")?, "cid": created_id(&v, "/cid")? }))
            }
            .await
            .with_context(|| format!("posting part {} of {}", i + 1, parts.len()))
            .map_err(|e| partly_posted(e, i, parts.len()))?;
            root.get_or_insert_with(|| reference.clone());
            parent = Some(reference);
        }

        let uri = root
            .as_ref()
            .and_then(|r| str_at(r, "/uri"))
            .context("nothing to post")?
            .to_string();
        let rkey = uri.rsplit('/').next().unwrap_or_default().to_string();
        Ok(Published {
            url: Some(format!("https://bsky.app/profile/{}/post/{rkey}", s.handle)),
            id: uri,
        })
    }

    async fn verify(&self, ctx: &Ctx) -> Result<String> {
        Ok(format!("@{}", self.session(ctx).await?.handle))
    }
}

/// Bluesky doesn't auto-link URLs: each one needs a facet with UTF-8 byte offsets.
fn link_facets(text: &str) -> Vec<Value> {
    find_urls(text)
        .into_iter()
        .map(|(start, end)| {
            json!({
                "index": { "byteStart": start, "byteEnd": end },
                "features": [{ "$type": "app.bsky.richtext.facet#link", "uri": &text[start..end] }],
            })
        })
        .collect()
}

/// The `content` of `<meta property="key">` or `<meta name="key">`.
fn meta_content(html: &str, key: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let names = [
        format!("property=\"{key}\""),
        format!("property='{key}'"),
        format!("name=\"{key}\""),
        format!("name='{key}'"),
    ];
    let mut from = 0;
    while let Some(pos) = lower[from..].find("<meta") {
        let start = from + pos;
        let end = start + lower[start..].find('>')?;
        from = end;
        let tag = &lower[start..end];
        if !names.iter().any(|n| tag.contains(n.as_str())) {
            continue;
        }
        for quote in ['"', '\''] {
            let pattern = format!(" content={quote}");
            if let Some(i) = tag.find(&pattern) {
                let value_start = start + i + pattern.len();
                let value_end = value_start + html[value_start..end].find(quote)?;
                return Some(unescape(&html[value_start..value_end])).filter(|v| !v.is_empty());
            }
        }
    }
    None
}

fn title_tag(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let open = lower.find("<title")?;
    let start = open + lower[open..].find('>')? + 1;
    let end = start + lower[start..].find("</title")?;
    Some(unescape(html[start..end].trim())).filter(|t| !t.is_empty())
}

fn unescape(s: &str) -> String {
    s.replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn truncate(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// Resolves `/img.png` or `//cdn/img.png` against the page URL.
fn absolute(page: &str, src: &str) -> Option<String> {
    if src.starts_with("https://") || src.starts_with("http://") {
        return Some(src.to_string());
    }
    let (scheme, rest) = page.split_once("://")?;
    if let Some(stripped) = src.strip_prefix("//") {
        return Some(format!("{scheme}://{stripped}"));
    }
    let rest = rest.split(['?', '#']).next()?;
    let host = rest.split('/').next()?;
    if src.starts_with('/') {
        return Some(format!("{scheme}://{host}{src}"));
    }
    // Relative to the page's directory: /blog/post + img/x.png -> /blog/img/x.png
    let dir = match rest.rfind('/') {
        Some(i) => rest[..=i].to_string(),
        None => format!("{host}/"),
    };
    Some(format!("{scheme}://{dir}{src}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn facets_use_byte_offsets() {
        let text = "héllo https://a.example/x, and http://b.example.";
        let facets = link_facets(text);
        assert_eq!(facets.len(), 2);
        let start = facets[0]["index"]["byteStart"].as_u64().unwrap() as usize;
        let end = facets[0]["index"]["byteEnd"].as_u64().unwrap() as usize;
        assert_eq!(&text[start..end], "https://a.example/x");
        assert_eq!(facets[1]["features"][0]["uri"], "http://b.example");
    }

    #[test]
    fn reads_open_graph_tags() {
        let html = r#"<html><head><title>Fallback &amp; title</title>
            <META property="og:title" content="Big &quot;news&quot;">
            <meta name='description' content='A short summary'>
            <meta content="/img/card.png" property="og:image"></head></html>"#;
        assert_eq!(meta_content(html, "og:title").unwrap(), "Big \"news\"");
        assert_eq!(
            meta_content(html, "description").unwrap(),
            "A short summary"
        );
        assert_eq!(meta_content(html, "og:image").unwrap(), "/img/card.png");
        assert_eq!(meta_content(html, "og:description"), None);
        assert_eq!(title_tag(html).unwrap(), "Fallback & title");
        assert_eq!(
            absolute("https://ex.com/a/b", "/img/card.png").unwrap(),
            "https://ex.com/img/card.png"
        );
        assert_eq!(
            absolute("https://ex.com/a", "//cdn.ex.com/x.png").unwrap(),
            "https://cdn.ex.com/x.png"
        );
        assert_eq!(
            absolute("https://ex.com/blog/post?x=1", "img/c.png").unwrap(),
            "https://ex.com/blog/img/c.png"
        );
        assert_eq!(
            absolute("https://ex.com", "c.png").unwrap(),
            "https://ex.com/c.png"
        );
    }
}
