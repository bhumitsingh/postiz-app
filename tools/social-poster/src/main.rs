mod config;
mod http;
mod pipeline;
mod platforms;
mod post;
mod queue;
mod serve;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use post::Post;
use std::{path::PathBuf, process::ExitCode, time::Duration};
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
    Check,
    /// Open a local web UI to compose, post and schedule. Also runs the queue.
    Serve {
        #[arg(long, default_value_t = 8787)]
        port: u16,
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

async fn run() -> Result<ExitCode> {
    let cli = Cli::parse();
    let cfg = config::load(&cli.config)?;
    let http = reqwest::Client::builder()
        .user_agent(concat!("social-poster/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(300))
        .build()?;

    match cli.command {
        Command::Check => {
            for p in platforms::configured(&cfg) {
                println!("  ✓ {}", p.name());
            }
            for (name, reason) in &cfg.disabled {
                println!("  - {name} (disabled: {reason})");
            }
            Ok(ExitCode::SUCCESS)
        }

        Command::Serve {
            port,
            queue: queue_path,
            state,
            interval,
            no_scheduler,
            media_dir,
        } => {
            let opts = queue::Options {
                state: state.unwrap_or_else(|| queue::default_state_path(&queue_path)),
                queue: queue_path,
                attempts: cli.attempts,
                dry_run: false,
            };
            serve::run(serve::Settings {
                cfg,
                http,
                queue: opts,
                port,
                interval: (!no_scheduler).then(|| Duration::from_secs(interval.max(5))),
                media_dir,
                config_path: cli.config,
            })
            .await?;
            Ok(ExitCode::SUCCESS)
        }

        Command::Post {
            text,
            title,
            link,
            media,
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
            let post = Post::new(None, text, title, link, &media)?;
            let targets = platforms::select(&cfg, &to)?;
            pipeline::validate(&targets, &post)?;

            if dry_run {
                let names: Vec<_> = targets.iter().map(|p| p.name()).collect();
                println!("valid for: {}", names.join(", "));
                println!("---\n{}", post.text_with_link());
                return Ok(ExitCode::SUCCESS);
            }

            let outcomes = pipeline::publish(&http, &targets, &post, cli.attempts).await;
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
            Ok(if failed == 0 {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            })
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
                queue::watch(&cfg, &http, &opts, Duration::from_secs(interval.max(5))).await?;
                Ok(ExitCode::SUCCESS)
            } else {
                let failed = queue::run_once(&cfg, &http, &opts).await?;
                Ok(if failed == 0 {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::from(1)
                })
            }
        }
    }
}
