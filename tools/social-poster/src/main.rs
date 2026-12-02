mod config;
mod http;
mod pipeline;
mod platforms;
mod post;
mod queue;
mod serve;
mod tokens;

#[cfg(test)]
mod mock_tests;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use platforms::Ctx;
use post::{Content, MediaSpec, Post};
use std::{
    collections::BTreeMap, net::SocketAddr, path::PathBuf, process::ExitCode, sync::Arc,
    time::Duration,
};
use tokio::io::AsyncReadExt;

#[derive(Parser)]
#[command(
    name = "social-poster",
    version,
    about = "Publish posts to X, Instagram, Facebook, Reddit, Discord, Telegram, Mastodon, Bluesky and LinkedIn"
)]
struct Cli {
    /// Credentials file.
    #[arg(
        short,
        long,
        global = true,
        env = "SOCIAL_POSTER_CONFIG",
        default_value = "poster.toml"
    )]
    config: PathBuf,

    /// Tries per platform when it rate-limits or can't be reached.
    #[arg(long, global = true, default_value_t = 3)]
    attempts: u32,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Publish one post now.
    Post {
        /// The post text. Use `-` to read it from stdin.
        #[arg(short, long, default_value = "")]
        text: String,
        /// Required by Reddit; shown in bold on Discord; ignored elsewhere.
        #[arg(long)]
        title: Option<String>,
        /// A link. Facebook and Reddit post it as a link; elsewhere it's appended to the text.
        #[arg(long)]
        link: Option<String>,
        /// Image or video: a public URL or a local file. Repeat for several.
        #[arg(short, long)]
        media: Vec<String>,
        /// Alt text for the media, in the same order as --media.
        #[arg(long)]
        alt: Vec<String>,
        /// Different text on one platform, e.g. --override "x=Short version".
        #[arg(long = "override", value_name = "PLATFORM=TEXT")]
        overrides: Vec<String>,
        /// Split text that's too long into a thread on X, Bluesky and Mastodon.
        #[arg(long)]
        thread: bool,
        /// Comma-separated platforms, or `all` (default: every configured one).
        #[arg(long, value_delimiter = ',')]
        to: Vec<String>,
        /// Validate and show what would be posted, without posting.
        #[arg(long)]
        dry_run: bool,
        /// Print results as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Publish due posts from a queue file, once or continuously.
    Run {
        #[arg(short, long, default_value = "posts.toml")]
        queue: PathBuf,
        /// Where published posts are recorded (default: <queue>.state.json).
        #[arg(long)]
        state: Option<PathBuf>,
        /// Keep running and check the queue every --interval seconds.
        #[arg(long)]
        watch: bool,
        #[arg(long, default_value_t = 60)]
        interval: u64,
        #[arg(long)]
        dry_run: bool,
    },
    /// List configured and disabled platforms.
    Check {
        /// Also log in to each platform (read-only, nothing is posted).
        #[arg(long)]
        online: bool,
    },
    /// Open a local web UI to compose, post and schedule. Also runs the queue.
    Serve {
        /// Address to listen on. Keep it on 127.0.0.1 unless it runs in a container.
        #[arg(long, default_value = "127.0.0.1:8787")]
        listen: SocketAddr,
        #[arg(short, long, default_value = "posts.toml")]
        queue: PathBuf,
        /// Where published posts are recorded (default: <queue>.state.json).
        #[arg(long)]
        state: Option<PathBuf>,
        /// Seconds between queue checks.
        #[arg(long, default_value_t = 60)]
        interval: u64,
        /// Serve the UI without publishing due queue posts in the background.
        #[arg(long)]
        no_scheduler: bool,
        /// Where files uploaded from the UI are stored.
        #[arg(long, default_value = "media-uploads")]
        media_dir: PathBuf,
        /// A host name it's reached by behind a proxy, e.g. box.tailnet.ts.net.
        /// Requires SOCIAL_POSTER_PASSWORD.
        #[arg(long, env = "SOCIAL_POSTER_PUBLIC_HOST", value_delimiter = ',')]
        public_host: Vec<String>,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(2)
        }
    }
}

fn exit(failed: usize) -> ExitCode {
    if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

async fn run() -> Result<ExitCode> {
    let cli = Cli::parse();
    let cfg = match &cli.command {
        // The UI can add the first account itself.
        Command::Serve { .. } => config::load_or_empty(&cli.config)?,
        _ => config::load(&cli.config)?,
    };
    let http = reqwest::Client::builder()
        .user_agent(concat!("social-poster/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(300))
        .build()?;
    let ctx = Ctx {
        http,
        tokens: Arc::new(tokens::Tokens::new(cfg.tokens_path.clone())),
    };

    match cli.command {
        Command::Check { online } => {
            let configured = platforms::configured(&cfg);
            if online {
                for (name, result) in pipeline::verify(&ctx, &configured).await {
                    match result {
                        Ok(account) => println!("  ✓ {name:<10} {account}"),
                        Err(e) => println!("  ✗ {name:<10} {e:#}"),
                    }
                }
            } else {
                for p in &configured {
                    println!("  ✓ {}", p.name());
                }
            }
            for (name, reason) in &cfg.disabled {
                println!("  - {name} (disabled: {reason})");
            }
            Ok(ExitCode::SUCCESS)
        }

        Command::Serve {
            listen,
            queue: queue_path,
            state,
            interval,
            no_scheduler,
            media_dir,
            public_host,
        } => {
            let opts = queue::Options {
                state: state.unwrap_or_else(|| queue::default_state_path(&queue_path)),
                queue: queue_path,
                attempts: cli.attempts,
                dry_run: false,
            };
            serve::run(serve::Settings {
                cfg,
                ctx,
                queue: opts,
                listen,
                interval: (!no_scheduler).then(|| Duration::from_secs(interval.max(5))),
                media_dir,
                config_path: cli.config,
                // Only from the environment: a flag would show up in `ps`.
                password: std::env::var("SOCIAL_POSTER_PASSWORD")
                    .ok()
                    .filter(|p| !p.is_empty()),
                public_hosts: public_host,
            })
            .await?;
            Ok(ExitCode::SUCCESS)
        }

        Command::Post {
            text,
            title,
            link,
            media,
            alt,
            overrides,
            thread,
            to,
            dry_run,
            json,
        } => {
            let text = if text == "-" {
                let mut buf = String::new();
                tokio::io::stdin()
                    .read_to_string(&mut buf)
                    .await
                    .context("reading stdin")?;
                buf
            } else {
                text
            };
            if alt.len() > media.len() {
                bail!(
                    "--alt is given {} times but there are only {} --media",
                    alt.len(),
                    media.len()
                );
            }
            let media = media
                .into_iter()
                .enumerate()
                .map(|(i, src)| MediaSpec::Described {
                    src,
                    alt: alt.get(i).cloned(),
                })
                .collect();
            let overrides = overrides
                .iter()
                .map(|o| {
                    o.split_once('=')
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                        .with_context(|| format!("--override needs PLATFORM=TEXT, got '{o}'"))
                })
                .collect::<Result<BTreeMap<_, _>>>()?;
            let content = Content {
                text,
                title,
                link,
                media,
                overrides,
                thread,
            };
            let post = Post::new(None, &content)?;
            let targets = platforms::select(&cfg, &to)?;
            pipeline::validate(&targets, &post)?;

            if dry_run {
                for p in &targets {
                    let parts = p.preview(&post);
                    for (i, text) in parts.iter().enumerate() {
                        match parts.len() {
                            1 => println!("--- {}\n{text}", p.name()),
                            n => println!("--- {} ({}/{n})\n{text}", p.name(), i + 1),
                        }
                    }
                }
                return Ok(ExitCode::SUCCESS);
            }

            let outcomes = pipeline::publish(&ctx, &targets, &post, cli.attempts).await;
            let failed = outcomes.iter().filter(|o| o.result.is_err()).count();

            if json {
                let rows: Vec<_> = outcomes.iter().map(pipeline::Outcome::to_json).collect();
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else {
                for o in &outcomes {
                    match &o.result {
                        Ok(p) => println!(
                            "  ✓ {:<10} {}",
                            o.platform,
                            p.url.as_deref().unwrap_or(&p.id)
                        ),
                        Err(e) => println!("  ✗ {:<10} {e:#}", o.platform),
                    }
                }
            }
            Ok(exit(failed))
        }

        Command::Run {
            queue: queue_path,
            state,
            watch,
            interval,
            dry_run,
        } => {
            let opts = queue::Options {
                state: state.unwrap_or_else(|| queue::default_state_path(&queue_path)),
                queue: queue_path,
                attempts: cli.attempts,
                dry_run,
            };
            if watch {
                queue::watch(&cfg, &ctx, &opts, Duration::from_secs(interval.max(5))).await?;
                Ok(ExitCode::SUCCESS)
            } else {
                Ok(exit(
                    queue::run_once(&cfg, &ctx, &opts, &tokio::sync::Mutex::new(())).await?,
                ))
            }
        }
    }
}
