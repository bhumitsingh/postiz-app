//! The post being published, and its media. Media is a public URL or a local
//! file; bytes are only fetched when a platform needs to upload them, and then
//! only once for all platforms.

use anyhow::{bail, Context, Result};
use bytes::Bytes;
use reqwest::Client;
use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    path::Path,
    time::SystemTime,
};
use tokio::sync::OnceCell;

pub struct Post {
    /// Stable identifier, used as an idempotency key where the API supports one.
    pub key: String,
    pub text: String,
    pub title: Option<String>,
    pub link: Option<String>,
    pub media: Vec<Media>,
}

impl Post {
    pub fn new(
        key: Option<String>,
        text: String,
        title: Option<String>,
        link: Option<String>,
        media: &[String],
    ) -> Result<Self> {
        let text = text.trim().to_string();
        if text.is_empty() && media.is_empty() {
            bail!("a post needs text or media");
        }
        let media = media
            .iter()
            .map(|s| Media::new(s))
            .collect::<Result<Vec<_>>>()?;
        let key = key.unwrap_or_else(|| {
            let mut h = DefaultHasher::new();
            (&text, &title, &link, SystemTime::now()).hash(&mut h);
            format!("{:016x}", h.finish())
        });
        Ok(Self {
            key,
            text,
            title: title.filter(|t| !t.trim().is_empty()),
            link: link.filter(|l| !l.trim().is_empty()),
            media,
        })
    }

    /// The text with the link appended, for platforms without a link field.
    pub fn text_with_link(&self) -> String {
        match &self.link {
            Some(link) if !self.text.contains(link.as_str()) => {
                if self.text.is_empty() {
                    link.clone()
                } else {
                    format!("{}\n\n{link}", self.text)
                }
            }
            _ => self.text.clone(),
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
    bytes: OnceCell<Bytes>,
}

impl Media {
    pub fn new(source: &str) -> Result<Self> {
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

    #[test]
    fn appends_link_once() {
        let p = Post::new(None, "hello".into(), None, Some("https://a.b".into()), &[]).unwrap();
        assert_eq!(p.text_with_link(), "hello\n\nhttps://a.b");
        let p = Post::new(
            None,
            "see https://a.b".into(),
            None,
            Some("https://a.b".into()),
            &[],
        )
        .unwrap();
        assert_eq!(p.text_with_link(), "see https://a.b");
    }

    #[test]
    fn media_type_comes_from_the_extension() {
        let m = Media::new("https://cdn.example.com/x/photo.JPG?w=200").unwrap();
        assert_eq!(m.mime, "image/jpeg");
        assert_eq!(m.file_name, "photo.JPG");
        assert!(!m.is_video());
        assert!(Media::new("https://cdn.example.com/clip.mp4")
            .unwrap()
            .is_video());
        assert!(Media::new("https://cdn.example.com/doc.pdf").is_err());
        assert!(Media::new("./does-not-exist.png").is_err());
    }
}
