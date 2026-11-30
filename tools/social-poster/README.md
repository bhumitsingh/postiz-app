# social-poster

A small Rust CLI for publishing one post to many social networks at once, or on
a schedule from a queue file. It's a single static binary with no database or
daemon to run.

Supported platforms: **X, Instagram, Facebook Pages, Reddit, Discord, Telegram,
Mastodon, Bluesky, LinkedIn**.

```
post ──► validate on every target ──► publish to all, concurrently ──► one result per platform
          (nothing is sent if any           (retries only when it's
           platform would reject it)          safe: 429, 503, connect)
```

## Build

```bash
cargo build --release
```

The binary is `target/release/social-poster`.

## Configure

```bash
cp poster.example.toml poster.toml
```

Keep only the platforms you use. A value written as `"${NAME}"` is read from
the environment. If a variable isn't set, that platform is disabled rather than
breaking the run. To see which platforms are ready:

```bash
social-poster check
```

## Web UI

```bash
social-poster serve
```

Open the URL it prints (`http://127.0.0.1:8787/#<token>`). From the page you can:

- pick platforms (any without credentials show as crossed out, with the reason on hover)
- write the post and see each platform's problems as you type, before anything is sent
- add media by URL, or upload files, which are saved to `media-uploads/`
- **Post now**, or **Add to queue** with an optional date and time
- watch the queue update, with a ✓ link, ✗ error or ? (interrupted) per platform

`serve` also runs the scheduler: due posts in `posts.toml` go out every
`--interval` seconds (60 by default). Pass `--no-scheduler` for the UI alone.
Posts added from the UI are appended to `posts.toml`, so the CLI and the UI
share one queue.

Anyone who can call this server can post to your accounts, so it listens on
127.0.0.1 only, and each start generates a new token. The token travels in the
URL fragment, which is never sent to servers or logged, and the page removes it
from the address bar. Requests whose `Host` isn't localhost are refused. Don't
put it behind a public proxy.

## Post now

```bash
social-poster post --text "Hello everywhere" --dry-run
social-poster post --text "Hello everywhere"
social-poster post --to x,bluesky,mastodon --text "New blog post" --link https://example.com/post
social-poster post --to instagram,facebook --text "Launch day" -m https://cdn.example.com/a.jpg -m https://cdn.example.com/b.jpg
social-poster post --to reddit --title "Show r/rust: social-poster" --text "Body text"
echo "from a script" | social-poster post --text - --to discord,telegram --json
```

The exit code is `0` when every platform succeeds, `1` when any of them fails
(the rest are still posted), and `2` when the post is invalid or the config is
broken, in which case nothing is sent.

## Scheduled pipeline

```bash
cp posts.example.toml posts.toml
social-poster run                 # publish everything that's due, then exit (good for cron)
social-poster run --watch         # keep running, check every 60s (--interval to change)
social-poster run --dry-run       # show what's due
```

Every post has a stable `id`. Results are written to `posts.state.json` per post
and platform, so re-running never reposts what already went out:

| state | what happens next |
|---|---|
| `published` | never sent again |
| `failed` | retried on later runs, up to 3 runs |
| `unknown` | the process died while publishing, so the post may be live. It's skipped until you check the platform and delete the entry |

You can edit the queue while `--watch` is running; it's re-read on every pass.
A post that fails validation isn't recorded, so fixing it in the queue is
enough for it to go out on the next pass.

## How each platform is used

| Platform | Auth | Text limit | Media |
|---|---|---|---|
| X | OAuth 2.0 user token (`tweet.write users.read media.write`) | 280 (`max_chars` to raise) | up to 4 images |
| Facebook | Page access token (`pages_manage_posts`) | 63,206 | images (up to 10) or one video, **public URLs** |
| Instagram | Graph token (`instagram_content_publish`) | 2,200 | **required**: 1 to 10 images/videos, **public URLs**. One video is posted as a Reel; several items become a carousel |
| Reddit | script app plus username and password | title 300 | link post from `--link` or the first image URL, otherwise a text post. `--title` is required |
| Discord | webhook URL | 2,000 | up to 10 files. `@everyone` and role mentions are disabled |
| Telegram | bot token plus chat id | 4,096 (1,024 with media) | up to 10 photos/videos |
| Mastodon | access token (`write:statuses write:media`) | 500 (`max_chars`) | up to 4 |
| Bluesky | app password | 300 | up to 4 images under 1 MB. Links are made clickable |
| LinkedIn | token with `w_member_social` | 3,000 | up to 20 images |

Media can be a public `https://` URL or a local file. The type comes from the
file extension. Bytes are downloaded at most once, and only for platforms that
upload them.

## Notes and limits

- **Tokens aren't refreshed.** X and LinkedIn tokens expire. Refresh them
  outside the tool, for example in the script that exports the environment.
- **No double posts on retry.** Only failures where the post certainly wasn't
  created are retried. A timeout or a 500 is reported as a failure rather than
  risking a duplicate. Mastodon also gets an `Idempotency-Key`.
- Video is not supported on X, Bluesky, LinkedIn or Reddit. Validation says so
  before anything is sent.
- Secrets never show up in error messages. URLs are stripped from transport
  errors because the Telegram and Discord URLs contain tokens.
- To add a platform, add a config struct in `src/config.rs`, a file in
  `src/platforms/` implementing `Platform`, and one line in
  `platforms::configured`.

## Test

```bash
cargo test
```

The unit tests cover retry rules, link facets, LinkedIn escaping, media type
detection and link handling. Platform calls have to be tested against real
accounts: use `--dry-run` first, then a test subreddit, a private Discord
channel, and so on.
