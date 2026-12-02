//! The post being published, and its media. Media is a public URL or a local
//! file; bytes are only fetched when a platform needs to upload them, and then
//! only once for all platforms.

use anyhow::{bail, Context, Result};
use bytes::Bytes;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::{
    collections::{hash_map::DefaultHasher, BTreeMap},
    hash::{Hash, Hasher},
    path::Path,
    time::SystemTime,
};
use tokio::sync::OnceCell;

/// What to publish, as written in the queue, sent by the UI or built from CLI flags.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Content {
    #[serde(default)]
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub media: Vec<MediaSpec>,
    /// Text to use instead of `text` on one platform, keyed by platform name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub overrides: BTreeMap<String, String>,
    /// Split text that's too long into a thread where the platform supports it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub thread: bool,
}

/// `"photo.jpg"` or `{ src = "photo.jpg", alt = "A red bike" }`.
#[derive(Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MediaSpec {
    Plain(String),
    Described {
        src: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        alt: Option<String>,
    },
}

impl MediaSpec {
    fn parts(&self) -> (&str, Option<&str>) {
        match self {
            MediaSpec::Plain(src) => (src, None),
            MediaSpec::Described { src, alt } => (src, alt.as_deref()),
        }
    }
}

pub struct Post {
    /// Stable identifier, used as an idempotency key where the API supports one.
    pub key: String,
    pub title: Option<String>,
    pub link: Option<String>,
    pub media: Vec<Media>,
    pub thread: bool,
    text: String,
    overrides: BTreeMap<String, String>,
}

impl Post {
    pub fn new(key: Option<String>, content: &Content) -> Result<Self> {
        let text = content.text.trim().to_string();
        let overrides: BTreeMap<String, String> = content
            .overrides
            .iter()
            .map(|(k, v)| (k.trim().to_lowercase(), v.trim().to_string()))
            .filter(|(_, v)| !v.is_empty())
            .collect();
        if text.is_empty() && content.media.is_empty() && overrides.is_empty() {
            bail!("a post needs text or media");
        }
        if let Some(name) = overrides
            .keys()
            .find(|k| !crate::platforms::ALL.contains(&k.as_str()))
        {
            bail!("there's a text override for unknown platform '{name}'");
        }
        let media = content
            .media
            .iter()
            .map(|spec| {
                let (src, alt) = spec.parts();
                Media::new(src, alt)
            })
            .collect::<Result<Vec<_>>>()?;
        let title = content.title.clone().filter(|t| !t.trim().is_empty());
        let link = content.link.clone().filter(|l| !l.trim().is_empty());
        let key = key.unwrap_or_else(|| {
            let mut h = DefaultHasher::new();
            (&text, &title, &link, SystemTime::now()).hash(&mut h);
            format!("{:016x}", h.finish())
        });
        Ok(Self {
            key,
            title,
            link,
            media,
            thread: content.thread,
            text,
            overrides,
        })
    }

    /// The text for one platform: its override, or the shared text.
    pub fn text(&self, platform: &str) -> &str {
        self.overrides
            .get(platform)
            .map(String::as_str)
            .unwrap_or(&self.text)
    }

    /// The text with the link appended, for platforms without a link field.
    pub fn text_with_link(&self, platform: &str) -> String {
        let text = self.text(platform);
        match &self.link {
            Some(link) if !text.contains(link.as_str()) => {
                if text.is_empty() {
                    link.clone()
                } else {
                    format!("{text}\n\n{link}")
                }
            }
            _ => text.to_string(),
        }
    }

    pub fn has_video(&self) -> bool {
        self.media.iter().any(Media::is_video)
    }
}

pub struct Media {
    pub source: String,
    pub file_name: String,
    pub mime: String,
    pub alt: Option<String>,
    bytes: OnceCell<Bytes>,
}

impl Media {
    pub fn new(source: &str, alt: Option<&str>) -> Result<Self> {
        let source = source.trim();
        let is_url = source.starts_with("https://") || source.starts_with("http://");
        if !is_url && !Path::new(source).is_file() {
            bail!("media file not found: {source}");
        }
        let path = if is_url {
            source.split(['?', '#']).next().unwrap_or(source)
        } else {
            source
        };
        let file_name = path
            .rsplit(['/', '\\'])
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("media")
            .to_string();
        let mime = mime_guess::from_path(&file_name)
            .first()
            .map(|m| m.essence_str().to_string())
            .with_context(|| {
                format!(
                    "can't tell the media type of {source}: use a file extension like .jpg or .mp4"
                )
            })?;
        if !mime.starts_with("image/") && !mime.starts_with("video/") {
            bail!("{source} is {mime}; only images and videos are supported");
        }
        Ok(Self {
            source: source.to_string(),
            file_name,
            mime,
            alt: alt
                .map(str::trim)
                .filter(|a| !a.is_empty())
                .map(str::to_string),
            bytes: OnceCell::new(),
        })
    }

    /// Set when the media is a URL the platform can fetch itself.
    pub fn public_url(&self) -> Option<&str> {
        (self.source.starts_with("https://") || self.source.starts_with("http://"))
            .then_some(self.source.as_str())
    }

    pub fn is_video(&self) -> bool {
        self.mime.starts_with("video/")
    }

    /// The size of a local file, checked up front. `None` for URLs.
    pub fn local_size(&self) -> Option<u64> {
        if self.public_url().is_some() {
            return None;
        }
        std::fs::metadata(&self.source).ok().map(|m| m.len())
    }

    pub fn alt_or_empty(&self) -> &str {
        self.alt.as_deref().unwrap_or("")
    }

    pub async fn bytes(&self, http: &Client) -> Result<&Bytes> {
        self.bytes
            .get_or_try_init(|| async {
                match self.public_url() {
                    Some(url) => {
                        let resp = http
                            .get(url)
                            .send()
                            .await
                            .and_then(|r| r.error_for_status())
                            .with_context(|| format!("downloading {url}"))?;
                        resp.bytes()
                            .await
                            .with_context(|| format!("downloading {url}"))
                    }
                    None => tokio::fs::read(&self.source)
                        .await
                        .map(Bytes::from)
                        .with_context(|| format!("reading {}", self.source)),
                }
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn content(text: &str, link: Option<&str>) -> Content {
        Content {
            text: text.into(),
            link: link.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn appends_link_once() {
        let p = Post::new(None, &content("hello", Some("https://a.b"))).unwrap();
        assert_eq!(p.text_with_link("x"), "hello\n\nhttps://a.b");
        let p = Post::new(None, &content("see https://a.b", Some("https://a.b"))).unwrap();
        assert_eq!(p.text_with_link("x"), "see https://a.b");
    }

    #[test]
    fn overrides_replace_text_for_one_platform() {
        let mut c = content("long version", None);
        c.overrides.insert("X".into(), "short".into());
        c.overrides.insert("mastodon".into(), "  ".into());
        let p = Post::new(None, &c).unwrap();
        assert_eq!(p.text("x"), "short");
        assert_eq!(p.text("mastodon"), "long version");
        c.overrides.insert("myspace".into(), "hi".into());
        assert!(Post::new(None, &c).is_err());
    }

    #[test]
    fn media_specs_accept_plain_and_described() {
        let parsed: Content = toml::from_str(
            r#"text = "t"
               media = ["https://a.b/x.png", { src = "https://a.b/y.jpg", alt = "A bike" }]"#,
        )
        .unwrap();
        let p = Post::new(None, &parsed).unwrap();
        assert_eq!(p.media[0].alt, None);
        assert_eq!(p.media[1].alt.as_deref(), Some("A bike"));
    }

    #[test]
    fn media_type_comes_from_the_extension() {
        let m = Media::new("https://cdn.example.com/x/photo.JPG?w=200", None).unwrap();
        assert_eq!(m.mime, "image/jpeg");
        assert_eq!(m.file_name, "photo.JPG");
        assert!(!m.is_video());
        assert!(Media::new("https://cdn.example.com/clip.mp4", None)
            .unwrap()
            .is_video());
        assert!(Media::new("https://cdn.example.com/doc.pdf", None).is_err());
        assert!(Media::new("./does-not-exist.png", None).is_err());
    }
}
