use super::{check_len, check_media_count, reject_video, Platform, Published};
use crate::{
    config::LinkedInConfig,
    http::{ensure_ok, id_at, send, send_json},
    post::Post,
};
use anyhow::{Context, Result};
use async_trait::async_trait;
use reqwest::{Client, RequestBuilder};
use serde_json::json;

const API: &str = "https://api.linkedin.com/rest";
const DEFAULT_VERSION: &str = "202601";

pub struct LinkedIn(pub LinkedInConfig);

impl LinkedIn {
    fn auth(&self, req: RequestBuilder) -> RequestBuilder {
        req.bearer_auth(&self.0.access_token)
            .header(
                "LinkedIn-Version",
                self.0.version.as_deref().unwrap_or(DEFAULT_VERSION),
            )
            .header("X-Restli-Protocol-Version", "2.0.0")
    }
}

#[async_trait]
impl Platform for LinkedIn {
    fn name(&self) -> &'static str {
        "linkedin"
    }

    fn validate(&self, post: &Post) -> Result<()> {
        check_len("linkedin", "text", &escape(&post.text_with_link()), 3_000)?;
        check_media_count("linkedin", post, 20)?;
        reject_video("linkedin", post)
    }

    async fn publish(&self, http: &Client, post: &Post) -> Result<Published> {
        let mut images = Vec::new();
        for m in &post.media {
            let init = send_json(
                self.auth(http.post(format!("{API}/images?action=initializeUpload")))
                    .json(&json!({
                        "initializeUploadRequest": { "owner": self.0.author }
                    })),
            )
            .await?;
            let upload_url = id_at(&init, "/value/uploadUrl")?;
            let image = id_at(&init, "/value/image")?;
            ensure_ok(
                send(
                    http.put(upload_url)
                        .bearer_auth(&self.0.access_token)
                        .body(m.bytes(http).await?.clone()),
                )
                .await?,
            )
            .await
            .with_context(|| format!("uploading {}", m.source))?;
            images.push(image);
        }

        let mut body = json!({
            "author": self.0.author,
            "commentary": escape(&post.text_with_link()),
            "visibility": "PUBLIC",
            "distribution": {
                "feedDistribution": "MAIN_FEED",
                "targetEntities": [],
                "thirdPartyDistributionChannels": [],
            },
            "lifecycleState": "PUBLISHED",
            "isReshareDisabledByAuthor": false,
        });
        match images.as_slice() {
            [] => {}
            [one] => body["content"] = json!({ "media": { "id": one } }),
            many => {
                let list: Vec<_> = many.iter().map(|id| json!({ "id": id })).collect();
                body["content"] = json!({ "multiImage": { "images": list } });
            }
        }

        // The new post's URN comes back in a header, not the (empty) body.
        let resp = ensure_ok(send(self.auth(http.post(format!("{API}/posts"))).json(&body)).await?)
            .await?;
        let urn = resp
            .headers()
            .get("x-restli-id")
            .and_then(|v| v.to_str().ok())
            .context("linkedin: no x-restli-id header in the response")?
            .to_string();
        Ok(Published {
            url: Some(format!("https://www.linkedin.com/feed/update/{urn}")),
            id: urn,
        })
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
