//! Polite fetching: every request goes through here, so a caller never asks
//! one host faster than configured.
//!
//! Each kind of source is a *lane* with its own settings (saved through a
//! pluggable [`Store`]): a random pause between two requests to one host, how
//! many hosts are asked at once, how long an answer is reused, conditional
//! requests (`ETag` and `Last-Modified`, so an unchanged feed costs a `304`),
//! what to do after "too many requests" (`Retry-After`, else a growing pause
//! with jitter), and `robots.txt`.
//!
//! Every request is logged with what it is for (see [`why`]).

use crate::line::{Line, Turn};
use crate::store::{Store, StoredFetch};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::future::Future;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Semaphore;

/// Accept headers: feeds first for Google's RSS, pages for article reads.
pub const ACCEPT_RSS: &str = "application/rss+xml, application/atom+xml, application/xml;q=0.9, */*;q=0.8";
pub const ACCEPT_HTML: &str = "text/html, application/xhtml+xml;q=0.9, */*;q=0.5";
pub const ACCEPT_ANY: &str = "application/rss+xml, application/atom+xml, application/xml, text/html, application/json;q=0.9, */*;q=0.8";

/// The lanes, in the order the admin page shows them.
pub const LANES: &[&str] = &["google-news", "google-trends", "sites", "other"];

/// Hosts of the "other" lane: trend sources and the dictionary's sources.
const OTHER_HOSTS: &[&str] = &[
    "hn.algolia.com",
    "www.reddit.com",
    "api.wikimedia.org",
    "mastodon.social",
    "public.api.bsky.app",
];

pub fn lane_for(host: &str) -> &'static str {
    match host {
        "news.google.com" => "google-news",
        "trends.google.com" => "google-trends",
        h if OTHER_HOSTS.contains(&h) || h.ends_with(".wikipedia.org") || h.ends_with(".wiktionary.org") => "other",
        _ => "sites",
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Lane {
    /// Off: requests in this lane are refused.
    pub on: bool,
    /// Seconds between two requests to one host: a random value in this range.
    pub min_delay: f64,
    pub max_delay: f64,
    /// How many different hosts of this lane are asked at the same time.
    pub at_once: u32,
    /// Minutes an answer is reused without asking again.
    pub keep_min: u32,
    /// Ask "changed since?" (ETag / Last-Modified) when an older answer is kept.
    pub conditional: bool,
    /// More tries after "too many requests" (429) or "unavailable" (503).
    pub retries: u32,
    /// First pause after a 429 with no Retry-After, in seconds; it doubles each
    /// time in a row, with ±20% jitter, up to `backoff_max`.
    pub backoff: u32,
    pub backoff_max: u32,
    /// Longest a request waits for a paused host, in seconds; longer fails at once.
    pub wait_max: u32,
    /// Follow the host's robots.txt (Disallow, Allow and Crawl-delay).
    pub robots: bool,
}

impl Default for Lane {
    fn default() -> Self {
        Lane {
            on: true,
            min_delay: 2.0,
            max_delay: 5.0,
            at_once: 4,
            keep_min: 10,
            conditional: true,
            retries: 1,
            backoff: 30,
            backoff_max: 600,
            wait_max: 120,
            robots: true,
        }
    }
}

fn default_lane(name: &str) -> Lane {
    match name {
        // One host: one request at a time, 3 to 8 seconds apart.
        "google-news" => Lane { min_delay: 3.0, max_delay: 8.0, at_once: 1, keep_min: 10, retries: 2, robots: false, ..Lane::default() },
        "google-trends" => Lane { min_delay: 3.0, max_delay: 8.0, at_once: 1, keep_min: 30, retries: 2, robots: false, ..Lane::default() },
        "other" => Lane { min_delay: 1.0, max_delay: 3.0, ..Lane::default() },
        // Newspapers: up to 8 sites at once (the index reads 8 outlets at a
        // time), each site 2 to 5 seconds apart.
        _ => Lane { at_once: 8, ..Lane::default() },
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FetchSettings {
    pub lanes: BTreeMap<String, Lane>,
    /// "each": a line per request; "summary": a line per lane every 10 minutes;
    /// "off": only failures.
    pub log: String,
    /// The edition's topic searches: how many topics go in one search (joined
    /// with OR). 1 asks once per topic.
    pub topics_per_search: u32,
    /// Memory for kept answers, in MB (a fast copy of the newest ones).
    pub cache_mb: u32,
    /// Days every answer is kept in the store; older ones are deleted.
    /// 0 keeps nothing there.
    pub store_days: u32,
    /// Days an article page is read from the stored copy instead of fetched
    /// again (feeds and listings follow each lane's `keep_min`).
    pub page_days: u32,
}

impl Default for FetchSettings {
    fn default() -> Self {
        FetchSettings {
            lanes: LANES.iter().map(|l| (l.to_string(), default_lane(l))).collect(),
            log: "each".into(),
            topics_per_search: 5,
            cache_mb: 64,
            store_days: 30,
            page_days: 30,
        }
    }
}

impl FetchSettings {
    /// Fill missing lanes, drop unknown ones, keep every number in a sane range.
    pub fn clean(mut self) -> Self {
        let mut lanes = BTreeMap::new();
        for l in LANES {
            let mut v = self.lanes.remove(*l).unwrap_or_else(|| default_lane(l));
            v.min_delay = if v.min_delay.is_finite() { v.min_delay.clamp(0.0, 600.0) } else { 0.0 };
            v.max_delay = if v.max_delay.is_finite() { v.max_delay.clamp(v.min_delay, 600.0) } else { v.min_delay };
            v.at_once = v.at_once.clamp(1, 32);
            v.keep_min = v.keep_min.min(1440);
            v.retries = v.retries.min(5);
            v.backoff = v.backoff.clamp(1, 3600);
            v.backoff_max = v.backoff_max.clamp(v.backoff, 86_400);
            v.wait_max = v.wait_max.min(3600);
            lanes.insert(l.to_string(), v);
        }
        self.lanes = lanes;
        if !matches!(self.log.as_str(), "each" | "summary" | "off") {
            self.log = "each".into();
        }
        self.topics_per_search = self.topics_per_search.clamp(1, 10);
        self.cache_mb = self.cache_mb.min(512);
        self.store_days = self.store_days.min(365);
        self.page_days = self.page_days.min(self.store_days);
        self
    }

    pub fn lane(&self, l: &str) -> Lane {
        self.lanes.get(l).cloned().unwrap_or_else(|| default_lane(l))
    }
}

// ── small helpers ──────────────────────────────────────────────────────────────

fn now_unix() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64
}

fn clip(s: &str, n: usize) -> String {
    s.trim().chars().take(n).collect()
}

/// An error with its causes: reqwest's own text ("error sending request for url")
/// hides whether the connection timed out, was refused or was reset.
pub fn error_chain(e: &dyn std::error::Error) -> String {
    let mut out = e.to_string();
    let mut src = e.source();
    while let Some(c) = src {
        let t = c.to_string();
        if !out.contains(&t) {
            out.push_str(": ");
            out.push_str(&t);
        }
        src = c.source();
    }
    out
}

// ── what each request is for ──────────────────────────────────────────────────

tokio::task_local! {
    static WHY: String;
}

/// Runs `f` with a label that every request made inside it logs, nested under
/// any label already set: "edition · topic economy".
pub async fn why<F: Future>(label: impl Into<String>, f: F) -> F::Output {
    let l = label.into();
    let full = WHY.try_with(|w| format!("{w} · {l}")).unwrap_or(l.clone());
    let span = tracing::info_span!("work", what = %l);
    WHY.scope(full, tracing::Instrument::instrument(f, span)).await
}

/// The current task-local label set by [`why`], or `"unlabelled"`.
pub fn current_why() -> String {
    WHY.try_with(|w| w.clone()).unwrap_or_else(|_| "unlabelled".into())
}

// ── robots.txt ─────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, Default)]
pub struct Robots {
    /// (allow, pattern)
    rules: Vec<(bool, String)>,
    pub crawl_delay: Option<f64>,
    /// The server failed to answer: assume everything is disallowed (RFC 9309).
    unreachable: bool,
}

impl Robots {
    /// The group for the default `"gentle-crawl"` token, else the `"*"` group.
    pub fn parse(text: &str) -> Robots {
        Self::parse_for(text, "gentle-crawl")
    }

    /// The group for `bot_token` (case-insensitive substring match), else the `"*"` group.
    pub fn parse_for(text: &str, bot_token: &str) -> Robots {
        struct Group {
            agents: Vec<String>,
            rules: Vec<(bool, String)>,
            delay: Option<f64>,
        }
        let mut groups: Vec<Group> = vec![];
        let mut last_was_agent = false;
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            let Some((k, v)) = line.split_once(':') else { continue };
            let (k, v) = (k.trim().to_ascii_lowercase(), v.trim());
            match k.as_str() {
                "user-agent" => {
                    if !last_was_agent || groups.is_empty() {
                        groups.push(Group { agents: vec![], rules: vec![], delay: None });
                    }
                    groups.last_mut().unwrap().agents.push(v.to_ascii_lowercase());
                    last_was_agent = true;
                }
                "allow" | "disallow" => {
                    last_was_agent = false;
                    if let Some(g) = groups.last_mut()
                        && !v.is_empty()
                    {
                        g.rules.push((k == "allow", v.to_string()));
                    }
                }
                "crawl-delay" => {
                    last_was_agent = false;
                    if let Some(g) = groups.last_mut() {
                        g.delay = v.parse::<f64>().ok().filter(|d| d.is_finite() && *d >= 0.0);
                    }
                }
                _ => last_was_agent = false,
            }
        }
        let tok = bot_token.to_ascii_lowercase();
        let ours = (!tok.is_empty())
            .then(|| groups.iter().position(|g| g.agents.iter().any(|a| a != "*" && !a.is_empty() && tok.contains(a.as_str()))))
            .flatten();
        let star = groups.iter().position(|g| g.agents.iter().any(|a| a == "*"));
        match ours.or(star) {
            Some(i) => Robots { rules: groups[i].rules.clone(), crawl_delay: groups[i].delay, unreachable: false },
            None => Robots::default(),
        }
    }

    fn unreachable() -> Robots {
        Robots { unreachable: true, ..Robots::default() }
    }

    /// Longest matching rule wins; Allow wins a tie; no rule means allowed.
    pub fn allows(&self, path: &str) -> bool {
        if self.unreachable {
            return path == "/robots.txt";
        }
        let mut best: Option<(usize, bool)> = None;
        for (allow, pat) in &self.rules {
            if pattern_matches(pat, path) {
                let len = pat.len();
                if best.is_none_or(|(l, a)| len > l || (len == l && *allow && !a)) {
                    best = Some((len, *allow));
                }
            }
        }
        best.is_none_or(|(_, a)| a)
    }
}

/// robots.txt patterns: a path prefix where `*` matches anything and a final `$`
/// anchors the end.
fn pattern_matches(pat: &str, path: &str) -> bool {
    let (pat, anchored) = match pat.strip_suffix('$') {
        Some(p) => (p, true),
        None => (pat, false),
    };
    let parts: Vec<&str> = pat.split('*').collect();
    let mut pos = 0usize;
    for (i, part) in parts.iter().enumerate() {
        if i == 0 {
            if !path.starts_with(part) {
                return false;
            }
            pos = part.len();
            continue;
        }
        if i == parts.len() - 1 && anchored {
            return path.len() >= pos + part.len() && path.ends_with(part);
        }
        match path[pos..].find(part) {
            Some(at) => pos += at + part.len(),
            None => return false,
        }
    }
    !anchored || pos == path.len()
}

// ── state ──────────────────────────────────────────────────────────────────────

#[derive(Default)]
struct Host {
    /// When the next request to this host may go.
    next: Option<Instant>,
    /// After a 429: nothing goes before this.
    paused_until: Option<Instant>,
    strikes: u32,
}

#[derive(Clone)]
struct Kept {
    /// Unix seconds: when this body was fetched (a 200).
    fetched: i64,
    /// Unix seconds: when the site last confirmed it (a 200 or a 304).
    checked: i64,
    url: String,
    body: Arc<String>,
    content_type: String,
    etag: Option<String>,
    modified: Option<String>,
}

impl Kept {
    fn answer(&self) -> Fetched {
        Fetched { url: self.url.clone(), body: self.body.clone(), content_type: self.content_type.clone() }
    }
}

/// What is asked for: a feed or listing (it changes, so it is asked again once
/// `keep_min` has passed) or an article page (read from the stored copy for
/// `page_days`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Feed,
    Page,
}

#[derive(Default)]
struct LaneStats {
    times: VecDeque<Instant>,
    requests: u64,
    reused: u64,
    not_modified: u64,
    limited: u64,
    errors: u64,
    robots: u64,
    /// Answers served from a stored copy because the site was limiting us or failing.
    stale: u64,
    last: Option<(Instant, String)>,
    /// Since the last summary line.
    window: [u64; 5],
}

#[derive(Debug)]
pub struct Fetched {
    pub url: String,
    pub body: Arc<String>,
    pub content_type: String,
}

pub struct Polite {
    /// The connection to the internet, which the feed reader must not fill.
    pub line: Arc<Line>,
    settings: RwLock<FetchSettings>,
    gates: Mutex<HashMap<String, (u32, Arc<Semaphore>)>>,
    hosts: Mutex<HashMap<String, Host>>,
    kept: Mutex<(HashMap<String, Kept>, usize)>,
    robots: tokio::sync::Mutex<HashMap<String, (Instant, Robots)>>,
    stats: Mutex<HashMap<String, LaneStats>>,
    last_summary: Mutex<Instant>,
    user_agent: String,
    bot_token: String,
    store: std::sync::OnceLock<Arc<dyn Store>>,
}

fn random_unit() -> f64 {
    let mut b = [0u8; 4];
    getrandom::getrandom(&mut b).unwrap_or(());
    u32::from_le_bytes(b) as f64 / u32::MAX as f64
}

/// A page's bytes as text. Some sites compress their answer although this client
/// never asks for it (no Accept-Encoding): gzip and deflate are opened here; other
/// encodings and binary answers (a NUL byte) are refused, as they are not pages.
/// The text is decoded in the page's own charset (see `decode`).
fn body_text(raw: &[u8], encoding: &str, content_type: &str, cap: usize) -> Result<String, String> {
    use std::io::Read;
    let gz = raw.starts_with(&[0x1f, 0x8b]);
    let bytes: std::borrow::Cow<[u8]> = if gz || encoding.contains("gzip") {
        let mut out = Vec::new();
        flate2::read::MultiGzDecoder::new(raw).take(cap as u64).read_to_end(&mut out).map_err(|e| format!("a gzipped answer that could not be opened ({e})"))?;
        out.into()
    } else if encoding.contains("deflate") {
        let mut out = Vec::new();
        flate2::read::ZlibDecoder::new(raw).take(cap as u64).read_to_end(&mut out).map_err(|e| format!("a deflated answer that could not be opened ({e})"))?;
        out.into()
    } else if !encoding.is_empty() && encoding != "identity" {
        return Err(format!("an answer compressed as {encoding}, which this client cannot open"));
    } else {
        raw.into()
    };
    if bytes.contains(&0) {
        return Err("a binary answer, not a page".into());
    }
    Ok(decode(&bytes, content_type))
}

/// Bytes as text in their charset: the Content-Type header's, else a byte-order
/// mark, else the page's own `<meta charset>`; with none, UTF-8 when the bytes are
/// valid UTF-8 and Windows-1252 (the web's Latin-1) when they are not, so a French
/// page served without a charset keeps its accents.
pub fn decode(bytes: &[u8], content_type: &str) -> String {
    use encoding_rs::{Encoding, UTF_8, WINDOWS_1252};
    let label = |s: &str| -> Option<&'static Encoding> {
        let i = s.to_ascii_lowercase().find("charset=")?;
        let v = s[i + 8..].trim_start_matches(['"', '\'', ' ']);
        let end = v.find(|c: char| !(c.is_ascii_alphanumeric() || "-_.:".contains(c))).unwrap_or(v.len());
        Encoding::for_label(&v.as_bytes()[..end])
    };
    let declared = label(content_type)
        .or_else(|| Encoding::for_bom(bytes).map(|(e, _)| e))
        .or_else(|| {
            // <meta charset="…"> or <meta http-equiv="Content-Type" content="…; charset=…">, near the top.
            let head = String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]).to_ascii_lowercase();
            let at = head.find("<meta charset=").map(|i| i + 6).or_else(|| head.find("charset=").filter(|i| head[..*i].contains("<meta")))?;
            label(&head[at..])
        });
    // A page that claims UTF-8 but is not: read it as Latin-1 rather than lose its letters.
    let enc = match declared {
        Some(e) if e == UTF_8 && std::str::from_utf8(bytes).is_err() => WINDOWS_1252,
        Some(e) => e,
        None if std::str::from_utf8(bytes).is_ok() => UTF_8,
        None => WINDOWS_1252,
    };
    // UTF-16 labels in a <meta> mean the bytes were already read as ASCII: decode() handles both.
    enc.decode_with_bom_removal(bytes).0.into_owned()
}

fn shown(url: &reqwest::Url) -> String {
    let mut s = format!("{}{}", url.host_str().unwrap_or(""), url.path());
    if let Some(q) = url.query() {
        s.push('?');
        s.push_str(q);
    }
    clip(&s, 140)
}

/// "3 min", "5 h", "2 days": how long ago a Unix time was.
fn ago(t: i64) -> String {
    let s = (now_unix() - t).max(0);
    match s {
        0..=89 => format!("{s} s"),
        90..=5_399 => format!("{} min", s / 60),
        5_400..=172_799 => format!("{} h", s / 3_600),
        _ => format!("{} days", s / 86_400),
    }
}

fn secs(d: Duration) -> String {
    let s = d.as_secs_f64();
    if s >= 90.0 { format!("{:.0} min", s / 60.0) } else { format!("{s:.1} s") }
}

/// Retry-After: seconds, or an HTTP date.
fn retry_after(v: &str) -> Option<Duration> {
    let v = v.trim();
    if let Ok(s) = v.parse::<u64>() {
        return Some(Duration::from_secs(s));
    }
    let at = http_date(v)?;
    let now = now_unix();
    Some(Duration::from_secs((at - now).max(0) as u64))
}

/// "Wed, 21 Oct 2015 07:28:00 GMT" → Unix seconds.
fn http_date(v: &str) -> Option<i64> {
    let parts: Vec<&str> = v.split_whitespace().collect();
    if parts.len() != 6 {
        return None;
    }
    let day: i64 = parts[1].parse().ok()?;
    let month = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"]
        .iter()
        .position(|m| parts[2].to_ascii_lowercase().starts_with(m))? as i64
        + 1;
    let year: i64 = parts[3].parse().ok()?;
    let hms: Vec<i64> = parts[4].split(':').filter_map(|x| x.parse().ok()).collect();
    if hms.len() != 3 {
        return None;
    }
    // Days from the civil date (Howard Hinnant's algorithm).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hms[0] * 3600 + hms[1] * 60 + hms[2])
}

impl Polite {
    pub fn new(line: Arc<Line>) -> Self {
        Self::with_user_agent(line, concat!("gentle-crawl/", env!("CARGO_PKG_VERSION")), "gentle-crawl")
    }

    pub fn with_user_agent(line: Arc<Line>, user_agent: impl Into<String>, bot_token: impl Into<String>) -> Self {
        Polite {
            line,
            settings: RwLock::new(FetchSettings::default()),
            gates: Mutex::default(),
            hosts: Mutex::default(),
            kept: Mutex::default(),
            robots: tokio::sync::Mutex::default(),
            stats: Mutex::default(),
            last_summary: Mutex::new(Instant::now()),
            user_agent: user_agent.into(),
            bot_token: bot_token.into(),
            store: std::sync::OnceLock::new(),
        }
    }

    /// Keep settings and answers in a pluggable [`Store`].
    pub fn set_store(&self, store: Arc<dyn Store>) {
        let _ = self.store.set(store);
    }

    /// The configured [`Store`], if any.
    pub fn store(&self) -> Option<&Arc<dyn Store>> {
        self.store.get()
    }

    pub fn user_agent(&self) -> &str {
        &self.user_agent
    }

    pub fn settings(&self) -> FetchSettings {
        self.settings.read().map(|s| s.clone()).unwrap_or_default()
    }

    pub fn set_settings(&self, s: FetchSettings) {
        if let Ok(mut w) = self.settings.write() {
            *w = s;
        }
    }

    /// Reload saved settings from the attached [`Store`], falling back to defaults.
    pub async fn reload_settings(&self) {
        let Some(st) = self.store.get() else { return };
        let saved = st.settings().await.ok().flatten();
        let s = saved.unwrap_or_default().clean();
        if s != self.settings() {
            tracing::info!("fetch: settings {}", Self::describe(&s));
            self.set_settings(s);
        }
    }

    /// One line: "google-news 3–8 s, 1 at once, kept 10 min, robots off; …".
    pub fn describe(s: &FetchSettings) -> String {
        let lanes: Vec<String> = s
            .lanes
            .iter()
            .map(|(n, l)| {
                if !l.on {
                    return format!("{n} off");
                }
                format!(
                    "{n} {}–{} s, {} at once, kept {} min, robots {}",
                    l.min_delay,
                    l.max_delay,
                    l.at_once,
                    l.keep_min,
                    if l.robots { "on" } else { "off" }
                )
            })
            .collect();
        format!("{}; log {}; {} topics per search", lanes.join("; "), s.log, s.topics_per_search)
    }

    fn gate(&self, lane: &str, n: u32) -> Arc<Semaphore> {
        let mut g = self.gates.lock().unwrap();
        match g.get(lane) {
            Some((m, s)) if *m == n => s.clone(),
            _ => {
                let s = Arc::new(Semaphore::new(n as usize));
                g.insert(lane.to_string(), (n, s.clone()));
                s
            }
        }
    }

    fn count(&self, lane: &str, f: impl FnOnce(&mut LaneStats)) {
        if let Ok(mut m) = self.stats.lock() {
            f(m.entry(lane.to_string()).or_default());
        }
    }

    fn log(&self, lane: &str, failure: bool, line: impl FnOnce() -> String) {
        let mode = self.settings().log;
        if failure {
            tracing::error!(target: "fetch", lane, why = %current_why(), "fetch {lane}: {}", line());
        } else if mode == "each" {
            tracing::info!(target: "fetch", lane, why = %current_why(), "fetch {lane}: {}", line());
        }
    }

    /// Reserve the next slot for `host`, then wait for it. Fails at once when the
    /// host is paused for longer than `wait_max`.
    async fn wait_turn(&self, lane: &str, host: &str, l: &Lane, crawl_delay: Option<f64>) -> Result<Duration, String> {
        let now = Instant::now();
        let (start, gap) = {
            let mut hs = self.hosts.lock().unwrap();
            let h = hs.entry(host.to_string()).or_default();
            if let Some(p) = h.paused_until
                && p > now
                && p - now > Duration::from_secs(l.wait_max as u64)
            {
                return Err(format!("{host} asked us to slow down; paused {} more", secs(p - now)));
            }
            let start = [Some(now), h.next, h.paused_until].into_iter().flatten().max().unwrap_or(now);
            let mut gap = l.min_delay + (l.max_delay - l.min_delay) * random_unit();
            if let Some(cd) = crawl_delay {
                gap = gap.max(cd.min(600.0));
            }
            let gap = Duration::from_secs_f64(gap);
            h.next = Some(start + gap);
            (start, gap)
        };
        if start > now {
            let _ = lane;
            tokio::time::sleep(start - now).await;
        }
        Ok(gap)
    }

    async fn robots_for(&self, http: &reqwest::Client, lane: &str, l: &Lane, url: &reqwest::Url) -> Result<Robots, String> {
        let origin = format!("{}://{}", url.scheme(), url.host_str().unwrap_or(""));
        let origin = match url.port() {
            Some(p) => format!("{origin}:{p}"),
            None => origin,
        };
        {
            let m = self.robots.lock().await;
            if let Some((at, r)) = m.get(&origin) {
                let keep = if r.unreachable { 600 } else { 86_400 };
                if at.elapsed() < Duration::from_secs(keep) {
                    return Ok(r.clone());
                }
            }
        }
        let host = url.host_str().unwrap_or("").to_string();
        let turn = self.line.turn().await?;
        let mut lost = false;
        let r = match self.wait_turn(lane, &host, l, None).await {
            Err(_) => Robots::unreachable(),
            Ok(_) => {
                let started = Instant::now();
                let req = http
                    .get(format!("{origin}/robots.txt"))
                    .header(reqwest::header::USER_AGENT, &self.user_agent)
                    .header(reqwest::header::ACCEPT, "text/plain, */*;q=0.5");
                let (resp, unreached) = self.line.send(&host, req, turn).await;
                lost = unreached;
                let (r, status) = match resp {
                    Ok(resp) if resp.status().is_success() => {
                        let st = resp.status().as_u16();
                        let text = resp.text().await.unwrap_or_default();
                        (Robots::parse_for(&text.chars().take(500_000).collect::<String>(), &self.bot_token), st.to_string())
                    }
                    // 4xx: no robots.txt, everything allowed.
                    Ok(resp) if resp.status().is_client_error() => (Robots::default(), resp.status().as_u16().to_string()),
                    Ok(resp) => (Robots::unreachable(), resp.status().as_u16().to_string()),
                    Err(e) => (Robots::unreachable(), error_chain(&e)),
                };
                self.log(lane, r.unreachable, || {
                    format!(
                        "GET {host}/robots.txt for {} → {status}, {} rules{}{} ({})",
                        current_why(),
                        r.rules.len(),
                        r.crawl_delay.map(|d| format!(", crawl delay {d} s")).unwrap_or_default(),
                        if r.unreachable { ", unreachable: nothing fetched from this host for 10 min" } else { "" },
                        secs(started.elapsed())
                    )
                });
                r
            }
        };
        let mut m = self.robots.lock().await;
        if lost && self.line.refusing() {
            // The line's fault, not the sites': ask them again once it is back.
            m.retain(|_, (_, r)| !r.unreachable);
        } else {
            m.insert(origin, (Instant::now(), r.clone()));
        }
        Ok(r)
    }

    /// A kept answer: from memory, else from the store (then remembered).
    async fn lookup(&self, key: &str, s: &FetchSettings) -> Option<Kept> {
        if let Ok(k) = self.kept.lock()
            && let Some(e) = k.0.get(key)
        {
            return Some(e.clone());
        }
        if s.store_days == 0 {
            return None;
        }
        let st = self.store.get()?;
        let row = st.get(key).await.ok()??;
        if now_unix() - row.fetched >= s.store_days as i64 * 86_400 {
            return None;
        }
        let mut text = String::new();
        std::io::Read::read_to_string(&mut flate2::read::GzDecoder::new(&row.body[..]), &mut text).ok()?;
        // A copy kept before compressed or binary answers were refused, or before
        // charsets were read (a Latin-1 page shown as "d\u{FFFD}une"): fetch it again.
        if text.contains('\0') || text.contains('\u{FFFD}') {
            return None;
        }
        let e = Kept {
            fetched: row.fetched,
            checked: row.fetched,
            url: row.final_url,
            body: Arc::new(text),
            content_type: row.content_type,
            etag: row.etag,
            modified: row.modified,
        };
        self.remember(s, key.to_string(), e.clone());
        Some(e)
    }

    /// When asking fails (paused, limited, down), the stored copy still answers.
    fn fallback(&self, lane: &str, why: &str, url: &reqwest::Url, stale: &Option<Kept>, err: String) -> Result<Fetched, String> {
        match stale {
            Some(e) => {
                self.count(lane, |st| st.stale += 1);
                self.log(lane, true, || format!("{} for {why}: {err}; read the copy fetched {} ago instead", shown(url), ago(e.fetched)));
                Ok(e.answer())
            }
            None => Err(err),
        }
    }

    /// GET `url` politely; at most `cap` bytes of body. `accept` is the Accept
    /// header. A kept answer is read instead of asking the site again: a feed
    /// for its lane's `keep_min`, an article page for `page_days`.
    pub async fn get(&self, http: &reqwest::Client, url: reqwest::Url, cap: usize, accept: &str, kind: Kind) -> Result<Fetched, String> {
        let host = url.host_str().unwrap_or("").to_string();
        let lane = lane_for(&host);
        let s = self.settings();
        let l = s.lane(lane);
        let why = current_why();
        let key = url.to_string();
        let now = now_unix();
        let prev = self.lookup(&key, &s).await;
        let mut cond: Option<(Option<String>, Option<String>)> = None;
        let mut stale: Option<Kept> = None;
        if let Some(e) = &prev {
            let fresh = now - e.checked < l.keep_min as i64 * 60 || (kind == Kind::Page && now - e.fetched < s.page_days as i64 * 86_400);
            if fresh {
                self.count(lane, |st| {
                    st.reused += 1;
                    st.window[1] += 1;
                });
                self.log(lane, false, || format!("read the copy fetched {} ago for {why}: {}", ago(e.fetched), shown(&url)));
                return Ok(e.answer());
            }
            if l.conditional && (e.etag.is_some() || e.modified.is_some()) {
                cond = Some((e.etag.clone(), e.modified.clone()));
            }
            if now - e.fetched < s.store_days.max(1) as i64 * 86_400 {
                stale = Some(e.clone());
            }
        }
        if !l.on {
            return self.fallback(lane, &why, &url, &stale, format!("{lane} is switched off on the admin page"));
        }
        let mut crawl_delay = None;
        if l.robots {
            let r = self.robots_for(http, lane, &l, &url).await?;
            let path = match url.query() {
                Some(q) => format!("{}?{q}", url.path()),
                None => url.path().to_string(),
            };
            if !r.allows(&path) {
                if r.unreachable {
                    return self.fallback(lane, &why, &url, &stale, format!("{host} did not answer for its robots.txt, so nothing is fetched from it for now"));
                }
                self.count(lane, |st| st.robots += 1);
                self.log(lane, false, || format!("skipped {} for {why}: robots.txt asks not to", shown(&url)));
                return Err(format!("{host}'s robots.txt asks not to fetch this page"));
            }
            crawl_delay = r.crawl_delay;
        }
        // Before the gate, so a waiting feed reader holds no place others could use.
        let mut turn = self.line.turn().await?;
        let gate = self.gate(lane, l.at_once);
        let _permit = gate.acquire().await.map_err(|e| e.to_string())?;
        let lang = url.query_pairs().find(|(k, _)| k == "hl").map(|(_, v)| v.into_owned());
        let mut attempt = 0u32;
        loop {
            let gap = match self.wait_turn(lane, &host, &l, crawl_delay).await {
                Ok(g) => g,
                Err(e) => return self.fallback(lane, &why, &url, &stale, e),
            };
            let started = Instant::now();
            let mut req = http.get(url.clone()).header(reqwest::header::USER_AGENT, &self.user_agent).header(reqwest::header::ACCEPT, accept);
            if let Some(hl) = &lang {
                req = req.header(reqwest::header::ACCEPT_LANGUAGE, format!("{hl}, *;q=0.5"));
            }
            if let Some((etag, modified)) = &cond {
                if let Some(e) = etag {
                    req = req.header(reqwest::header::IF_NONE_MATCH, e);
                }
                if let Some(m) = modified {
                    req = req.header(reqwest::header::IF_MODIFIED_SINCE, m);
                }
            }
            self.count(lane, |st| {
                st.requests += 1;
                st.window[0] += 1;
                st.times.push_back(Instant::now());
                while st.times.front().is_some_and(|t| t.elapsed() > Duration::from_secs(3600)) {
                    st.times.pop_front();
                }
            });
            let in_10 = self.stats.lock().ok().and_then(|m| m.get(lane).map(|st| st.times.iter().filter(|t| t.elapsed() < Duration::from_secs(600)).count())).unwrap_or(0);
            let r = match self.line.send(&host, req, std::mem::replace(&mut turn, Turn::Free)).await.0 {
                Ok(r) => r,
                Err(e) => {
                    let e = error_chain(&e);
                    self.count(lane, |st| {
                        st.errors += 1;
                        st.window[4] += 1;
                        st.last = Some((Instant::now(), e.clone()));
                    });
                    self.log(lane, true, || format!("GET {} for {why} → failed: {e} ({})", shown(&url), secs(started.elapsed())));
                    return self.fallback(lane, &why, &url, &stale, e);
                }
            };
            let st = r.status();
            let code = st.as_u16();
            if code == 429 || code == 503 {
                let given = r.headers().get(reqwest::header::RETRY_AFTER).and_then(|v| v.to_str().ok()).and_then(retry_after);
                let strikes = {
                    let mut hs = self.hosts.lock().unwrap();
                    let h = hs.entry(host.clone()).or_default();
                    h.strikes += 1;
                    h.strikes
                };
                let wait = given.unwrap_or_else(|| {
                    let base = (l.backoff as f64) * 2f64.powi(strikes.saturating_sub(1).min(16) as i32);
                    let jittered = base * (0.8 + 0.4 * random_unit());
                    Duration::from_secs_f64(jittered.min(l.backoff_max as f64))
                });
                {
                    let mut hs = self.hosts.lock().unwrap();
                    let h = hs.entry(host.clone()).or_default();
                    h.paused_until = Some(Instant::now() + wait);
                }
                self.count(lane, |st| {
                    st.limited += 1;
                    st.window[3] += 1;
                    st.last = Some((Instant::now(), format!("HTTP {code}")));
                });
                // With a stored copy at hand, read it rather than wait.
                let retry = stale.is_none() && attempt < l.retries && wait <= Duration::from_secs(l.wait_max as u64);
                let how = if given.is_some() { "as its Retry-After asks" } else { "growing pause with jitter" };
                self.log(lane, true, || {
                    format!(
                        "GET {} for {why} → {code} ({in_10} in the last 10 min): {host} paused {} ({how}, {strikes} in a row){}",
                        shown(&url),
                        secs(wait),
                        if retry { format!(", then try {} of {}", attempt + 1, l.retries) } else { String::new() }
                    )
                });
                if retry {
                    attempt += 1;
                    continue;
                }
                return self.fallback(lane, &why, &url, &stale, format!("HTTP {code}: {host} asked to slow down; paused {}", secs(wait)));
            }
            // Any answer but a limit ends a run of strikes.
            if let Ok(mut hs) = self.hosts.lock()
                && let Some(h) = hs.get_mut(&host)
            {
                h.strikes = 0;
            }
            if code == 304
                && let Some(mut e) = prev.clone()
            {
                e.checked = now_unix();
                self.remember(&s, key, e.clone());
                self.count(lane, |st| {
                    st.not_modified += 1;
                    st.window[2] += 1;
                });
                self.log(lane, false, || {
                    format!(
                        "GET {} for {why} → 304 not modified, read the copy fetched {} ago ({}; next request to {host} in {}; {in_10} in the last 10 min)",
                        shown(&url),
                        ago(e.fetched),
                        secs(started.elapsed()),
                        secs(gap)
                    )
                });
                return Ok(e.answer());
            }
            if !st.is_success() {
                self.count(lane, |s| {
                    s.errors += 1;
                    s.window[4] += 1;
                    s.last = Some((Instant::now(), format!("HTTP {code}")));
                });
                self.log(lane, true, || format!("GET {} for {why} → {code} ({})", shown(&url), secs(started.elapsed())));
                // A server error is passing; a 404 or 410 means the page is gone.
                return if st.is_server_error() { self.fallback(lane, &why, &url, &stale, format!("HTTP {code}")) } else { Err(format!("HTTP {code}")) };
            }
            let fin = r.url().to_string();
            let content_type = r.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
            let encoding = r.headers().get(reqwest::header::CONTENT_ENCODING).and_then(|v| v.to_str().ok()).unwrap_or("").to_ascii_lowercase();
            let etag = r.headers().get(reqwest::header::ETAG).and_then(|v| v.to_str().ok()).map(String::from);
            let modified = r.headers().get(reqwest::header::LAST_MODIFIED).and_then(|v| v.to_str().ok()).map(String::from);
            let mut body = Vec::with_capacity(64 * 1024);
            let mut stream = r.bytes_stream();
            use futures_util::StreamExt;
            while let Some(chunk) = stream.next().await {
                match chunk {
                    Ok(c) => body.extend_from_slice(&c),
                    Err(e) => return self.fallback(lane, &why, &url, &stale, e.to_string()),
                }
                if body.len() > cap {
                    break;
                }
            }
            let body = match body_text(&body, &encoding, &content_type, cap) {
                Ok(t) => Arc::new(t),
                Err(why_not) => {
                    self.count(lane, |s| {
                        s.errors += 1;
                        s.window[4] += 1;
                        s.last = Some((Instant::now(), why_not.clone()));
                    });
                    self.log(lane, true, || format!("GET {} for {why} → {code}, but {why_not} ({})", shown(&url), secs(started.elapsed())));
                    return Err(why_not);
                }
            };
            self.log(lane, false, || {
                format!(
                    "GET {} for {why} → {code}, {} KB ({}; next request to {host} in {}; {in_10} in the last 10 min)",
                    shown(&url),
                    body.len() / 1024,
                    secs(started.elapsed()),
                    secs(gap)
                )
            });
            let now = now_unix();
            let e = Kept { fetched: now, checked: now, url: fin, body, content_type, etag, modified };
            self.remember(&s, key.clone(), e.clone());
            self.persist(&s, key, &e);
            return Ok(e.answer());
        }
    }

    /// The fast copy in memory, within `cache_mb`; the oldest go first.
    fn remember(&self, s: &FetchSettings, key: String, e: Kept) {
        let budget = s.cache_mb as usize * 1024 * 1024;
        let Ok(mut k) = self.kept.lock() else { return };
        let (map, total) = &mut *k;
        if let Some(old) = map.remove(&key) {
            *total -= old.body.len();
        }
        if e.body.len() > budget {
            return;
        }
        *total += e.body.len();
        map.insert(key, e);
        while *total > budget {
            let Some(oldest) = map.iter().min_by_key(|(_, v)| v.checked).map(|(k, _)| k.clone()) else { break };
            if let Some(old) = map.remove(&oldest) {
                *total -= old.body.len();
            }
        }
    }

    /// The lasting copy in the store, gzipped, written in the background.
    fn persist(&self, s: &FetchSettings, key: String, e: &Kept) {
        if s.store_days == 0 {
            return;
        }
        let Some(st) = self.store.get().cloned() else { return };
        let e = e.clone();
        tokio::spawn(async move {
            let size = e.body.len();
            let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            if std::io::Write::write_all(&mut gz, e.body.as_bytes()).is_err() {
                return;
            }
            let Ok(body) = gz.finish() else { return };
            let row = StoredFetch { final_url: e.url, content_type: e.content_type, etag: e.etag, modified: e.modified, body, fetched: e.fetched };
            if let Err(err) = st.put(&key, &row, size).await {
                tracing::warn!("fetch cache: could not keep {key}: {err}");
            }
        });
    }

    /// Delete what was fetched more than `store_days` ago (run every hour).
    pub async fn prune(&self) {
        let s = self.settings();
        let before = now_unix() - s.store_days as i64 * 86_400;
        if let Ok(mut k) = self.kept.lock() {
            let (map, total) = &mut *k;
            map.retain(|_, v| {
                let keep = v.fetched >= before;
                if !keep {
                    *total -= v.body.len();
                }
                keep
            });
        }
        let Some(st) = self.store.get() else { return };
        match st.prune(before).await {
            Ok(0) => {}
            Ok(n) => tracing::info!("fetch cache: deleted {n} answers fetched more than {} days ago", s.store_days),
            Err(e) => tracing::error!("fetch cache: {e}"),
        }
    }

    /// For the admin page: per lane, requests in the last 10 and 60 minutes and
    /// since start, how many were reused, unchanged (304), limited (429/503) or
    /// failed, blocked by robots.txt, and which hosts are paused.
    pub fn stats(&self) -> serde_json::Value {
        let now = Instant::now();
        let paused: Vec<serde_json::Value> = self
            .hosts
            .lock()
            .map(|hs| {
                hs.iter()
                    .filter_map(|(h, s)| {
                        let p = s.paused_until.filter(|p| *p > now)?;
                        Some(serde_json::json!({"host": h, "lane": lane_for(h), "secs": (p - now).as_secs(), "strikes": s.strikes}))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let lanes: serde_json::Map<String, serde_json::Value> = self
            .stats
            .lock()
            .map(|m| {
                m.iter()
                    .map(|(l, st)| {
                        (
                            l.clone(),
                            serde_json::json!({
                                "last10": st.times.iter().filter(|t| t.elapsed() < Duration::from_secs(600)).count(),
                                "last60": st.times.len(),
                                "requests": st.requests,
                                "reused": st.reused,
                                "notModified": st.not_modified,
                                "limited": st.limited,
                                "errors": st.errors,
                                "robots": st.robots,
                                "stale": st.stale,
                                "lastError": st.last.as_ref().map(|(at, e)| serde_json::json!({"error": e, "secsAgo": at.elapsed().as_secs()})),
                            }),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let kept = self.kept.lock().map(|k| serde_json::json!({"answers": k.0.len(), "kb": k.1 / 1024})).unwrap_or_default();
        serde_json::json!({"lanes": lanes, "paused": paused, "kept": kept})
    }

    /// Called every minute: with log "each" or "summary", one line per busy lane
    /// every 10 minutes.
    pub fn summary_tick(&self) {
        let mode = self.settings().log;
        {
            let mut last = self.last_summary.lock().unwrap();
            if last.elapsed() < Duration::from_secs(600) {
                return;
            }
            *last = Instant::now();
        }
        let Ok(mut m) = self.stats.lock() else { return };
        for (lane, st) in m.iter_mut() {
            let [req, reused, unchanged, limited, failed] = st.window;
            st.window = [0; 5];
            if req + reused == 0 || mode == "off" {
                continue;
            }
            tracing::info!(
                "fetch {lane}: last 10 min: {req} requests ({:.1} a minute), {reused} answers reused, {unchanged} unchanged (304), {limited} asked to slow down, {failed} failed",
                req as f64 / 10.0
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A gzipped answer sent without being asked for is opened; binary is refused.
    #[test]
    fn compressed_and_binary_answers() {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut gz, b"<html>Bitcoin</html>").unwrap();
        let packed = gz.finish().unwrap();
        assert_eq!(body_text(&packed, "", "", 1 << 20).unwrap(), "<html>Bitcoin</html>");
        assert_eq!(body_text(&packed, "gzip", "", 1 << 20).unwrap(), "<html>Bitcoin</html>");
        assert_eq!(body_text(b"plain", "", "", 1 << 20).unwrap(), "plain");
        assert!(body_text(b"PNG\0\x01", "", "", 1 << 20).is_err());
        assert!(body_text(b"xx", "br", "", 1 << 20).is_err());
    }

    #[test]
    fn pages_in_their_own_charset() {
        // "C'est ce qui ressort d'une étude" in Windows-1252: ' is 0x92, é is 0xE9.
        let latin = b"C\x92est d\x92une \xe9tude";
        assert_eq!(decode(latin, "text/html; charset=ISO-8859-1"), "C\u{2019}est d\u{2019}une \u{e9}tude");
        assert_eq!(decode(latin, "text/html"), "C\u{2019}est d\u{2019}une \u{e9}tude");
        assert_eq!(decode(latin, "text/html; charset=utf-8"), "C\u{2019}est d\u{2019}une \u{e9}tude");
        let meta = b"<html><head><meta http-equiv=\"Content-Type\" content=\"text/html; charset=windows-1251\"></head>\xcf\xf0\xe8\xe2\xe5\xf2";
        assert!(decode(meta, "text/html").ends_with("Привет"));
        assert_eq!(decode("déjà".as_bytes(), ""), "déjà");
        assert_eq!(decode(b"<meta charset=\"shift_jis\">\x93\xfa\x96\x7b", ""), "<meta charset=\"shift_jis\">日本");
    }

    #[test]
    fn robots_rules() {
        let r = Robots::parse(
            "User-agent: Googlebot\nDisallow: /\n\nUser-agent: *\nDisallow: /search\nAllow: /search/about\nDisallow: /*.pdf$\nCrawl-delay: 4\n",
        );
        assert!(r.allows("/news/today"));
        assert!(!r.allows("/search?q=x"));
        assert!(r.allows("/search/about"));
        assert!(!r.allows("/files/a.pdf"));
        assert!(r.allows("/files/a.pdf?x"));
        assert_eq!(r.crawl_delay, Some(4.0));
        let ours = Robots::parse_for("User-agent: *\nDisallow: /\n\nUser-agent: AlteraNews\nAllow: /\n", "alteranews");
        assert!(ours.allows("/anything"));
        assert!(Robots::parse("").allows("/x"));
        assert!(!Robots::unreachable().allows("/x"));
    }

    #[test]
    fn lanes_and_settings() {
        assert_eq!(lane_for("news.google.com"), "google-news");
        assert_eq!(lane_for("trends.google.com"), "google-trends");
        assert_eq!(lane_for("en.wikipedia.org"), "other");
        assert_eq!(lane_for("www.lemonde.fr"), "sites");
        let mut s = FetchSettings::default();
        s.lanes.remove("sites");
        s.lanes.get_mut("google-news").unwrap().min_delay = 9.0;
        s.lanes.get_mut("google-news").unwrap().max_delay = 2.0;
        s.log = "loud".into();
        let c = s.clean();
        assert_eq!(c.lanes.len(), LANES.len());
        assert_eq!(c.lane("google-news").max_delay, 9.0);
        assert_eq!(c.log, "each");
    }

    #[test]
    fn retry_after_forms() {
        assert_eq!(retry_after("30"), Some(Duration::from_secs(30)));
        assert_eq!(http_date("Wed, 21 Oct 2015 07:28:00 GMT"), Some(1_445_412_480));
        assert!(retry_after("soon").is_none());
    }

    /// Against a small local server: robots.txt, pacing, ETag and 304,
    /// Retry-After, and article pages read from the kept copy.
    #[tokio::test]
    async fn polite_against_a_local_server() {
        use axum::http::{HeaderMap, StatusCode};
        use axum::response::IntoResponse;
        use std::sync::atomic::{AtomicUsize, Ordering};
        static HITS: AtomicUsize = AtomicUsize::new(0);
        static LIMITED: AtomicUsize = AtomicUsize::new(0);
        static CONDITIONAL: AtomicUsize = AtomicUsize::new(0);
        let app = axum::Router::new()
            .route("/robots.txt", axum::routing::get(|| async { "User-agent: *\nDisallow: /private\n" }))
            .route(
                "/feed",
                axum::routing::get(|h: HeaderMap| async move {
                    HITS.fetch_add(1, Ordering::SeqCst);
                    if h.get("if-none-match").and_then(|v| v.to_str().ok()) == Some("\"v1\"") {
                        CONDITIONAL.fetch_add(1, Ordering::SeqCst);
                        return StatusCode::NOT_MODIFIED.into_response();
                    }
                    ([("etag", "\"v1\""), ("content-type", "application/rss+xml")], "hello").into_response()
                }),
            )
            .route(
                "/limited",
                axum::routing::get(|| async {
                    if LIMITED.fetch_add(1, Ordering::SeqCst) == 0 {
                        (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "1")], "slow down").into_response()
                    } else {
                        "ok".into_response()
                    }
                }),
            )
            .route("/page", axum::routing::get(|| async { HITS.fetch_add(1, Ordering::SeqCst); ([("content-type", "text/html")], "<title>A</title>") }))
            .route("/private", axum::routing::get(|| async { "secret" }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let p = Polite::new(Arc::new(Line::new(1.0)));
        let mut s = FetchSettings::default();
        let l = s.lanes.get_mut("sites").unwrap();
        (l.min_delay, l.max_delay, l.keep_min, l.wait_max) = (0.3, 0.4, 0, 5);
        p.set_settings(s.clean());
        let http = reqwest::Client::new();
        let u = |path: &str| reqwest::Url::parse(&format!("http://{addr}{path}")).unwrap();

        let t0 = Instant::now();
        let a = why("test", p.get(&http, u("/feed"), 1000, ACCEPT_RSS, Kind::Feed)).await.unwrap();
        assert_eq!(a.body.as_str(), "hello");
        let b = p.get(&http, u("/feed"), 1000, ACCEPT_RSS, Kind::Feed).await.unwrap();
        assert_eq!(b.body.as_str(), "hello");
        assert_eq!(CONDITIONAL.load(Ordering::SeqCst), 1, "the second read asks \"changed since?\"");
        // robots.txt, then two feed requests: at least two pauses of 0.3 s.
        assert!(t0.elapsed() >= Duration::from_millis(600), "{:?}", t0.elapsed());

        let e = p.get(&http, u("/private"), 1000, ACCEPT_HTML, Kind::Page).await.unwrap_err();
        assert!(e.contains("robots.txt"), "{e}");

        let t1 = Instant::now();
        let ok = p.get(&http, u("/limited"), 1000, ACCEPT_HTML, Kind::Feed).await.unwrap();
        assert_eq!(ok.body.as_str(), "ok");
        assert!(t1.elapsed() >= Duration::from_secs(1), "waits as Retry-After asks");
        assert_eq!(LIMITED.load(Ordering::SeqCst), 2);

        let before = HITS.load(Ordering::SeqCst);
        p.get(&http, u("/page"), 1000, ACCEPT_HTML, Kind::Page).await.unwrap();
        p.get(&http, u("/page"), 1000, ACCEPT_HTML, Kind::Page).await.unwrap();
        assert_eq!(HITS.load(Ordering::SeqCst), before + 1, "an article is read once, then from the kept copy");
        let st = p.stats();
        assert_eq!(st["lanes"]["sites"]["robots"], 1);
        assert_eq!(st["lanes"]["sites"]["limited"], 1);
    }

    async fn check_store(store: Arc<dyn Store>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let hits = Arc::new(AtomicUsize::new(0));
        let app = axum::Router::new()
            .route("/robots.txt", axum::routing::get(|| async { "" }))
            .route(
                "/story",
                axum::routing::get({
                    let hits = hits.clone();
                    move || async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        ([("content-type", "text/html")], "<title>Kept</title>".repeat(50))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let url = reqwest::Url::parse(&format!("http://{addr}/story")).unwrap();
        let http = reqwest::Client::new();
        let mut s = FetchSettings::default();
        (s.lanes.get_mut("sites").unwrap().min_delay, s.lanes.get_mut("sites").unwrap().max_delay) = (0.0, 0.0);
        let s = s.clean();

        let one = Polite::new(Arc::new(Line::new(1.0)));
        one.set_store(store.clone());
        one.set_settings(s.clone());
        one.get(&http, url.clone(), 100_000, ACCEPT_HTML, Kind::Page).await.unwrap();
        // The store write runs in the background.
        for _ in 0..50 {
            if store.get(url.as_str()).await.unwrap().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let row = store.get(url.as_str()).await.unwrap().expect("kept");
        assert!(row.body.len() < 950, "gzipped: {} bytes", row.body.len());

        let two = Polite::new(Arc::new(Line::new(1.0)));
        two.set_store(store.clone());
        two.set_settings(s);
        let again = two.get(&http, url.clone(), 100_000, ACCEPT_HTML, Kind::Page).await.unwrap();
        assert_eq!(again.body.as_str(), "<title>Kept</title>".repeat(50));
        assert_eq!(hits.load(Ordering::SeqCst), 1, "read from the store, not fetched again");

        store.put(url.as_str(), &StoredFetch { fetched: now_unix() - 31 * 86_400, ..row }, 950).await.unwrap();
        two.prune().await;
        assert!(store.get(url.as_str()).await.unwrap().is_none(), "older than 30 days: deleted");
    }

    #[tokio::test]
    async fn kept_in_store() {
        check_store(Arc::new(crate::store::MemoryStore::new())).await;

        let seq = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("gentle-crawl-polite-{}-{seq}", std::process::id()));
        let fs_store = Arc::new(crate::store::FileStore::new(&dir).unwrap());
        check_store(fs_store).await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
