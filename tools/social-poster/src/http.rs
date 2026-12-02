//! Request helpers shared by every platform: error typing, JSON reading and
//! the retry policy.

use anyhow::{Context, Result};
use reqwest::{RequestBuilder, Response};
use serde_json::Value;
use std::{fmt, future::Future, time::Duration};

/// A non-2xx answer from a platform API.
#[derive(Debug)]
pub struct HttpError {
    pub status: u16,
    pub body: String,
    pub retry_after: Option<Duration>,
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "HTTP {}: {}", self.status, self.body)
    }
}

impl std::error::Error for HttpError {}

/// Sends a request. The URL is stripped from transport errors because several
/// APIs (Telegram, Discord webhooks, Graph) carry secrets in it.
pub async fn send(req: RequestBuilder) -> Result<Response> {
    req.send()
        .await
        .map_err(|e| anyhow::Error::new(e.without_url()))
}

/// Turns a non-2xx response into an [`HttpError`].
pub async fn ensure_ok(resp: Response) -> Result<Response> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let retry_after = resp
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(Duration::from_secs);
    let mut body = resp.text().await.unwrap_or_default();
    if body.len() > 600 {
        let mut cut = 600;
        while !body.is_char_boundary(cut) {
            cut -= 1;
        }
        body.truncate(cut);
        body.push('…');
    }
    Err(HttpError {
        status: status.as_u16(),
        body,
        retry_after,
    }
    .into())
}

pub async fn read_json(resp: Response) -> Result<Value> {
    let text = ensure_ok(resp)
        .await?
        .text()
        .await
        .map_err(|e| e.without_url())?;
    if text.trim().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(&text).with_context(|| format!("response is not JSON: {text}"))
}

pub async fn send_json(req: RequestBuilder) -> Result<Value> {
    read_json(send(req).await?).await
}

/// Reads an id at a JSON pointer, accepting strings and numbers.
pub fn id_at(v: &Value, pointer: &str) -> Result<String> {
    match v.pointer(pointer) {
        Some(Value::String(s)) if !s.is_empty() => Ok(s.clone()),
        Some(Value::Number(n)) => Ok(n.to_string()),
        _ => anyhow::bail!("unexpected response, no {pointer}: {v}"),
    }
}

pub fn str_at<'a>(v: &'a Value, pointer: &str) -> Option<&'a str> {
    v.pointer(pointer).and_then(Value::as_str)
}

/// Whether a failure is safe to retry, and the delay the server asked for.
///
/// Only failures where the post was certainly *not* created are retried: rate
/// limits (429), 503, and connection errors before the request was sent. A
/// timeout or a 500 may already have published, so retrying could double post.
fn retry_delay(err: &anyhow::Error) -> Option<Duration> {
    if maybe_posted(err) {
        return None;
    }
    for cause in err.chain() {
        if let Some(http) = cause.downcast_ref::<HttpError>() {
            return matches!(http.status, 429 | 503).then(|| http.retry_after.unwrap_or_default());
        }
        if let Some(req) = cause.downcast_ref::<reqwest::Error>() {
            return req.is_connect().then_some(Duration::ZERO);
        }
    }
    None
}

/// The request that creates a post failed in a way that doesn't say whether
/// the post exists: a timeout, a 5xx, an unreadable success, or a thread that
/// stopped partway. Never retried automatically, so it can't double post.
#[derive(Debug)]
pub struct MaybePosted(pub String);

impl fmt::Display for MaybePosted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MaybePosted {}

pub fn maybe_posted(err: &anyhow::Error) -> bool {
    // Not `chain()`: it yields anyhow's context wrappers, not the context
    // values. `downcast_ref` looks through every layer of context.
    err.downcast_ref::<MaybePosted>().is_some()
}

/// Sends the request that creates the post itself. Failures that might
/// still have created it are marked [`MaybePosted`].
pub async fn create_json(req: RequestBuilder) -> Result<Value> {
    send_json(req).await.map_err(creation_failed)
}

/// Marks a failed create request [`MaybePosted`] unless the failure proves
/// nothing was created: a 4xx, a 503, or no connection at all.
pub fn creation_failed(err: anyhow::Error) -> anyhow::Error {
    let certain = err.chain().any(|c| {
        c.downcast_ref::<HttpError>()
            .is_some_and(|h| h.status < 500 || h.status == 503)
            || c.downcast_ref::<reqwest::Error>()
                .is_some_and(|r| r.is_connect())
    });
    if certain {
        err
    } else {
        err.context(MaybePosted(
            "the platform may have published it anyway; check before retrying".into(),
        ))
    }
}

/// An id from a create response. If it's missing the post may still exist.
pub fn created_id(v: &Value, pointer: &str) -> Result<String> {
    id_at(v, pointer).map_err(|e| {
        e.context(MaybePosted(
            "the platform accepted the post but its answer was unexpected; check before retrying"
                .into(),
        ))
    })
}

/// For a thread where part `done + 1` failed after the first parts went out.
pub fn partly_posted(err: anyhow::Error, done: usize, total: usize) -> anyhow::Error {
    if done == 0 {
        return err;
    }
    err.context(MaybePosted(format!(
        "the thread stopped after {done} of {total} parts; the first part is live, so it won't be posted again"
    )))
}

pub async fn with_retry<T, F, Fut>(label: &str, attempts: u32, mut op: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let mut attempt = 1;
    loop {
        match op().await {
            Ok(value) => return Ok(value),
            Err(err) => {
                let Some(hint) = retry_delay(&err) else {
                    return Err(err);
                };
                if attempt >= attempts {
                    return Err(err);
                }
                let backoff = Duration::from_secs(2u64.pow(attempt));
                let wait = hint.max(backoff).min(Duration::from_secs(300));
                eprintln!(
                    "[{label}] attempt {attempt}/{attempts} failed: {err:#}. Retrying in {}s",
                    wait.as_secs()
                );
                tokio::time::sleep(wait).await;
                attempt += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http(status: u16) -> anyhow::Error {
        HttpError {
            status,
            body: String::new(),
            retry_after: Some(Duration::from_secs(7)),
        }
        .into()
    }

    #[test]
    fn retries_only_when_nothing_was_published() {
        assert_eq!(retry_delay(&http(429)), Some(Duration::from_secs(7)));
        assert_eq!(retry_delay(&http(503)), Some(Duration::from_secs(7)));
        assert_eq!(retry_delay(&http(500)), None);
        assert_eq!(retry_delay(&http(400)), None);
        assert_eq!(
            retry_delay(&http(429).context("x: posting")),
            Some(Duration::from_secs(7))
        );
    }

    #[test]
    fn maybe_posted_errors_are_never_retried() {
        let err = http(503).context(MaybePosted("x".into()));
        assert_eq!(retry_delay(&err), None);
        assert!(maybe_posted(&partly_posted(http(429), 1, 3)));
        assert!(!maybe_posted(&partly_posted(http(429), 0, 3)));
        // Found under further context, as when a thread part is labelled.
        let nested = partly_posted(http(500), 2, 3).context("posting part 3 of 3");
        assert!(maybe_posted(&nested));
        assert_eq!(retry_delay(&nested), None);
        assert!(maybe_posted(&creation_failed(http(500).context("x"))));
        assert!(!maybe_posted(&creation_failed(http(400))));
        assert!(!maybe_posted(&creation_failed(http(503))));
    }

    #[test]
    fn reads_ids_as_strings_or_numbers() {
        let v = serde_json::json!({"a": {"id": "12"}, "b": 34});
        assert_eq!(id_at(&v, "/a/id").unwrap(), "12");
        assert_eq!(id_at(&v, "/b").unwrap(), "34");
        assert!(id_at(&v, "/c").is_err());
    }
}
