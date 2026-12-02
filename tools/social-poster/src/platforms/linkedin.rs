use super::{base_or, check_len, check_media_count, video_alone, Ctx, Platform, Published};
use crate::{
    config::LinkedInConfig,
    http::{creation_failed, ensure_ok, id_at, send, send_json, str_at, MaybePosted},
    post::{Media, Post},
    tokens::OAuth,
};
use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use reqwest::{header::CONTENT_TYPE, RequestBuilder};
use serde_json::{json, Value};
use std::time::Duration;

const DEFAULT_VERSION: &str = "202601";

pub struct LinkedIn(pub LinkedInConfig);

impl LinkedIn {
    fn api(&self) -> &str {
        base_or(&self.0.api_base, "https://api.linkedin.com")
    }

    async fn token(&self, ctx: &Ctx) -> Result<String> {
        let oauth = OAuth {
            access_token: self.0.access_token.as_deref(),
            refresh_token: self.0.refresh_token.as_deref(),
            client_id: self.0.client_id.as_deref(),
            client_secret: self.0.client_secret.as_deref(),
            token_url: self
                .0
                .token_url
                .clone()
                .unwrap_or_else(|| "https://www.linkedin.com/oauth/v2/accessToken".into()),
            secret_in_body: true,
        };
        ctx.tokens.get(&ctx.http, "linkedin", &oauth).await
    }

    fn auth(&self, req: RequestBuilder, token: &str) -> RequestBuilder {
        req.bearer_auth(token)
            .header(
                "LinkedIn-Version",
                self.0.version.as_deref().unwrap_or(DEFAULT_VERSION),
            )
            .header("X-Restli-Protocol-Version", "2.0.0")
    }

    async fn upload_image(&self, ctx: &Ctx, token: &str, m: &Media) -> Result<String> {
        let init = send_json(
            self.auth(
                ctx.http.post(format!(
                    "{}/rest/images?action=initializeUpload",
                    self.api()
                )),
                token,
            )
            .json(&json!({ "initializeUploadRequest": { "owner": self.0.author } })),
        )
        .await?;
        let upload_url = id_at(&init, "/value/uploadUrl")?;
        ensure_ok(
            send(
                ctx.http
                    .put(upload_url)
                    .bearer_auth(token)
                    .body(m.bytes(&ctx.http).await?.clone()),
            )
            .await?,
        )
        .await?;
        id_at(&init, "/value/image")
    }

    /// Videos upload in the byte ranges LinkedIn hands out, are finalized
    /// with each part's ETag, then processed before they can be posted.
    async fn upload_video(&self, ctx: &Ctx, token: &str, m: &Media) -> Result<String> {
        let api = self.api();
        let bytes = m.bytes(&ctx.http).await?;
        if bytes.is_empty() {
            bail!("linkedin: {} is empty", m.source);
        }
        let init = send_json(
            self.auth(
                ctx.http
                    .post(format!("{api}/rest/videos?action=initializeUpload")),
                token,
            )
            .json(&json!({
                "initializeUploadRequest": {
                    "owner": self.0.author,
                    "fileSizeBytes": bytes.len(),
                    "uploadCaptions": false,
                    "uploadThumbnail": false,
                }
            })),
        )
        .await?;
        let video = id_at(&init, "/value/video")?;
        let instructions = init
            .pointer("/value/uploadInstructions")
            .and_then(Value::as_array)
            .context("linkedin: no upload instructions for the video")?;

        let mut etags = Vec::new();
        for part in instructions {
            let url = str_at(part, "/uploadUrl").context("linkedin: upload part without a URL")?;
            let first = part["firstByte"].as_u64().unwrap_or(0) as usize;
            let last = part["lastByte"]
                .as_u64()
                .map_or_else(|| bytes.len() - 1, |b| b as usize);
            if first > last || last >= bytes.len() {
                bail!(
                    "linkedin: upload part {first}-{last} doesn't fit the {}-byte file",
                    bytes.len()
                );
            }
            let resp = ensure_ok(
                send(
                    ctx.http
                        .put(url)
                        .bearer_auth(token)
                        .header(CONTENT_TYPE, "application/octet-stream")
                        .body(bytes.slice(first..=last)),
                )
                .await?,
            )
            .await?;
            let etag = resp
                .headers()
                .get("etag")
                .and_then(|v| v.to_str().ok())
                .context("linkedin: an upload part came back without an ETag")?;
            etags.push(etag.to_string());
        }

        send_json(
            self.auth(
                ctx.http
                    .post(format!("{api}/rest/videos?action=finalizeUpload")),
                token,
            )
            .json(&json!({
                "finalizeUploadRequest": {
                    "video": video,
                    "uploadToken": str_at(&init, "/value/uploadToken").unwrap_or(""),
                    "uploadedPartIds": etags,
                }
            })),
        )
        .await?;

        let encoded = video.replace(':', "%3A");
        for _ in 0..120 {
            let v =
                send_json(self.auth(ctx.http.get(format!("{api}/rest/videos/{encoded}")), token))
                    .await?;
            match str_at(&v, "/status") {
                Some("AVAILABLE") => return Ok(video),
                Some("PROCESSING_FAILED") => bail!(
                    "linkedin couldn't process the video: {}",
                    str_at(&v, "/processingFailureReason").unwrap_or("no reason given")
                ),
                _ => tokio::time::sleep(Duration::from_secs(5)).await,
            }
        }
        bail!("linkedin was still processing the video after 10 minutes")
    }
}

#[async_trait]
impl Platform for LinkedIn {
    fn name(&self) -> &'static str {
        "linkedin"
    }

    fn validate(&self, post: &Post) -> Result<()> {
        check_len(
            "linkedin",
            "text",
            &escape(&post.text_with_link("linkedin")),
            3_000,
        )?;
        check_media_count("linkedin", post, 20)?;
        video_alone("linkedin", post)
    }

    async fn publish(&self, ctx: &Ctx, post: &Post) -> Result<Published> {
        let token = self.token(ctx).await?;

        let mut media = Vec::new();
        for m in &post.media {
            let id = if m.is_video() {
                self.upload_video(ctx, &token, m).await
            } else {
                self.upload_image(ctx, &token, m).await
            }
            .with_context(|| format!("uploading {}", m.source))?;
            let mut item = json!({ "id": id });
            if let Some(alt) = &m.alt {
                item["altText"] = Value::from(alt.clone());
            }
            media.push(item);
        }

        let mut body = json!({
            "author": self.0.author,
            "commentary": escape(&post.text_with_link("linkedin")),
            "visibility": "PUBLIC",
            "distribution": {
                "feedDistribution": "MAIN_FEED",
                "targetEntities": [],
                "thirdPartyDistributionChannels": [],
            },
            "lifecycleState": "PUBLISHED",
            "isReshareDisabledByAuthor": false,
        });
        match media.as_slice() {
            [] => {}
            [one] => body["content"] = json!({ "media": one }),
            many => body["content"] = json!({ "multiImage": { "images": many } }),
        }

        // The new post's URN comes back in a header, not the (empty) body.
        let resp = async {
            ensure_ok(
                send(
                    self.auth(ctx.http.post(format!("{}/rest/posts", self.api())), &token)
                        .json(&body),
                )
                .await?,
            )
            .await
        }
        .await
        .map_err(creation_failed)?;
        let urn = resp
            .headers()
            .get("x-restli-id")
            .and_then(|v| v.to_str().ok())
            .context("linkedin: no x-restli-id header in the response")
            .map_err(|e| {
                e.context(MaybePosted(
                    "linkedin accepted the post but didn't return its id; check before retrying"
                        .into(),
                ))
            })?
            .to_string();
        Ok(Published {
            url: Some(format!("https://www.linkedin.com/feed/update/{urn}")),
            id: urn,
        })
    }

    async fn verify(&self, ctx: &Ctx) -> Result<String> {
        let token = self.token(ctx).await?;
        let resp = send(
            ctx.http
                .get(format!("{}/v2/userinfo", self.api()))
                .bearer_auth(&token),
        )
        .await?;
        // Posting needs only w_member_social, which can't read the profile: a
        // 403 still proves the token is valid.
        if resp.status().as_u16() == 403 {
            return Ok(format!("token valid for {}", self.0.author));
        }
        let v = crate::http::read_json(resp).await?;
        Ok(str_at(&v, "/name").unwrap_or(&self.0.author).to_string())
    }
}

/// `commentary` uses LinkedIn's "little text" format, where these characters
/// are markup; unescaped, they make LinkedIn cut the post short.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(
            c,
            '\\' | '<'
                | '>'
                | '#'
                | '~'
                | '_'
                | '|'
                | '['
                | ']'
                | '*'
                | '('
                | ')'
                | '{'
                | '}'
                | '@'
        ) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn escapes_little_text_markup() {
        assert_eq!(super::escape("a (b) #c @d"), "a \\(b\\) \\#c \\@d");
    }
}
