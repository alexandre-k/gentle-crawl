//! The line this server reaches the internet through. A home line that shares its
//! IPv4 address with other customers (DS-Lite, CGNAT) may hold only about 1,000
//! connections, and may keep each one for minutes after it closes. Reading 1,500
//! outlets' feeds can fill it, and then nothing else in the house connects.
//!
//! Two rules, for background readers run inside [`reader`]:
//! - it opens at most `per_sec` new connections a second. Every connection of the
//!   shared client counts, interactive requests too, but only the reader waits for
//!   its turn;
//! - when 8 different sites in a row cannot be connected to and none can, the line
//!   is taken to be refusing: the reader stops, tries one site after a minute, and
//!   waits twice as long each time that fails, up to 10 minutes.
//!
//! Interactive requests are few and someone waits for them, so they are never held
//! here; one of them connecting ends the reader's pause.

use std::cell::Cell;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

/// Different sites in a row that cannot be connected to before the line is blamed.
const SITES_IN_A_ROW: usize = 8;
/// Connections others open are paid back by the reader, up to this long.
const MAX_DEBT: Duration = Duration::from_secs(60);

tokio::task_local! {
    /// Set inside the feed reader: true when it holds the one try after a pause.
    static READER: Cell<bool>;
    /// Connections opened by the request being sent.
    static OPENED: Cell<u32>;
}

#[derive(Default)]
struct State {
    /// When the reader may open its next connection.
    next: Option<Instant>,
    /// Sites that could not be connected to since one last could.
    failing: Vec<String>,
    /// While the line refuses: when to try one site again.
    paused_until: Option<Instant>,
    /// Pauses in a row.
    strikes: u32,
    reached: u64,
    outages: u64,
}

pub struct Line {
    gap: Duration,
    first_pause: Duration,
    max_pause: Duration,
    /// How long the one try after a pause has before another may go.
    try_for: Duration,
    state: Mutex<State>,
}

/// How a request may use the line.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Turn {
    /// Not the reader, or a turn already used: goes at once.
    Free,
    /// The reader waited for this one: its first connection is paid for.
    Paid,
    /// The one try after a pause.
    Try,
}

/// Runs `f` as the feed reader: its connections wait their turn.
pub async fn reader<F: Future>(f: F) -> F::Output {
    READER.scope(Cell::new(false), f).await
}

/// A connection that failed because nothing could be reached: no route, or no
/// answer. A refusal by the site, a TLS or a DNS error says nothing of the line.
fn unreachable(e: &reqwest::Error) -> bool {
    use std::io::ErrorKind::{AddrNotAvailable, HostUnreachable, NetworkDown, NetworkUnreachable, TimedOut};
    if !e.is_connect() {
        return false;
    }
    if e.is_timeout() {
        return true;
    }
    let mut src = std::error::Error::source(e);
    while let Some(c) = src {
        if let Some(io) = c.downcast_ref::<std::io::Error>()
            && matches!(io.kind(), HostUnreachable | NetworkUnreachable | NetworkDown | TimedOut | AddrNotAvailable)
        {
            return true;
        }
        src = c.source();
    }
    false
}

impl Line {
    pub fn new(per_sec: f64) -> Self {
        Self::with_pauses(per_sec, Duration::from_secs(60), Duration::from_secs(600), Duration::from_secs(30))
    }

    pub fn with_pauses(per_sec: f64, first_pause: Duration, max_pause: Duration, try_for: Duration) -> Self {
        Line {
            gap: Duration::from_secs_f64(1.0 / per_sec),
            first_pause,
            max_pause,
            try_for,
            state: Mutex::default(),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The line refuses new connections, as far as we know.
    pub fn refusing(&self) -> bool {
        self.state().paused_until.is_some()
    }

    /// Requests that got through on a new connection, and outages, since start.
    pub fn counts(&self) -> (u64, u64) {
        let s = self.state();
        (s.reached, s.outages)
    }

    /// Waits while the line refuses. After a pause, one caller at a time is let
    /// through to try it (inside [`reader`]).
    pub async fn ready(&self) {
        loop {
            let wait = {
                let mut s = self.state();
                let now = Instant::now();
                match s.paused_until {
                    None => return,
                    Some(t) if t <= now => {
                        s.paused_until = Some(now + self.try_for);
                        let _ = READER.try_with(|r| r.set(true));
                        return;
                    }
                    Some(t) => t - now,
                }
            };
            // Someone else connecting may end the pause sooner.
            tokio::time::sleep(wait.min(Duration::from_secs(1))).await;
        }
    }

    /// Before a request: the reader waits until it may open a connection, and is
    /// turned away while the line refuses. Anyone else goes at once.
    pub async fn turn(&self) -> Result<Turn, String> {
        let Ok(trying) = READER.try_with(|r| r.replace(false)) else { return Ok(Turn::Free) };
        let refused = || Err("the internet line refuses new connections; the feed reader is paused".to_string());
        let start = {
            let mut s = self.state();
            if s.paused_until.is_some() {
                return if trying { Ok(Turn::Try) } else { refused() };
            }
            let now = Instant::now();
            let start = s.next.map_or(now, |n| n.max(now));
            s.next = Some(start + self.gap);
            start
        };
        tokio::time::sleep_until(start.into()).await;
        if self.refusing() { refused() } else { Ok(Turn::Paid) }
    }

    /// `n` connections were opened without a turn: the reader's next one waits for them.
    fn charge(&self, n: u32) {
        let now = Instant::now();
        let mut s = self.state();
        s.next = Some((s.next.map_or(now, |t| t.max(now)) + self.gap * n).min(now + MAX_DEBT));
    }

    /// A turn that opened no connection (a kept one was used) is given back.
    fn give_back(&self) {
        let mut s = self.state();
        s.next = s.next.and_then(|t| t.checked_sub(self.gap));
    }

    /// Sends a request to `host` and notes what it says of the line. Also returns
    /// whether it failed because nothing could be reached.
    pub async fn send(&self, host: &str, req: reqwest::RequestBuilder, turn: Turn) -> (Result<reqwest::Response, reqwest::Error>, bool) {
        let (r, opened) = OPENED
            .scope(Cell::new(0), async {
                let r = req.send().await;
                (r, OPENED.with(|n| n.get()))
            })
            .await;
        let lost = r.as_ref().is_err_and(unreachable);
        // A connection that found nothing also tried the site's second address.
        let used = opened + lost as u32;
        let paid = (turn == Turn::Paid) as u32;
        if used > paid {
            self.charge(used - paid);
        } else if used < paid {
            self.give_back();
        }
        if lost {
            self.not_reached(host, turn);
        } else if opened > 0 && r.as_ref().map_or_else(|e| !e.is_connect(), |_| true) {
            self.reached();
        }
        (r, lost)
    }

    fn reached(&self) {
        let mut s = self.state();
        s.reached += 1;
        s.failing.clear();
        s.strikes = 0;
        if s.paused_until.take().is_some() {
            tracing::info!("line: connecting works again, the feed reader goes on");
        }
    }

    fn not_reached(&self, host: &str, turn: Turn) {
        let mut s = self.state();
        if s.paused_until.is_some() {
            // Requests under way when the pause began, or by others: nothing new.
            if turn != Turn::Try {
                return;
            }
        } else {
            if !s.failing.iter().any(|h| h == host) {
                s.failing.push(host.to_string());
            }
            if s.failing.len() < SITES_IN_A_ROW {
                return;
            }
            s.outages += 1;
        }
        s.strikes += 1;
        let pause = (self.first_pause * (1 << (s.strikes - 1).min(10))).min(self.max_pause);
        s.paused_until = Some(Instant::now() + pause);
        s.failing.clear();
        tracing::warn!("line: {SITES_IN_A_ROW} sites in a row could not be reached, last {host}: the internet line seems full or down, so the feed reader waits {} s", pause.as_secs());
    }
}

/// Counts every connection the shared HTTP client opens, redirects included.
#[derive(Clone)]
pub struct Count(pub Arc<Line>);

#[derive(Clone)]
pub struct Counted<S> {
    line: Arc<Line>,
    inner: S,
}

impl<S> tower_layer::Layer<S> for Count {
    type Service = Counted<S>;
    fn layer(&self, inner: S) -> Counted<S> {
        Counted { line: self.0.clone(), inner }
    }
}

impl<S: tower_service::Service<R>, R> tower_service::Service<R> for Counted<S> {
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;
    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), S::Error>> {
        self.inner.poll_ready(cx)
    }
    fn call(&mut self, req: R) -> S::Future {
        // Inside `send` the request settles its own count; anything else pays now.
        if OPENED.try_with(|n| n.set(n.get() + 1)).is_err() {
            self.line.charge(1);
        }
        self.inner.call(req)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddr};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// Every name leads to this machine while the line is up. While it is down, to
    /// a multicast address, which the kernel itself answers with "Network is
    /// unreachable" (os error 101): the error a full line gives, and no packet sent.
    #[derive(Clone, Default)]
    struct FakeLine {
        down: Arc<AtomicBool>,
        /// Connections asked for (one lookup each).
        asked: Arc<AtomicUsize>,
    }

    impl reqwest::dns::Resolve for FakeLine {
        fn resolve(&self, _: reqwest::dns::Name) -> reqwest::dns::Resolving {
            self.asked.fetch_add(1, Ordering::SeqCst);
            let ip = if self.down.load(Ordering::SeqCst) { Ipv4Addr::new(224, 0, 0, 1) } else { Ipv4Addr::LOCALHOST };
            Box::pin(async move { Ok(Box::new(std::iter::once(SocketAddr::from((ip, 0)))) as reqwest::dns::Addrs) })
        }
    }

    impl FakeLine {
        fn client(&self, line: &Arc<Line>) -> reqwest::Client {
            reqwest::Client::builder()
                .timeout(Duration::from_secs(20))
                .connect_timeout(Duration::from_secs(6))
                .redirect(reqwest::redirect::Policy::limited(4))
                .connector_layer(Count(line.clone()))
                .pool_max_idle_per_host(1)
                .pool_idle_timeout(Duration::from_secs(15))
                .dns_resolver(Arc::new(self.clone()))
                .no_proxy()
                .build()
                .unwrap()
        }
    }

    /// A line with pauses short enough for a test.
    fn quick(per_sec: f64) -> Line {
        let ms = Duration::from_millis;
        Line::with_pauses(per_sec, ms(300), ms(500), ms(200))
    }

    /// A site that answers every address with a small feed; returns its port.
    async fn site() -> u16 {
        const FEED: &str = "<rss><channel><title>S</title><item><title>Rates held</title><link>https://site.example.com/a</link></item></channel></rss>";
        let app = axum::Router::new()
            .route("/robots.txt", axum::routing::get(|| async { "" }))
            .fallback(|| async { ([("content-type", "application/rss+xml")], FEED) });
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        port
    }

    /// One request to `site{i}`, as the reader makes it.
    async fn read(line: &Line, http: &reqwest::Client, port: u16, i: usize) -> Result<bool, String> {
        let host = format!("site{i}.example.com");
        let turn = line.turn().await?;
        Ok(line.send(&host, http.get(format!("http://{host}:{port}/")), turn).await.0.is_ok())
    }

    #[tokio::test]
    async fn the_reader_waits_its_turn_and_others_do_not() {
        let (line, net, port) = (Arc::new(quick(20.0)), FakeLine::default(), site().await);
        let http = net.client(&line);
        // Eight at once, as the pass reads them: 12 connections, 50 ms apart.
        let t = Instant::now();
        futures_util::future::join_all((0..12).map(|i| reader(read(&line, &http, port, i)))).await;
        assert!(t.elapsed() >= Duration::from_millis(540), "{:?}", t.elapsed());
        // The same with no reader label: at once, but the reader waits after them.
        let t = Instant::now();
        futures_util::future::join_all((20..32).map(|i| read(&line, &http, port, i))).await;
        assert!(t.elapsed() < Duration::from_millis(400), "{:?}", t.elapsed());
        reader(read(&line, &http, port, 40)).await.unwrap();
        assert!(t.elapsed() >= Duration::from_millis(540), "{:?}", t.elapsed());
    }

    #[tokio::test]
    async fn a_kept_connection_costs_no_turn() {
        let (line, net, port) = (Arc::new(quick(5.0)), FakeLine::default(), site().await);
        let http = net.client(&line);
        let t = Instant::now();
        for _ in 0..6 {
            let turn = reader(line.turn()).await.unwrap();
            let r = line.send("a.example.com", http.get(format!("http://a.example.com:{port}/")), turn).await.0.unwrap();
            r.text().await.unwrap();
        }
        assert_eq!(net.asked.load(Ordering::SeqCst), 1, "one connection for six requests");
        assert!(t.elapsed() < Duration::from_millis(700), "five of the six turns are given back: {:?}", t.elapsed());
    }

    #[tokio::test]
    async fn pauses_when_every_site_is_unreachable_and_resumes() {
        let (line, net, port) = (Arc::new(quick(1000.0)), FakeLine::default(), site().await);
        let http = net.client(&line);
        net.down.store(true, Ordering::SeqCst);
        // One site failing over and over is that site's trouble.
        for _ in 0..12 {
            assert_eq!(reader(read(&line, &http, port, 0)).await, Ok(false));
        }
        assert!(!line.refusing());
        for i in 1..SITES_IN_A_ROW {
            reader(read(&line, &http, port, i)).await.unwrap();
        }
        assert!(line.refusing(), "{SITES_IN_A_ROW} sites in a row");
        // Paused: the reader is turned away without touching the network; others still try.
        let asked = net.asked.load(Ordering::SeqCst);
        assert!(reader(read(&line, &http, port, 50)).await.is_err());
        assert_eq!(net.asked.load(Ordering::SeqCst), asked);
        assert_eq!(read(&line, &http, port, 51).await, Ok(false));
        // After the pause one reader tries, alone, and still finds nothing: the next
        // pause is longer. Then the line is back, and they all go on.
        let (l, h) = (&line, &http);
        let tries = (60..64).map(|i| {
            reader(async move {
                l.ready().await;
                read(l, h, port, i).await
            })
        });
        let watch = async {
            let asked = net.asked.load(Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(550)).await;
            assert_eq!(net.asked.load(Ordering::SeqCst), asked + 1, "one try after 300 ms, no other for 500 ms");
            net.down.store(false, Ordering::SeqCst);
        };
        let (mut got, ()) = tokio::join!(futures_util::future::join_all(tries), watch);
        got.sort();
        assert_eq!(got, [Ok(false), Ok(true), Ok(true), Ok(true)]);
        assert!(!line.refusing(), "one site reached ends the pause");
        assert_eq!(line.counts().1, 1);
    }

    #[tokio::test]
    async fn a_site_that_refuses_is_not_the_line() {
        let (line, net) = (Arc::new(quick(1000.0)), FakeLine::default());
        let http = net.client(&line);
        // Nothing listens on port 1: "Connection refused" comes from the other end.
        for i in 0..SITES_IN_A_ROW * 2 {
            assert_eq!(reader(read(&line, &http, 1, i)).await, Ok(false));
        }
        assert!(!line.refusing());
    }
}
