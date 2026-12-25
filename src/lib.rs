//! Polite HTTP fetching, SSRF-safe resolution, HTML/Markdown extraction, and
//! RSS/Atom feed parsing.
//!
//! - [`line`]: limits new connections opened by background readers and pauses
//!   them when the internet line appears full or down.
//! - [`polite`]: per-host pacing, `robots.txt`, conditional GETs (`ETag` /
//!   `Last-Modified`), `429`/`503` retries with `Retry-After` or jittered
//!   exponential backoff, charset decoding, and response caching.
//! - [`store`]: pluggable [`Store`] trait with built-in [`MemoryStore`] and
//!   [`FileStore`] backends.
//! - [`public`]: public IP/URL checks, SSRF-safe DNS resolver, and `reqwest`
//!   client builder wired to [`line`].
//! - [`html`]: entity decoding, HTML-to-text, HTML-to-Markdown, and page
//!   metadata extraction.
//! - [`feed`]: RSS 2.0 / 1.0 / Atom parsing, feed discovery, and URL
//!   normalisation.

pub mod feed;
pub mod html;
pub mod line;
pub mod polite;
pub mod public;
pub mod store;

pub use feed::{Feed, Item};
pub use html::{Page, PageMeta, decode_entities, domain, html_to_markdown, html_to_text, page_meta, parse_page};
pub use line::{Count, Counted, Line, Turn, reader};
pub use polite::*;
pub use public::{PublicResolver, client_builder, is_public, public_url};
pub use store::{BoxFuture, FileStore, MemoryStore, Store, StoreStats, StoredFetch};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeExamples;
