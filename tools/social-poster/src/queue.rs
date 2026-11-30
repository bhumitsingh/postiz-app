//! Scheduled posting from a TOML queue file.
//!
//! The queue is re-read on every pass, so posts can be added while `--watch`
//! runs. What went out is recorded per post and platform in a JSON state file,
//! so a re-run only publishes what's due and not yet done:
//!
//! - `published`: never sent again.
//! - `failed`: retried on later passes, up to [`MAX_PASSES`] times.
//! - `in_progress` left over from a crash becomes `unknown`: the post may or
//!   may not be live, so it is skipped until someone checks and edits the state.

use crate::{config::Config, pipeline, platforms, post::Post};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};

const MAX_PASSES: u32 = 3;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QueueFile {
    #[serde(default)]
    post: Vec<QueuedPost>,
}

#[derive(Serialize, Deserialize)]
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub media: Vec<String>,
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

pub async fn watch(cfg: &Config, http: &Client, opts: &Options, interval: Duration) -> Result<()> {
    loop {
        if let Err(e) = run_once(cfg, http, opts).await {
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
pub async fn run_once(cfg: &Config, http: &Client, opts: &Options) -> Result<usize> {
    let queue = read_queue(&opts.queue)?;
    let mut state = load_state(&opts.state)?;
    let mut failures = 0;
    let now = Utc::now();

    for item in &queue {
        if item.at.is_some_and(|at| at > now) {
            continue;
        }
        let targets = match platforms::select(cfg, &item.to) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("[{}] skipped: {e:#}", item.id);
                continue;
            }
        };

        let entries = state.posts.entry(item.id.clone()).or_default();
        let pending: Vec<_> = targets
            .into_iter()
            .filter(|p| match entries.get(p.name()) {
                None => true,
                Some(Entry::Failed { passes, .. }) => *passes < MAX_PASSES,
                Some(_) => false,
            })
            .collect();
        if pending.is_empty() {
            continue;
        }

        let post = match Post::new(
            Some(item.id.clone()),
            item.text.clone(),
            item.title.clone(),
            item.link.clone(),
            &item.media,
        )
        .and_then(|post| pipeline::validate(&pending, &post).map(|_| post))
        {
            Ok(post) => post,
            Err(e) => {
                // Not recorded: fixing the queue file makes it go out on the next pass.
                eprintln!("[{}] not posted: {e:#}", item.id);
                continue;
            }
        };

        let names: Vec<&str> = pending.iter().map(|p| p.name()).collect();
        if opts.dry_run {
            println!("[{}] due, would post to: {}", item.id, names.join(", "));
            continue;
        }
        println!("[{}] posting to: {}", item.id, names.join(", "));

        // Recorded before sending, so a crash mid-publish can't lead to a repost.
        let started = Utc::now();
        for name in &names {
            entries.insert(name.to_string(), Entry::InProgress { started });
        }
        save_state(&opts.state, &state)?;

        let outcomes = pipeline::publish(http, &pending, &post, opts.attempts).await;

        let entries = state.posts.entry(item.id.clone()).or_default();
        for outcome in outcomes {
            let previous_passes = match entries.get(outcome.platform) {
                Some(Entry::Failed { passes, .. }) => *passes,
                _ => 0,
            };
            let entry = match outcome.result {
                Ok(published) => {
                    println!(
                        "  ✓ {:<10} {}",
                        outcome.platform,
                        published.url.as_deref().unwrap_or(&published.id)
                    );
                    Entry::Published {
                        id: published.id,
                        url: published.url,
                        at: Utc::now(),
                    }
                }
                Err(e) => {
                    failures += 1;
                    println!("  ✗ {:<10} {e:#}", outcome.platform);
                    Entry::Failed {
                        error: format!("{e:#}"),
                        passes: previous_passes + 1,
                        at: Utc::now(),
                    }
                }
            };
            entries.insert(outcome.platform.to_string(), entry);
        }
        save_state(&opts.state, &state)?;
    }
    Ok(failures)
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
        anyhow::bail!("a queued post with id '{}' already exists", item.id);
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
                "due": p.at.map_or(true, |at| at <= now),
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

fn load_state(path: &Path) -> Result<State> {
    let mut state = read_state(path)?;
    let mut interrupted = false;
    for (id, entries) in state.posts.iter_mut() {
        for (platform, entry) in entries.iter_mut() {
            if let Entry::InProgress { started } = entry {
                eprintln!(
                    "[{id}] {platform}: a previous run stopped while publishing, so it may already be live. \
                     Marked unknown and skipped; check {platform} and delete the entry in {} to post again.",
                    path.display()
                );
                *entry = Entry::Unknown { started: *started };
                interrupted = true;
            }
        }
    }
    // Persist right away so the warning is shown once, not on every pass.
    if interrupted {
        save_state(path, &state)?;
    }
    Ok(state)
}

/// Write to a temp file then rename, so a crash never leaves half a state file.
fn save_state(path: &Path, state: &State) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(state)?)
        .with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))
}
