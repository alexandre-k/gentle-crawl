//! Polite HTTP fetching and home-line connection protection.
//!
//! - [`line`]: limits new connections opened by background readers and pauses
//!   them when the internet line appears full or down.
//! - [`polite`]: per-host pacing, `robots.txt`, conditional GETs (`ETag` /
//!   `Last-Modified`), `429`/`503` retries with `Retry-After` or jittered
//!   exponential backoff, charset decoding, and response caching.
//! - [`store`]: pluggable [`Store`] trait with built-in [`MemoryStore`] and
//!   [`FileStore`] backends.

pub mod line;
pub mod polite;
pub mod store;

pub use line::{Count, Counted, Line, Turn, reader};
pub use polite::*;
pub use store::{BoxFuture, FileStore, MemoryStore, Store, StoreStats, StoredFetch};
