//! Scheduled posting from a TOML queue file.
//!
//! The queue is re-read on every pass, so posts can be added while `--watch`
//! runs. What went out is recorded per post and platform in a JSON state file,
//! so a re-run only publishes what's due and not yet done:
//!
//! - `published`: never sent again.
//! - `failed`: retried on later passes, up to [`MAX_PASSES`] times.
//! - `in_progress` left over from a crash becomes `unknown`: the post may or
//!   may not be live, so it is skipped until someone checks and retries it.

use crate::{
    config::Config,
    http::maybe_posted,
    pipeline,
    platforms::{self, Ctx, Platform},
    post::{Content, MediaSpec, Post},
};
use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::sync::Mutex;

const MAX_PASSES: u32 = 3;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QueueFile {
    #[serde(default)]
    post: Vec<QueuedPost>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueuedPost {
    pub id: String,
    /// RFC 3339, e.g. 2026-12-01T09:00:00Z. Missing means "as soon as possible".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub to: Vec<String>,
    #[serde(default)]
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub media: Vec<MediaSpec>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub overrides: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub thread: bool,
}

impl QueuedPost {
    pub fn new(id: String, at: Option<DateTime<Utc>>, to: Vec<String>, c: Content) -> Self {
        Self {
            id,
            at,
            to,
            text: c.text.trim().to_string(),
            title: c.title.filter(|t| !t.trim().is_empty()),
            link: c.link.filter(|l| !l.trim().is_empty()),
            media: c.media,
            overrides: c
                .overrides
                .into_iter()
                .filter(|(_, v)| !v.trim().is_empty())
                .collect(),
            thread: c.thread,
        }
    }

    pub fn content(&self) -> Content {
        Content {
            text: self.text.clone(),
            title: self.title.clone(),
            link: self.link.clone(),
            media: self.media.clone(),
            overrides: self.overrides.clone(),
            thread: self.thread,
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct State {
    #[serde(default)]
    posts: BTreeMap<String, BTreeMap<String, Entry>>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Entry {
    InProgress {
        started: DateTime<Utc>,
    },
    Published {
        id: String,
        url: Option<String>,
        at: DateTime<Utc>,
    },
    Failed {
        error: String,
        passes: u32,
        at: DateTime<Utc>,
    },
    Unknown {
        started: DateTime<Utc>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
}

pub struct Options {
    pub queue: PathBuf,
    pub state: PathBuf,
    pub attempts: u32,
    pub dry_run: bool,
}

pub fn default_state_path(queue: &Path) -> PathBuf {
    queue.with_extension("state.json")
}

pub async fn watch(cfg: &Config, ctx: &Ctx, opts: &Options, interval: Duration) -> Result<()> {
    let lock = Mutex::new(());
    loop {
        if let Err(e) = run_once(cfg, ctx, opts, &lock).await {
            eprintln!("queue pass failed: {e:#}");
        }
        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            _ = tokio::signal::ctrl_c() => {
                eprintln!("stopping");
                return Ok(());
            }
        }
    }
}

/// One pass over the queue. Returns how many platform publishes failed.
///
/// `lock` guards the queue and state files. It's held only while they're read
/// or written, not while publishing, so the UI stays usable during long video
/// uploads; posts being published are `in_progress`, which the UI won't touch.
pub async fn run_once(cfg: &Config, ctx: &Ctx, opts: &Options, lock: &Mutex<()>) -> Result<usize> {
    let (due, mut report) = {
        let _guard = lock.lock().await;
        let interrupted = load_state(&opts.state, !opts.dry_run)?.1;
        let now = Utc::now();
        let due: Vec<String> = read_queue(&opts.queue)?
            .into_iter()
            .filter(|p| p.at.is_none_or(|at| at <= now))
            .map(|p| p.id)
            .collect();
        (due, interrupted)
    };
    let mut failures = 0;

    for id in due {
        let claimed = {
            let _guard = lock.lock().await;
            claim(cfg, opts, &id)?
        };
        let Some((pending, post)) = claimed else {
            continue;
        };

        let outcomes = pipeline::publish(ctx, &pending, &post, opts.attempts).await;

        let _guard = lock.lock().await;
        let mut state = read_state(&opts.state)?;
        let entries = state.posts.entry(id.clone()).or_default();
        for outcome in outcomes {
            let previous_passes = match entries.get(outcome.platform) {
                Some(Entry::Failed { passes, .. }) => *passes,
                _ => 0,
            };
            let entry = match outcome.result {
                Ok(published) => {
                    let shown = published
                        .url
                        .as_deref()
                        .unwrap_or(&published.id)
                        .to_string();
                    println!("  ✓ {:<10} {shown}", outcome.platform);
                    if cfg.notify.as_ref().is_some_and(|n| n.wants_success()) {
                        report.push(format!(
                            "✓ \"{id}\" published on {}: {shown}",
                            outcome.platform
                        ));
                    }
                    Entry::Published {
                        id: published.id,
                        url: published.url,
                        at: Utc::now(),
                    }
                }
                // It may be live: retrying on our own could post it twice.
                Err(e) if maybe_posted(&e) => {
                    failures += 1;
                    println!("  ? {:<10} {e:#}", outcome.platform);
                    report.push(format!(
                        "? \"{id}\" on {}: {e:#}. Not retried automatically: check {}, then Retry it in the UI if it isn't there.",
                        outcome.platform, outcome.platform
                    ));
                    Entry::Unknown {
                        started: Utc::now(),
                        error: Some(format!("{e:#}")),
                    }
                }
                Err(e) => {
                    failures += 1;
                    println!("  ✗ {:<10} {e:#}", outcome.platform);
                    let passes = previous_passes + 1;
                    let next = if passes < MAX_PASSES {
                        "will retry on the next pass"
                    } else {
                        "giving up"
                    };
                    report.push(format!(
                        "✗ \"{id}\" failed on {} (attempt {passes} of {MAX_PASSES}, {next}): {e:#}",
                        outcome.platform
                    ));
                    Entry::Failed {
                        error: format!("{e:#}"),
                        passes,
                        at: Utc::now(),
                    }
                }
            };
            entries.insert(outcome.platform.to_string(), entry);
        }
        save_state(&opts.state, &state)?;
    }

    if let Some(notify) = &cfg.notify {
        if !report.is_empty() && !opts.dry_run {
            let message = format!("social-poster\n{}", report.join("\n"));
            pipeline::notify(ctx, &notify.webhook_url, &message).await;
        }
    }
    Ok(failures)
}

type Claimed = (Vec<Box<dyn Platform>>, Post);

/// Decides what a due post still needs and marks those platforms
/// `in_progress`. Both files are re-read, so an edit or delete made since the
/// pass began is respected. `None` when there's nothing to send now.
fn claim(cfg: &Config, opts: &Options, id: &str) -> Result<Option<Claimed>> {
    let Some(item) = read_queue(&opts.queue)?.into_iter().find(|p| p.id == id) else {
        return Ok(None);
    };
    if item.at.is_some_and(|at| at > Utc::now()) {
        return Ok(None);
    }
    let targets = match platforms::select(cfg, &item.to) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("[{id}] skipped: {e:#}");
            return Ok(None);
        }
    };

    let mut state = read_state(&opts.state)?;
    let entries = state.posts.entry(id.to_string()).or_default();
    let pending: Vec<_> = targets
        .into_iter()
        .filter(|p| match entries.get(p.name()) {
            None => true,
            Some(Entry::Failed { passes, .. }) => *passes < MAX_PASSES,
            Some(_) => false,
        })
        .collect();
    if pending.is_empty() {
        return Ok(None);
    }

    let post = match Post::new(Some(id.to_string()), &item.content())
        .and_then(|post| pipeline::validate(&pending, &post).map(|_| post))
    {
        Ok(post) => post,
        Err(e) => {
            // Not recorded: fixing the queue file makes it go out on the next pass.
            eprintln!("[{id}] not posted: {e:#}");
            return Ok(None);
        }
    };

    let names: Vec<&str> = pending.iter().map(|p| p.name()).collect();
    if opts.dry_run {
        println!("[{id}] due, would post to: {}", names.join(", "));
        return Ok(None);
    }
    println!("[{id}] posting to: {}", names.join(", "));

    // Recorded before sending, so a crash mid-publish can't lead to a repost.
    let started = Utc::now();
    for name in &names {
        entries.insert(name.to_string(), Entry::InProgress { started });
    }
    save_state(&opts.state, &state)?;
    Ok(Some((pending, post)))
}

/// The queue sorted by time. A missing file is an empty queue.
pub fn read_queue(path: &Path) -> Result<Vec<QueuedPost>> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("reading queue {}", path.display())),
    };
    let mut queue: QueueFile =
        toml::from_str(&raw).with_context(|| format!("parsing {}", path.display()))?;
    queue.post.sort_by_key(|p| p.at);
    Ok(queue.post)
}

/// Adds a post at the end of the queue file. Appending text (rather than
/// rewriting the file) keeps any comments and formatting the user wrote.
pub fn append(path: &Path, item: &QueuedPost) -> Result<()> {
    use std::io::Write;

    if read_queue(path)?.iter().any(|p| p.id == item.id) {
        bail!("a queued post with id '{}' already exists", item.id);
    }
    let block = toml::to_string(&QueueFileOut { post: [item] })?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    write!(file, "\n{block}").with_context(|| format!("writing {}", path.display()))
}

#[derive(Serialize)]
struct QueueFileOut<'a> {
    post: [&'a QueuedPost; 1],
}

/// Removes one post from the queue file, leaving every other line (comments
/// included) as it was. Returns false when there was no such post.
pub fn remove(path: &Path, id: &str) -> Result<bool> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let mut doc: toml_edit::DocumentMut = raw
        .parse()
        .with_context(|| format!("parsing {}", path.display()))?;
    let Some(posts) = doc.get_mut("post") else {
        return Ok(false);
    };
    let posts = posts
        .as_array_of_tables_mut()
        .context("the queue's posts must be written as [[post]] blocks to be edited here")?;
    let Some(index) = posts
        .iter()
        .position(|t| t.get("id").and_then(|v| v.as_str()) == Some(id))
    else {
        return Ok(false);
    };
    // Comments above a block belong to it, so comments at the top of the
    // file would leave with the first post: hand them to the next one.
    let carried = (index == 0)
        .then(|| posts.get(0))
        .flatten()
        .and_then(|t| t.decor().prefix())
        .and_then(|p| p.as_str())
        .map(str::to_string);
    posts.remove(index);
    if let Some(prefix) = carried {
        match posts.get_mut(0) {
            Some(next) => {
                let own = next
                    .decor()
                    .prefix()
                    .and_then(|p| p.as_str())
                    .unwrap_or("")
                    .to_string();
                next.decor_mut().set_prefix(format!("{prefix}{own}"));
            }
            None => doc.set_trailing(prefix),
        }
    }

    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, doc.to_string()).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))?;
    Ok(true)
}

/// Replaces a queued post with a new version under the same id.
pub fn replace(path: &Path, item: &QueuedPost) -> Result<()> {
    if !remove(path, &item.id)? {
        bail!("there's no queued post '{}' to change", item.id);
    }
    append(path, item)
}

/// Why a post can't be changed right now, if it can't. Edits are refused once
/// anything went out (the change wouldn't reach that platform); deletes only
/// while it's being published.
pub fn blocker(opts: &Options, id: &str, for_edit: bool) -> Result<Option<String>> {
    let state = read_state(&opts.state)?;
    let Some(entries) = state.posts.get(id) else {
        return Ok(None);
    };
    for (platform, entry) in entries {
        match entry {
            Entry::InProgress { .. } => {
                return Ok(Some(format!(
                    "it's being published to {platform} right now"
                )))
            }
            Entry::Published { .. } if for_edit => {
                return Ok(Some(format!(
                    "it's already published on {platform}; delete it and queue a new post instead"
                )))
            }
            _ => {}
        }
    }
    Ok(None)
}

/// Forgets a post's results, e.g. after it was deleted from the queue.
pub fn forget(opts: &Options, id: &str) -> Result<()> {
    let mut state = read_state(&opts.state)?;
    if state.posts.remove(id).is_some() {
        save_state(&opts.state, &state)?;
    }
    Ok(())
}

/// Clears failed and interrupted results so the next pass tries those
/// platforms again. Returns which platforms will be retried.
pub fn retry(opts: &Options, id: &str) -> Result<Vec<String>> {
    let mut state = read_state(&opts.state)?;
    let Some(entries) = state.posts.get_mut(id) else {
        return Ok(Vec::new());
    };
    let cleared: Vec<String> = entries
        .iter()
        .filter(|(_, e)| matches!(e, Entry::Failed { .. } | Entry::Unknown { .. }))
        .map(|(name, _)| name.clone())
        .collect();
    for name in &cleared {
        entries.remove(name);
    }
    if !cleared.is_empty() {
        save_state(&opts.state, &state)?;
    }
    Ok(cleared)
}

/// The queue with each post's per-platform results, for display. Read-only:
/// unlike a pass, it never rewrites the state file.
pub fn snapshot(opts: &Options) -> Result<serde_json::Value> {
    let state = read_state(&opts.state)?;
    let now = Utc::now();
    let rows: Vec<_> = read_queue(&opts.queue)?
        .iter()
        .map(|p| {
            serde_json::json!({
                "post": p,
                "due": p.at.is_none_or(|at| at <= now),
                "results": state.posts.get(&p.id),
            })
        })
        .collect();
    Ok(serde_json::Value::from(rows))
}

fn read_state(path: &Path) -> Result<State> {
    match std::fs::read_to_string(path) {
        Ok(raw) => {
            serde_json::from_str(&raw).with_context(|| format!("parsing {}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// The state for a pass, with any `in_progress` left by a crash turned into
/// `unknown`. Also returns a message per such post, for notifications.
fn load_state(path: &Path, persist: bool) -> Result<(State, Vec<String>)> {
    let mut state = read_state(path)?;
    let mut interrupted = Vec::new();
    for (id, entries) in state.posts.iter_mut() {
        for (platform, entry) in entries.iter_mut() {
            if let Entry::InProgress { started } = entry {
                let message = format!(
                    "? \"{id}\" on {platform}: a previous run stopped while publishing, so it may already be live. \
                     Skipped; check {platform}, then retry it from the UI or delete the entry in {}.",
                    path.display()
                );
                eprintln!("{message}");
                interrupted.push(message);
                *entry = Entry::Unknown {
                    started: *started,
                    error: Some("a previous run stopped while publishing".into()),
                };
            }
        }
    }
    // Persist right away so the warning is shown once, not on every pass. A
    // dry run never writes: another process may be publishing right now.
    if persist && !interrupted.is_empty() {
        save_state(path, &state)?;
    }
    Ok((state, interrupted))
}

/// Write to a temp file then rename, so a crash never leaves half a state file.
fn save_state(path: &Path, state: &State) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(state)?)
        .with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remove_and_replace_keep_the_rest_of_the_file() {
        let dir = std::env::temp_dir().join(format!("sp-queue-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("posts.toml");
        std::fs::write(
            &path,
            "# my launch plan\n[[post]]\nid = \"a\"\ntext = \"first\"\n\n# keep me\n[[post]]\nid = \"b\"\ntext = \"second\"\n",
        )
        .unwrap();

        assert!(remove(&path, "a").unwrap());
        assert!(!remove(&path, "missing").unwrap());
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("# my launch plan") && raw.contains("# keep me"));
        assert!(!raw.contains("first"));

        let mut item = read_queue(&path).unwrap().remove(0);
        item.text = "second, edited".into();
        item.overrides.insert("x".into(), "short".into());
        replace(&path, &item).unwrap();
        let queue = read_queue(&path).unwrap();
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].text, "second, edited");
        assert_eq!(queue[0].overrides["x"], "short");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
