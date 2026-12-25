# gentle-crawl

[![crates.io](https://img.shields.io/crates/v/gentle-crawl.svg)](https://crates.io/crates/gentle-crawl)
[![docs.rs](https://img.shields.io/docsrs/gentle-crawl)](https://docs.rs/gentle-crawl)
[![CI](https://github.com/alexandre-k/gentle-crawl/actions/workflows/ci.yml/badge.svg)](https://github.com/alexandre-k/gentle-crawl/actions/workflows/ci.yml)
[![License](https://img.shields.io/crates/l/gentle-crawl.svg)](LICENSE)

**Read the web without getting blocked, being rude, or taking your own internet down.**

One `get` that waits its turn, follows `robots.txt`, never downloads the same thing twice and backs off when a site says "too many requests". You write the part that matters: what to do with the page.

Watch it work on your own computer, with no site to bother:

```console
$ cargo run --example demo
you ask    waited  the site was asked
/feed       1.9 s  200 /robots.txt, 200 /feed
/story      1.3 s  200 /story
/story      0.0 s  nothing
/feed       1.9 s  304 /feed
/private    0.0 s  nothing  (the site's robots.txt asks not to fetch this page)
/busy       4.3 s  429 /busy, 200 /busy
```

Six requests from you. The site saw a visitor who paused between pages, asked a second time only whether the feed had changed, left the private page alone, and came back when it was told to.

## Use it

```sh
cargo add gentle-crawl reqwest@0.12
cargo add tokio --features full
```

```rust,no_run
use gentle_crawl::{ACCEPT_HTML, FileStore, Kind, Line, Polite, client_builder, parse_page, public_url};
use std::sync::Arc;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let me = "MyBot/0.1 (+https://example.com/bot)"; // Say who you are.
    let line = Arc::new(Line::new(1.0));
    let polite = Polite::with_user_agent(line.clone(), me, "mybot");
    polite.set_store(Arc::new(FileStore::new("pages")?)); // Kept between runs.
    let http = client_builder(&line, me).build()?;

    let url = public_url("https://example.com/article")?; // Refuses private addresses.
    let answer = polite.get(&http, url, 600 * 1024, ACCEPT_HTML, Kind::Page).await?;
    let page = parse_page(&answer.url, &answer.body, 10_000);
    println!("{}\n\n{}", page.title, page.text);
    Ok(())
}
```

## What you get

- **Manners by default.** A random pause of 2 to 5 seconds between two requests to one site, 8 sites at once, and `robots.txt` with its `Crawl-delay`. Google News and Google Trends feeds have their own slower pace, and there `robots.txt` is a setting you turn on.
- **No download twice.** Pages come from your own copy, and feeds are asked with `ETag` and `Last-Modified`. An unchanged feed costs a `304`.
- **Patience.** On a `429` or `503` it waits for what `Retry-After` says, or a little longer each time. If you hold an older copy, you get that instead of an error.
- **A home line that stays up.** See below.
- **No surprises from a link.** `public_url` and `client_builder` refuse private and internal addresses, also when a public name leads to one, so a user's link can't reach your router.
- **From bytes to text.** Charsets, HTML to Markdown, a page's title, author and dates, and RSS and Atom feeds.
- **Your storage.** Memory, files, or a `Store` of your own for PostgreSQL or anything else.
- **Logs that say why.** Wrap work in `why("morning digest", …)` and each request is logged with its reason.

## Crawling from home

A program that reads 1,500 feeds can take a whole home offline. Many home lines share one IPv4 address with other customers (CGNAT, DS-Lite). Such a line may hold only about a thousand connections, and may keep each for minutes after it closes. Fill it, and nothing else in the house connects.

So background work here opens only as many new connections a second as you allow, counting everyone else's. When 8 sites in a row can't be reached, it stops and tries one a minute later. Requests that someone is waiting for go straight through.

```rust,no_run
use gentle_crawl::{ACCEPT_RSS, Kind, Polite, feed, reader};

async fn headlines(polite: &Polite, http: &reqwest::Client, url: reqwest::Url) -> Result<(), String> {
    // `reader` marks background work: it waits for its turn on the line.
    let answer = reader(polite.get(http, url, 1024 * 1024, ACCEPT_RSS, Kind::Feed)).await?;
    for item in feed::parse(&answer.body).items {
        println!("{}  {}", item.title, item.url);
    }
    Ok(())
}
```

## When to use something else

It reads known pages and feeds well. It doesn't discover links for you, run JavaScript or get past a site that says no. For those, look at a crawling framework or a browser.

## Who uses it

[Agent News](https://github.com/alexandre-k/agent-news) reads about 1,500 outlets around the world with it. Using it too? Open an issue, and it can be listed here.

Contributions are welcome. `cargo test` needs no network.

## License

[Apache-2.0](LICENSE)
