# Fanfold

[![Release](https://github.com/arlllk/Fanfold/actions/workflows/release.yml/badge.svg)](https://github.com/arlllk/Fanfold/actions/workflows/release.yml)
[![CodeQL](https://github.com/arlllk/Fanfold/actions/workflows/github-code-scanning/codeql/badge.svg)](https://github.com/arlllk/Fanfold/security/code-scanning)
[![Image scan](https://github.com/arlllk/Fanfold/actions/workflows/scan.yml/badge.svg)](https://github.com/arlllk/Fanfold/actions/workflows/scan.yml)
[![Latest release](https://img.shields.io/github/v/release/arlllk/Fanfold?sort=semver)](https://github.com/arlllk/Fanfold/releases/latest)
[![Container image](https://img.shields.io/badge/ghcr.io-arlllk%2Ffanfold-blue?logo=docker&logoColor=white)](https://github.com/arlllk/Fanfold/pkgs/container/fanfold)
[![Rust 1.99+](https://img.shields.io/badge/rust-1.99%2B-orange?logo=rust)](Cargo.toml)
[![License](https://img.shields.io/badge/license-0BSD%20%7C%20MIT%20%7C%20Apache--2.0-blue)](#license)
[![Renovate](https://img.shields.io/badge/renovate-enabled-brightgreen?logo=renovatebot)](https://github.com/arlllk/Fanfold/issues?q=is%3Aissue+Dependency+Dashboard)

Fanfold keeps an e-reader library of [AO3](https://archiveofourown.org) works up to date.
It downloads works as EPUB files into a folder you sync to your reader (with Syncthing, for
example), and downloads them again when new chapters appear. You queue works or whole series
by pasting a link, or automatically from AO3's subscription emails.

- One small service plus a PostgreSQL database. A web page shows what is queued, running,
  finished or failed, and lets you retry.
- Books are filed by series or by author (see [the library](#the-library-and-its-history)) and
  keep their path forever, so your reader keeps your place when a work is updated.
- Everything AO3 says about a work is kept as a timeline: which update added a tag, when a work
  became restricted, how chapters and words grew.
- Each book gets a generated cover, and its
  series, rating, fandoms and tags as metadata your reader can sort and group by
  (see [what is in each book](#what-is-in-each-book)).
- If AO3 has a bad day, Fanfold backs off and retries by itself instead of failing everything.
- Optional notifications to Discord.

Downloading is done by [FanFicFare](https://github.com/JimmXinu/FanFicFare); Fanfold schedules
the work, keeps the library tidy and gives you the interface. It was inspired by
[AutomatedFanfic](https://github.com/MrTyton/AutomatedFanfic).

## Contents

[Quick start](#quick-start) · [Configuration](#configuration) · [Adding works](#adding-works) · [Sites](#sites) ·
[The library and its history](#the-library-and-its-history) ·
[What is in each book](#what-is-in-each-book) ·
[Getting past Cloudflare](#getting-past-cloudflare) · [The web interface](#the-web-interface) ·
[The container image](#the-container-image) · [Running without Docker](#running-without-docker) ·
[Operating it](#operating-it) · [Troubleshooting](#troubleshooting) · [Development](#development)

## Quick start

You need Docker (or Podman) and a PostgreSQL database.

**1. Create the database.** Fanfold creates its own tables on first start.

```sql
CREATE USER fanfold PASSWORD 'choose-a-password';
CREATE DATABASE fanfold OWNER fanfold;
```

**2. Write `config.toml`.** Secrets are never written in the file; you point at an environment
variable or a file that holds them.

```toml
[database]
host = "postgres"                   # your PostgreSQL host
name = "fanfold"
user = "fanfold"
password = { env = "DB_PASSWORD" }
ssl_mode = "prefer"                 # disable | prefer | require | verify-ca | verify-full

[library]
path = "/library"                   # where the EPUBs go

[downloader]
python = "/opt/venv/bin/python"     # already in the image

[ao3]                               # your AO3 login (see "Getting past Cloudflare")
username = { env = "AO3_USERNAME" }
password = { env = "AO3_PASSWORD" }
```

**3. Start it.** Replace the paths and secrets. The flags make the container read-only and
unprivileged (see [The container image](#the-container-image)); they are optional.

```sh
docker run -d --name fanfold --restart unless-stopped \
  --read-only --cap-drop ALL --security-opt no-new-privileges \
  --tmpfs /tmp/fanfold:rw,nosuid,nodev,noexec,mode=0770,uid=10001,gid=10001 \
  --tmpfs /run/fanfold:rw,nosuid,nodev,noexec,mode=0700,uid=10001,gid=10001 \
  -v /srv/fanfold/library:/library \
  -v "$PWD/config.toml":/etc/fanfold/config.toml:ro \
  -e DB_PASSWORD -e AO3_USERNAME -e AO3_PASSWORD \
  -p 8080:8080 \
  ghcr.io/arlllk/fanfold:latest
```

Check the configuration first if you like; it validates the file and that every secret
resolves, without touching the network or the database:

```sh
docker run --rm -v "$PWD/config.toml":/etc/fanfold/config.toml:ro \
  -e DB_PASSWORD -e AO3_USERNAME -e AO3_PASSWORD ghcr.io/arlllk/fanfold:latest check-config
```

**4. Add a work.** Open <http://localhost:8080>, paste a link such as
`https://archiveofourown.org/works/123`, and press **Download**. The EPUB appears in
`/srv/fanfold/library` and the page shows the result. Point your reader's sync at that folder.

> The web interface has no login of its own. Put it behind your reverse proxy or
> authentication gateway before exposing it beyond your own machine.

## Configuration

One TOML file, `/etc/fanfold/config.toml` in the image (override with `--config PATH` or
`FANFOLD_CONFIG`). A complete, commented example is in
[`config/config.example.toml`](config/config.example.toml). Fanfold refuses to start, and
lists every problem at once, if something is wrong. Changing the file requires a restart.

**Secrets** are references, never values. A plain string where a secret belongs is rejected.

```toml
password = { env = "NAME" }            # an environment variable
password = { file = "/run/secrets/x" } # a file (a trailing newline is ignored)
```

**Durations** are a whole number plus a unit: `"500ms"`, `"30s"`, `"5m"`, `"2h"`, `"1d"`.

| Section | Setting (default) | What it does |
|---|---|---|
| `[database]` | `host`, `port` (5432), `name`, `user`, `password`, `ssl_mode` (`require`), `max_connections` (5) | PostgreSQL connection. Use a session-level connection: a pooler in transaction mode breaks live updates. |
| `[library]` | `path`, `scratch` (`/tmp/fanfold`) | `path` is the folder of finished books; `scratch` is temporary per-download space. |
| `[ao3]` | `username`, `password` | Your AO3 login. Required unless you use [fanfold-browser](#getting-past-cloudflare); with it, optional and only used for works that need a login. |
| `[downloader]` | `python`, `timeout` (`10m`), `personal_ini` | The Python with FanFicFare installed, the longest one download may take, and where the generated FanFicFare settings are written. |
| `[downloader.browser]` | `url`, `timeout` (`180s`) | Send every request, logins included, through fanfold-browser. See [Getting past Cloudflare](#getting-past-cloudflare). |
| `[retry]` | `max_attempts` (5), `base` (`1m`), `cap` (`1h`) | A failing job is retried with a doubling delay (with `1m`/`1h`: 1, 2, 4, 8... minutes, then hourly), AO3 outages and rate limits included, so a struggling AO3 is asked ever more rarely. Only failures that are the work's own fault use up attempts; AO3 being down does not. |
| `[breaker]` | `failure_threshold` (3), `open_for` (`2m`), `max_open_for` (`1h`) | After this many site-wide failures in a row from one site, Fanfold pauses that site's downloads and probes it now and then. Each site has its own breaker: trouble on Wattpad does not hold up AO3. |
| `[worker]` | `poll_interval` (`5s`), `concurrency` (1) | Keep concurrency at 1: AO3 rate-limits. |
| `[web]` | `listen` (`0.0.0.0:8080`), `ops_listen` (`0.0.0.0:9090`), `page_size` (20), `moon_reader_button` (`"android"`) | The interface, and the health and metrics port. `moon_reader_button` is when book pages offer "Open in Moon+ Reader" (needs the [fanfold-moonbridge](https://github.com/arlllk/fanfold-moonbridge) Android app): `"android"`, `"always"` or `"never"`. |
| `[mail]` | see [Adding works](#adding-works) | Optional. Queue works from AO3 emails. |
| `[watch]` | `enabled` (`true`), `ongoing` (`6h`), `complete` (`7d`), `tick` (`10m`) | Look for updates of works on sites that send no email (Wattpad): a work still being written every `ongoing`, one marked complete every `complete` (at least `15m` each). Every `tick` Fanfold checks which works are due. See [Updates without email](#updates-without-email). |
| `[sites.<site>]` | `enabled` (`true`), `fanficfare` (`""`) | Per site works are downloaded from (`ao3`, `wattpad`): `enabled = false` refuses its links and stops its downloads; `fanficfare` adds FanFicFare settings (ini lines, no `[section]`) to the site's section. See [Sites](#sites). |
| `[discord]` | `webhook`, `failures_webhook`, `ui_url` | Optional. Rich messages for new books, new chapters and followed series go to `webhook`; failures (gave up, a site unhealthy, a site back) only to `failures_webhook`, if set (a muted channel works well). `ui_url` links each message to its job. |

Logs go to standard output: what started (version, sites, mail, Discord), every job's progress
(`job=12 target=work 5`: where it downloads from, the result), retries as warnings, a job given
up and a site that stopped answering as errors, and the site coming back. `RUST_LOG=debug` adds
the downloader's own output; `FANFOLD_LOG_FORMAT=json` switches to JSON lines.

## Adding works

**By hand.** Paste a link into the web page, or run

```sh
docker exec fanfold fanfold enqueue https://archiveofourown.org/works/123
```

A work that is already queued or running is not queued twice. Links with `?view_adult=true`
or a chapter path are understood. A Wattpad story's link (`https://www.wattpad.com/story/123-…`)
works too: a work found only on Wattpad is a work of its own, described by Wattpad.

**A whole series.** Paste a series link (`https://archiveofourown.org/series/123`). Fanfold
lists the series, follows it, and queues every work in it; each is filed under the series'
folder. Pressing **List the series again** on its job later queues any works added since.

**From AO3's subscription emails.** Subscribe to the works or authors you follow on AO3 and
forward the notifications to a mailbox on a JMAP server (tested with
[Stalwart](https://stalw.art); any JMAP server should do). Then add:

```toml
[mail]
jmap_url = "https://mail.example.org"       # where the server publishes its JMAP session
username = "fanfold@example.org"
password = { env = "MAIL_PASSWORD" }
allowed_senders = ["archiveofourown.org"]   # only mail from these senders is used
poll_interval = "60s"                       # new mail also wakes it immediately (push)
backfill = "7d"                             # first start only: how far back to read
```

- Each notification becomes a download of the work it mentions. A burst of chapter
  notifications for the same work, even weeks of them, collapses into one download.
- A series link in a notification (AO3's series subscriptions send one) makes Fanfold follow
  that series: new works in it are filed under its folder. Only the works the email links are
  downloaded; the rest of the series is not fetched again.
- Fanfold reads the mailbox and changes nothing in it, and it remembers where it stopped, so
  a restart never re-downloads old mail.
- The sender match ignores punctuation, so relay-rewritten senders such as
  `do-not-reply_at_archiveofourown_org_x` still match.
- JMAP servers tell clients where their API lives. That address must be reachable from where
  Fanfold runs (the server's public name must resolve to it, with a valid certificate).
- If another tool reads the same mailbox, both will download; point one at a different mailbox.

**A work deleted from AO3, from a copy on Wattpad.** If a work in your library disappears from
AO3 and its author reposted it on Wattpad, open the book's page, expand **Download from another
site…** under *Links*, and paste the story's Wattpad link
(`https://www.wattpad.com/story/123-…`, the story's page, not a chapter's). Fanfold queues a
download from Wattpad and from then on looks for updates on Wattpad instead of AO3 (see
[Updates without email](#updates-without-email)).

- The book stays where it was, under the same path, so your reader keeps it. The first
  Wattpad download replaces the AO3 book from scratch (the two sites' chapters never mix);
  later ones update it.
- The work keeps what AO3 said about it: title, creators, summary, rating, tags and series.
  Wattpad supplies the chapters, the status and the last update date (and the word count,
  when FanFicFare reports one).
- The book's page lists every link of the work; **Download from here** next to the AO3 one
  switches back, again replacing the book from scratch.
- Wattpad is fetched over plain HTTP even with fanfold-browser configured: its story API needs
  no browser and no login.

### Updates without email

AO3 emails you when a work you subscribe to gets a chapter; Wattpad does not. So Fanfold looks at the Wattpad page of every book that downloads from Wattpad: every
6 hours while the story is being written, weekly once Wattpad marks it complete (`[watch]`
changes both). A look is one small request to Wattpad's story API, which tells how many parts
the story has, when the latest was published and whether it is complete; no download, no
login. Only when that changed since the last look is an update queued (its job says *Update
check*), and it notifies you like any update.

- The first look at each story queues one update, since nothing says the book is current. When
  the book already is, that update finds no new chapter and stays quiet.
- A story Wattpad no longer has is logged as a warning and the book is left as it is; a
  Wattpad that does not answer is asked again on the next round, and while Wattpad's downloads
  are paused (see `[breaker]`) its stories are not looked at.
- **Check for updates** on a book's page still queues one at once.

## Sites

Fanfold downloads from AO3 and Wattpad. A work is Fanfold's own (its id is in the book's
address and file name), and has links to its pages on these sites; it downloads from the one
chosen on its page, else its first. A work first added from AO3 is numbered as AO3 numbers it;
others get numbers from 1,000,000,000,000. Mail notifications and series are AO3's.

Sites are plugins. Adding one takes no change to the rest of Fanfold:

1. **The site** (`crates/domain/src/site/<site>.rs`): an implementation of `Site`, which says
   its key, its name, how its links read (link to page id) and its page address. Add it to
   `SITES` in `crates/domain/src/site.rs`.
2. **The database**: a migration with one line, `INSERT INTO sites (key, name) VALUES (...)`.
   A test fails if a site in `SITES` is missing from the table.
3. **FanFicFare** (only if needed): an entry in `PROFILES`
   (`crates/adapters/fanficfare/src/sites.rs`) for settings in its ini section, the browser,
   or which of FanFicFare's lists hold which tags. FanFicFare reads most sites without one.
4. **The configuration** (optional): `[sites.<key>]` turns it off or adds FanFicFare settings.
5. **Updates** (optional, for a site that sends no email): an implementation of `PageWatcher`
   (`crates/app/src/ports.rs`) that reads a work's chapter count, latest chapter date and
   status from the site in one cheap request, like `crates/adapters/wattpad`, wired in
   `build_watch` (`crates/server/src/runtime.rs`).

## The library and its history

**Layout.** A work in a series you follow (added by link, or seen in a series email) goes under
the series; any other work under its author line:

```
series/The Harbor Saga 2000001/01 The Lighthouse Keeper 10000002.epub
series/The Harbor Saga 2000001/02 The Keeper and the Logbook 10000004.epub
single/paperboats/The Tidewater Letters 10000003.epub
```

- The part number is AO3's at the first download. A book's path, and a series' folder name,
  are chosen once and never change afterwards, even if the work is renamed, the series
  reordered, or the series followed later: e-readers key reading progress on the path.
- A work in several followed series goes under the first one AO3 lists on the work's page.

**History.** Every download records what AO3 said about the work, in PostgreSQL. A new
*version* is written only when something changed (title, summary, rating, status, restricted,
dates, chapter and word counts, authors, tags, series, chapters); hits, kudos, comments and
bookmarks are recorded on every visit without counting as a change. Each tag, author, series
membership and chapter is a span from the version that added it to the one that removed it.
FanFicFare's full answer is kept with each version (`raw`, JSON) for anything not parsed.

| Table or view | Holds |
|---|---|
| `work_timeline` (view) | every version of every work, with readable times |
| `work_tag_timeline` (view) | when each tag was added and removed, and the work's update date and chapter count then |
| `work_versions` | the versions (`raw` holds FanFicFare's answer) |
| `work_tags`, `work_authors`, `work_series`, `work_chapters` | the spans (`added_in`, `removed_in` are version ids) |
| `work_stats` | hits, kudos, comments and bookmarks per visit |
| `series`, `series_versions` | followed series, their folders, and each listing |

```sql
-- With which update was a tag added?
SELECT work_id, added_with_update_of, chapters_when_added
FROM work_tag_timeline WHERE name = 'Fluff';

-- How a work grew.
SELECT seen_at, updated_on, chapters_posted, chapters_total, words, status, restricted
FROM work_timeline WHERE work_id = 10000004 ORDER BY version;
```

## What is in each book

FanFicFare writes the chapters and a title page. Fanfold then adds, after every download:

- **A cover**, the first page: title, author, fandom, series and part, the rating's colour,
  and progress (chapters, words, last update). Works of the same fandom share a colour.
- **Metadata your reader can group by**: the series and part number, and the tags labelled by
  kind (`Rating: …`, `Fandom: …`, `Relationship: …`, `Character: …`, `Tag: …`,
  `Status: Complete`), so a reader's tag list sorts them into groups.

Nothing follows the story, so an update never moves your place in the book: there is no
update log or "about" page at the back (books that have one lose it at their next check).
The work's details are on the title page and on its page in the library.

The same facts are in the book as structured `ao3:` metadata for other software
([reference](docs/epub-metadata.md)). Books already in the library get all of this at their
next check, even when the work has no new chapters.

## Getting past Cloudflare

AO3 sits behind Cloudflare, and Cloudflare ties the clearance it gives a browser to that
browser: its cookies do not work when another program sends them, and trying marks the client
as a bot. So the reliable way is to make every request from one real browser.

### fanfold-browser (recommended)

fanfold-browser is a small service, shipped as its own image (`ghcr.io/arlllk/fanfold-browser`,
released with the same versions as Fanfold), that runs one [Camoucat](https://camoubrowser.com) (formerly Camoufox)
browser and makes every request Fanfold sends to AO3: pages, the login token and the login
form itself. The browser keeps all the cookies (Cloudflare's clearance, AO3's session and
login) in its profile; Fanfold and FanFicFare keep none.

```sh
docker volume create fanfold-browser
docker run -d --name fanfold-browser --restart unless-stopped \
  --read-only --cap-drop ALL --security-opt no-new-privileges \
  --tmpfs /tmp:rw,nosuid,nodev,uid=10001,gid=10001 -v fanfold-browser:/data \
  ghcr.io/arlllk/fanfold-browser:latest
```

```toml
[downloader.browser]
url = "http://fanfold-browser:8191"   # the origin only
timeout = "180s"                      # per request, waiting in its queue included
```

Keep `[ao3]` for restricted works: FanFicFare then logs in through the browser when a work asks
for it, and the browser stays logged in (keep `/data` on a volume so a restart does too).
Without `[ao3]` only public works can be downloaded, and no password is ever sent.

It is built to be light on AO3, however many downloads run at once:

- **One request at a time.** Concurrent downloads queue up and take turns, request by request;
  AO3 never sees two at once from one instance.
- **Paced.** Each request starts at least `MIN_INTERVAL_S` (6 s, plus up to half again at
  random) after the previous one, on top of FanFicFare's own pause between pages.
- **Cools down together.** When AO3 or Cloudflare refuses (HTTP 429, AO3's bot filter, a block,
  or a challenge that does not clear), the service stops sending anything for a while (2
  minutes, doubling with each refusal up to an hour) and answers every download with a rate
  limit meanwhile, which Fanfold's retries back off from.
- **Bounded.** At most `MAX_QUEUE` (16) requests wait; a request whose time runs out while
  waiting is dropped, not sent late.

Its settings are environment variables: `BROWSER_PROXY` (an HTTP proxy the browser goes
through, for example to leave from a home connection), `MIN_INTERVAL_S`, `COOLDOWN_BASE_S`
(120), `COOLDOWN_CAP_S` (3600), `CHALLENGE_TIMEOUT_S` (45), `MAX_QUEUE`, `ALLOWED_HOSTS`
(`archiveofourown.org`; nothing else is fetched), `BROWSER_OS` (`linux`), `HEADLESS`, and
`LISTEN_PORT` (8191). Give it memory to spare: a Firefox-based solver in a similar deployment was
OOM-killed at 768 MiB, so start at 1.5 GiB. Run one instance (the queue is per instance), and let
only Fanfold reach it.

### Plain requests

Without `[downloader.browser]`, FanFicFare fetches by itself over plain HTTP, logging in with
the `[ao3]` username and password on every download. Fine when Cloudflare lets your network
through; when it does not, use fanfold-browser.

## The web interface

| Page | What it is for |
|---|---|
| **Dashboard** | Site health, an add-a-link form, a strip of recent results (one colour per job, oldest to newest), what needs attention, what is running, and the latest results. |
| **Library** | Every book you have, as a shelf of covers, and the same books by **Series**, **Authors** or **Fandoms** (tabs). One search box for all of them, searching as you type: it forgives typos, suggests authors, series, tags and books, and shows what it understood as chips you can remove. A filter panel narrows by completion, rating, length, language and warnings (show only, or hide). Order by best match, update, title, author, length or kudos. |
| **Series** | Every part in order, the ones not in your library too, with a button to download each, or all of them. |
| **Book** | One work in full: its summary, every tag (each a link to the books that share it), statistics, chapters and series, where the file is, and buttons to open it on AO3, check it for updates or delete it. |
| **History** | Every job, filtered by state, with paging. Tick failed jobs and use **Retry selected**, or **Retry all failed**. A failed job that a later job for the same work fixed shows as **Resolved** and links to that job. |
| **Job** | The title, state, failure reason and a log split by attempt, with **Retry** or **Cancel**. |

The search box also takes filters typed out, the same ones the panel and the suggestions
write:

| Type | Finds |
|---|---|
| `lighthouse keeper` | both words anywhere (title, author, series, tags, summary), a typo or two forgiven |
| `"slow burn"` | the phrase |
| `author:quill`, `series:`, `fandom:`, `ship:`, `char:`, `tag:`, `warn:`, `lang:`, `title:`, `summary:` | words in that field only |
| `author:"quillandink"` | exactly that value (what picking a suggestion writes) |
| `rating:e,m` | Explicit or Mature (`g`, `t`, `m`, `e`, `nr`) |
| `words:>100k`, `words:10k..50k` | by length |
| `is:complete`, `is:wip`, `is:restricted` | by state |
| `site:wattpad`, `site:ao3,wattpad` | works with a page on that site (`-site:ao3`: found only elsewhere) |
| `-warn:mcd`, `-is:complete`, `-crossover` | leaves those out |

Pages update live as jobs change. Everything also works with JavaScript turned off, without
live refresh or suggestions. It is laid out for phones as well as desktops, follows your light or dark
setting, and never relies on colour alone.

<p>
<img src="docs/screenshots/desktop-dashboard.png" width="440" alt="Dashboard on a desktop">
<img src="docs/screenshots/desktop-library.png" width="440" alt="The library on a desktop">
<img src="docs/screenshots/desktop-search.png" width="440" alt="Searching, with suggestions">
<img src="docs/screenshots/desktop-series.png" width="440" alt="The library by series">
<img src="docs/screenshots/desktop-history.png" width="440" alt="History as a table">
<img src="docs/screenshots/desktop-job.png" width="440" alt="A job with its log">
</p>
<p>
<img src="docs/screenshots/mobile-dashboard.png" width="190" alt="Dashboard on a phone">
<img src="docs/screenshots/mobile-library.png" width="190" alt="The library on a phone">
<img src="docs/screenshots/mobile-book.png" width="190" alt="One book on a phone">
<img src="docs/screenshots/mobile-history.png" width="190" alt="History on a phone">
<img src="docs/screenshots/mobile-job.png" width="190" alt="A job on a phone">
<img src="docs/screenshots/mobile-outage.png" width="190" alt="While AO3 is having trouble">
<img src="docs/screenshots/mobile-dark.png" width="190" alt="Dark mode">
</p>

## The container image

Images are published to the GitHub Container Registry by the CI workflow, for `linux/amd64`:

```sh
docker pull ghcr.io/arlllk/fanfold:latest      # the latest main
docker pull ghcr.io/arlllk/fanfold:1.2.3       # a release (tags v1.2.3)
docker pull ghcr.io/arlllk/fanfold:sha-abc1234 # one exact commit
```

You can also build it yourself: `docker build -t fanfold .`

**Where it writes.** Everything else in the image can be read-only. The service writes in
exactly three places:

| Path | What | Mount |
|---|---|---|
| `/library` | the books (and a `.tmp` staging folder inside it) | a persistent volume or bind mount |
| `/tmp/fanfold` | per-download scratch space | empty and disposable (`tmpfs` / `emptyDir`) |
| `/run/fanfold` | the generated FanFicFare settings | empty, ideally memory-backed |

The commands in the Quick start run it that way (`--read-only --cap-drop ALL
--security-opt no-new-privileges`). A `tmpfs` is owned by root unless you say otherwise, so
give it the container user's ids (`uid=10001,gid=10001`, as above). The image is tested like
that in CI before it is published.

**Rootless and other users.** The image never needs root and runs as uid `10001`. It works
under rootless Docker and Podman as is. To run as another uid, pass `--user UID:10001`
(Kubernetes: `runAsUser`, with `fsGroup` or the group `10001`); the writable directories are
group-writable for that group. To build with different ids:
`docker build --build-arg APP_UID=1000 --build-arg APP_GID=1000 -t fanfold .`

**The configuration file** is mounted at `/etc/fanfold/config.toml`. Secrets come from
environment variables or files, never from the image.

## Running without Docker

You need Rust (1.99 or newer), Python 3 and a PostgreSQL database.

```sh
git clone https://github.com/arlllk/Fanfold.git && cd Fanfold
just venv                                   # a .venv with the pinned FanFicFare
cargo build --release                       # produces target/release/fanfold
cp config/config.example.toml config.toml   # edit it; set downloader.python to .venv/bin/python
./target/release/fanfold --config config.toml check-config
./target/release/fanfold --config config.toml run
```

Commands: `fanfold [--config PATH] [run | check-config | enqueue URL]`. With no command it
runs.

## Operating it

**Health and metrics** are on the ops port (default 9090), which has no authentication:
keep it internal.

| Endpoint | Use |
|---|---|
| `/healthz` | liveness (does not depend on the database) |
| `/readyz` | readiness (checks PostgreSQL) |
| `/metrics` | Prometheus metrics |

Useful metrics: `fanfold_jobs{state}` (queue depth), `fanfold_site_degraded{site}` (1 while
trouble on that site has paused its downloads), `fanfold_downloads_total{outcome}`,
`fanfold_download_failures_total{kind}`, `fanfold_last_success_timestamp_seconds` (alert when
it goes stale), and, with mail configured, `fanfold_mail_polls_total{result}` and
`fanfold_mail_last_success_timestamp_seconds`.

**Stopping and upgrading.** Stop it any time: a job interrupted mid-download is queued again
on the next start. Upgrading is "pull the new image and restart"; database changes are
applied automatically on start.

Upgrading from a version without series support starts the library afresh: each work is filed
under `series/` or `single/` at its next download. The old flat `Title [id].epub` files are
left untouched; delete them once the new ones are there.

**Backups.** The books are in the library folder. The queue, history and mail position are in
PostgreSQL (fanfold-browser's cookies are in its `/data` volume); the file names in the library are what your reader keys
on, so keep the two together.

**Security.** The interface has no login: run it behind something that authenticates. State-
changing requests are checked against cross-site forgery, and every page carries a strict
content security policy. The AO3 login is a credential: it is held in memory, written only to
the private FanFicFare settings file, and scrubbed from the job logs.

## Troubleshooting

| You see | Likely cause and fix |
|---|---|
| Jobs retry with `site_unavailable`, `525` or long timeouts | Cloudflare is slowing or refusing plain requests. Use [fanfold-browser](#getting-past-cloudflare). |
| Job fails with `auth_failed` ("Login Failed…") | The work needs a login and Fanfold has none that works: there is no `[ao3]`, or its username or password is wrong. |
| Job fails with `blocked` | Cloudflare refused the request. Use fanfold-browser; with it, check its log for the refusal and give its cool-down time. |
| `fanfold check-config` lists problems | Each line names the setting. A secret reference that points at a missing variable or file is reported by name. |
| Nothing happens after a notification email | Check `fanfold_mail_polls_total` and the logs. The JMAP server's advertised address must be reachable, and `allowed_senders` must match the sender. |
| "could not start `…/python`" | `downloader.python` points at a Python without FanFicFare. In the image it is `/opt/venv/bin/python`. |
| Permission errors writing the library | The user the container runs as cannot write `/library`. Make the folder writable for it (see [rootless](#the-container-image)). |
| The page stops live-updating | A proxy is buffering the `/events` stream, or a pooler is in transaction mode. Disable buffering for `/events` and use a session-level database connection. |

Jobs have a log (open the job's page) that shows each attempt and why it failed.

## Development

```sh
just ci            # format check, strict lint, all tests, integration tests
just test          # fast: no external services
just integration   # throwaway local PostgreSQL + the real Python worker + end to end
just demo          # the real web pages over sample data, at http://localhost:8099
just licenses      # the license notices the image ships (needs `cargo install cargo-about --features cli`)
```

The workspace is a set of small crates (`domain` and `app` hold the logic; `adapters/*` do the
I/O; `server` wires it together). `renovate.json` keeps the dependencies, the GitHub Actions,
the base images and the tool versions in the `Dockerfile` current. The workflow in
`.github/workflows/image.yml` builds, smoke-tests and publishes the image.

## License

Fanfold is licensed under any one of the [BSD Zero Clause License](LICENSE-0BSD) (0BSD), the
[MIT License](LICENSE-MIT) or the [Apache License 2.0](LICENSE-APACHE), at your option
(`0BSD OR MIT OR Apache-2.0`).

**In the container image.** The licenses live in `/usr/share/doc/fanfold/`:

| File | What |
|---|---|
| `LICENSE-0BSD`, `LICENSE-MIT`, `LICENSE-APACHE` | Fanfold's own license, in all three forms |
| `THIRD-PARTY-LICENSES-RUST.txt` | every Rust crate compiled into the binary, with its license text (generated by [cargo-about](https://github.com/EmbarkStudios/cargo-about)) |
| `THIRD-PARTY-LICENSES-PYTHON.txt` | every Python package in the image (FanFicFare and what it depends on), with the license texts they ship |

Both lists are generated while the image is built, from the exact versions in it, and the
build **fails** if a dependency has a license that is not on the allowlist (all permissive,
today). A copyleft dependency can only get in by being named on purpose in
`licenses/python_licenses.py`. Python itself and the Debian packages keep their own notices in
`/usr/local/lib/python3*/LICENSE.txt` and `/usr/share/doc/*/copyright`.

One thing to know: FanFicFare depends on [`html2text`](https://github.com/Alir3z4/html2text),
which is **GPL-3.0-or-later**. It runs inside FanFicFare's own process, never linked into
Fanfold, so Fanfold's license is unaffected. If you redistribute the image, that component
travels under the GPL: its license text and a source pointer are in the Python notice, and
because it is pure Python its installed files in `/opt/venv` are its source.
