//! See the manners at work, without leaving your computer:
//! `cargo run --example demo` starts a small site, reads it, and prints how long each
//! answer took and what the site was really asked.

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use gentle_crawl::{ACCEPT_ANY, Count, Kind, Line, MemoryStore, Polite};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// What the site was asked, and what it answered.
type Seen = Arc<Mutex<Vec<String>>>;

async fn site(State(seen): State<Seen>, uri: Uri, headers: HeaderMap) -> Response {
    let path = uri.path();
    let busy_before = seen.lock().unwrap().iter().any(|s| s.starts_with("429 /busy"));
    let r = match path {
        "/robots.txt" => "User-agent: *\nDisallow: /private\n".into_response(),
        "/feed" if headers.get("if-none-match").is_some_and(|v| v == "\"v1\"") => StatusCode::NOT_MODIFIED.into_response(),
        "/feed" => ([("etag", "\"v1\"")], "<rss><channel><title>News</title></channel></rss>").into_response(),
        "/busy" if !busy_before => (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "3")]).into_response(),
        _ => "<title>A page</title><p>Hello</p>".into_response(),
    };
    seen.lock().unwrap().push(format!("{} {path}", r.status().as_u16()));
    r
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let seen = Seen::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = reqwest::Url::parse(&format!("http://{}", listener.local_addr()?))?;
    let app = axum::Router::new().fallback(site).with_state(seen.clone());
    tokio::spawn(async move { axum::serve(listener, app).await });

    let line = Arc::new(Line::new(5.0));
    let polite = Polite::with_user_agent(line.clone(), "Demo/0.1", "demo");
    polite.set_store(Arc::new(MemoryStore::new()));
    // Shorter pauses than the usual 2 to 5 seconds, so the demo is quick.
    let mut settings = polite.settings();
    let sites = settings.lanes.get_mut("sites").expect("a lane for sites");
    (sites.min_delay, sites.max_delay, sites.keep_min) = (1.0, 2.0, 0);
    polite.set_settings(settings);
    let http = reqwest::Client::builder().no_proxy().connector_layer(Count(line)).build()?;

    println!("you ask    waited  the site was asked");
    for (path, kind) in [
        ("/feed", Kind::Feed),
        ("/story", Kind::Page),
        ("/story", Kind::Page),
        ("/feed", Kind::Feed),
        ("/private", Kind::Page),
        ("/busy", Kind::Page),
    ] {
        let (before, started) = (seen.lock().unwrap().len(), Instant::now());
        let answer = polite.get(&http, base.join(path)?, 100_000, ACCEPT_ANY, kind).await;
        let asked = seen.lock().unwrap()[before..].join(", ");
        let asked = if asked.is_empty() { "nothing".to_string() } else { asked };
        let note = answer.err().map(|e| format!("  ({})", e.replace("127.0.0.1", "the site"))).unwrap_or_default();
        println!("{path:<9} {:>5.1} s  {asked}{note}", started.elapsed().as_secs_f64());
    }
    Ok(())
}
