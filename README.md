# gentle-crawl

Polite HTTP fetching and home-line connection protection extracted from Agent News.

## Modules

- **`line`**: Guards shared internet lines (e.g. DS-Lite / CGNAT) against connection exhaustion. Background tasks run inside `line::reader(...)` are rate-limited to `per_sec` new connections per second and pause when 8 distinct hosts in a row are unreachable. Interactive requests are counted (via the `tower` connector layer `line::Count`) without waiting.
- **`polite`**: Routes GET requests through per-lane settings (`FetchSettings` / `Lane`): randomized per-host delays, per-lane concurrency limits, in-memory cache + conditional GETs (`ETag` / `Last-Modified`), `Retry-After` and jittered exponential backoff for `429`/`503`, `robots.txt` compliance (with configurable product token), charset decoding, and task-local request labeling via `why(...)` / `current_why()`.
- **`store`**: Pluggable persistence trait `Store` for settings and gzipped cached responses (`StoredFetch`). Built-in backends:
  - `MemoryStore`: in-memory storage.
  - `FileStore`: directory-backed storage (`settings.json` and `pages/<hash>.cache`).
  - Implement `Store` directly for PostgreSQL or any other database.

## Quick example

```rust
use std::sync::Arc;
use gentle_crawl::{ACCEPT_HTML, Kind, Line, MemoryStore, Polite};

let line = Arc::new(Line::new(1.0));
let polite = Polite::with_user_agent(line.clone(), "MyBot/0.1", "mybot");
polite.set_store(Arc::new(MemoryStore::new()));
let http = reqwest::Client::builder()
    .connector_layer(gentle_crawl::Count(line))
    .build()?;
let url = reqwest::Url::parse("https://example.com/article")?;
let page = polite.get(&http, url, 600 * 1024, ACCEPT_HTML, Kind::Page).await?;
```
