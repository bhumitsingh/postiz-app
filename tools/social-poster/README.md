# social-poster

A small Rust tool for publishing one post to many social networks at once, or on
a schedule from a queue file. It's a single binary with a CLI and a local web
UI, and no database.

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

The easiest way is the web UI: run `social-poster serve`, open the **Accounts**
tab, and paste each platform's keys. Every platform has a short guide with a
link to where its keys come from, and saving tests the connection right away.

Or edit the file by hand:

```bash
cp poster.example.toml poster.toml
```

Keep only the platforms you use. A value written as `"${NAME}"` is read from
the environment. If a section's variable isn't set, that platform is disabled
rather than breaking the run.

Before posting anything, check that every account works. This logs in and reads
the account name, and posts nothing:

```bash
social-poster check --online
```

```
  ✓ x          @yourname
  ✓ discord    webhook "Announcements"
  ✗ mastodon   HTTP 401: {"error":"The access token is invalid"}
```

### Tokens that expire

X user tokens last 2 hours and LinkedIn tokens 60 days. Give X a
`refresh_token` and `client_id` (from an app with the `offline.access` scope)
and the tool renews the access token itself before it expires. Refresh tokens
rotate when used, so the newest one is kept in `poster.tokens.json` next to
the config (created with mode 600; keep it private). LinkedIn works the same
way for apps that LinkedIn has approved for refresh tokens.

Run only one `serve` or `run --watch` per config, so two processes don't spend
the same refresh token.

## Web UI

```bash
social-poster serve
```

Open the URL it prints (`http://127.0.0.1:8787/#<token>`). It starts even
without a `poster.toml`, on the Accounts tab. The page has three tabs:

- **Compose.** Pick platforms, write the post, and see a preview per platform
  with a ✓ or the exact reason it would be refused, including where a thread
  splits. Set **different text per platform**, add media by URL, upload,
  drag and drop or paste, reorder it and give it **alt text**. Pick a time
  ("In 1 hour", "Tomorrow 09:00"…) or leave it for the next pass. The draft is
  kept in the browser until you post it. <kbd>Ctrl</kbd>+<kbd>Enter</kbd>
  adds it to the queue.
- **Queue.** Counts of waiting, published and failed posts that filter the
  list; each post shows its time, its result per platform with links, and
  every detail. **Edit** a post that hasn't gone out, **Retry** failed or
  interrupted platforms, **Delete**.
- **Accounts.** Set up, edit, test and remove each platform and the failure
  alerts. Keys are written to `poster.toml` (mode 600, comments kept) and are
  never sent back to the browser: a saved key shows as "saved", and leaving
  the field empty keeps it. Enter `${NAME}` to read a key from the
  environment instead. Changing a key also drops any token renewed for the
  old one.

`serve` also runs the scheduler: due posts in `posts.toml` go out every
`--interval` seconds (60 by default). Pass `--no-scheduler` for the UI alone.
The UI and the CLI share one queue file. Edits to `poster.toml` are picked up
without a restart.

Anyone who can call this server can post to your accounts, so it listens on
127.0.0.1, and each start generates a new token. The token travels in the URL
fragment, which is never sent to servers or logged, and the page removes it
from the address bar. Requests whose `Host` isn't localhost are refused.

### Reaching it from other devices

To open it from your phone or another machine, put it behind a proxy that
adds HTTPS, such as Tailscale, and set two things:

- `SOCIAL_POSTER_PASSWORD`: a password of 20 or more characters. The page then
  shows a login form instead of needing the printed link, and the password
  stays the same across restarts. It's read only from the environment.
- `--public-host` (or `SOCIAL_POSTER_PUBLIC_HOST`): the name the proxy is
  reached by, e.g. `box.tailnet.ts.net`. Other names are still refused, and it
  won't start with a public host but no password.

After 30 wrong passwords in a minute, every request is refused until the
minute is over. Prefer a proxy only your own devices can reach (`tailscale
serve`). With a public one (`tailscale funnel`), the password is all that
protects your accounts, so make it long and random:

```bash
docker run -d --name social-poster --restart unless-stopped \
  -p 127.0.0.1:8790:8787 -v "$PWD/data:/data" --user "$(id -u):$(id -g)" \
  -e SOCIAL_POSTER_PASSWORD -e SOCIAL_POSTER_PUBLIC_HOST=box.tailnet.ts.net \
  social-poster
tailscale funnel --bg --https=443 http://127.0.0.1:8790
```

## Post now

```bash
social-poster post --text "Hello everywhere" --dry-run
social-poster post --text "Hello everywhere"
social-poster post --to x,bluesky,mastodon --text "New blog post" --link https://example.com/post
social-poster post --to instagram,facebook --text "Launch day" \
  -m https://cdn.example.com/a.jpg --alt "The team on stage" \
  -m https://cdn.example.com/b.jpg --alt "The crowd"
social-poster post --text "$(cat long-announcement.txt)" --thread --to x,bluesky,mastodon
social-poster post --text "Full announcement…" --override "x=Short version for X" --to x,linkedin
social-poster post --to reddit --title "Show r/rust: social-poster" --text "Body text"
echo "from a script" | social-poster post --text - --to discord,telegram --json
```

`--dry-run` prints the exact text each platform would get.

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

A queued post takes the same fields as the UI: `text`, `title`, `link`, `media`
(a path or URL, or `{ src = "…", alt = "…" }`), `overrides` (text per platform),
`thread`, `to` and `at`. See `posts.example.toml`.

Every post has a stable `id`. Results are written to `posts.state.json` per post
and platform, so re-running never reposts what already went out:

| state | what happens next |
|---|---|
| `published` | never sent again |
| `failed` | the platform refused it (a 4xx, or it couldn't be reached), so nothing went out. Retried on later runs, up to 3 runs |
| `unknown` | it **may be live**: the request timed out or got a 5xx, a thread stopped partway, or the process died while publishing. Never retried automatically; check the platform, then click **Retry** if it isn't there |

The CLI and the UI follow the same rule. Only failures that prove nothing was
posted are retried, so a slow or flaky platform can't make a post appear twice.

You can edit the queue while the scheduler runs; it's re-read on every pass. A
post that fails validation isn't recorded, so fixing it is enough for it to go
out on the next pass.

### Failure alerts

Add a `[notify]` section with a Discord or Slack incoming webhook to get a
message whenever a scheduled post fails or is interrupted (`on = "all"` also
reports successes). Alerts only cover scheduled posts: when you post from the
CLI or the UI, you see the result straight away.

## Run it as a service

- **systemd:** `contrib/social-poster.service` runs `serve` at boot, with
  hardening and restart on failure. Installation steps are in the file.
- **Docker:** see the top of the `Dockerfile`. Mount a directory at `/data` for
  the config, queue and state (keys added in the UI land there too, so keep it
  private), and publish the port on `127.0.0.1` only:
  `-p 127.0.0.1:8787:8787`. Any host port works, for example
  `-p 127.0.0.1:9000:8787`.

## How each platform is used

| Platform | Auth | Text limit | Media | Thread |
|---|---|---|---|---|
| X | OAuth 2.0 user token or refresh token (`tweet.write users.read media.write offline.access`) | 280, counted the way X counts: links are 23, CJK and emoji 2 | up to 4 images or 1 video, with alt text | ✓ |
| Facebook | Page access token (`pages_manage_posts`) | 63,206 | up to 10 images or 1 video; URLs or local files | |
| Instagram | Graph token (`instagram_content_publish`) | 2,200 | **required**: 1 to 10 images/videos, **public URLs**. One video becomes a Reel; several items a carousel | |
| Reddit | script app plus username and password | title 300 | link post from the link or first image URL, otherwise a text post. Title required | |
| Discord | webhook URL | 2,000 | up to 10 files, alt text as descriptions. `@everyone` and role pings disabled | |
| Telegram | bot token plus chat id | 4,096 (1,024 with media) | up to 10 photos/videos | |
| Mastodon | access token (`write:statuses write:media`) | 500 (`max_chars`), links count 23 | up to 4, or 1 video, with alt text | ✓ |
| Bluesky | app password | 300 graphemes | up to 4 images under 1 MB, or 1 video up to 100 MB, with alt text. Clickable links and a preview card for the link | ✓ |
| LinkedIn | token or refresh token with `w_member_social` | 3,000 | up to 20 images or 1 video, with alt text | |

Media can be a public `https://` URL or a local file. The type comes from the
file extension. Bytes are downloaded at most once, and only for platforms that
upload them.

## Notes and limits

- **No double posts on retry.** Only failures where the post certainly wasn't
  created are retried: a 429 or 503, or no connection. A timeout, a 5xx, or a
  thread that failed after its first part is reported as "may be live" instead.
  Mastodon also gets an `Idempotency-Key`.
- **Threads** split at word boundaries and number each part (`1/3`). Media and
  the link card go on the first part.
- **Alt text** isn't sent to Facebook, Instagram, Reddit or Telegram, which
  have no field for it in these APIs.
- Secrets never show up in error messages. URLs are stripped from transport
  errors because the Telegram and Discord URLs contain tokens.
- Every API base URL can be overridden in the config (`api_base`,
  `graph_base`, `auth_base`, `token_url`, `video_service`), for proxies and
  for the tests.
- To add a platform, add a config struct in `src/config.rs`, a file in
  `src/platforms/` implementing `Platform` (`validate`, `publish`, `verify`),
  and one line in `platforms::configured`.

## Test

```bash
cargo test
```

`src/mock_tests.rs` runs every platform against a local mock API and checks
the exact requests: paths, auth headers, bodies, upload sequences, thread
replies, token refresh, and the scheduler's state and alerts. The other tests
cover counting, thread splitting, link facets, Open Graph parsing, LinkedIn
escaping and queue editing.

The mocks prove the requests match what the code intends. They can't prove a
platform accepts them, so before relying on one, run `check --online` and send
a first post to a test account: a private Discord channel, a test subreddit,
and so on.
