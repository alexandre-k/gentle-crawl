//! RSS 2.0, RSS 1.0 (RDF) and Atom feed parsing, `<link rel="alternate">`
//! discovery, and public feed URL normalisation.

use crate::html::{decode_entities, html_to_markdown, html_to_text};

pub const MAX_ITEMS: usize = 30;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Item {
    pub title: String,
    pub url: String,
    pub summary: String,
    pub published: String,
    /// RSS `<source url>`: the outlet behind an aggregator's item (Google News).
    pub source: String,
}

#[derive(Debug, Clone, Default)]
pub struct Feed {
    pub title: String,
    pub site: String,
    pub items: Vec<Item>,
}

fn clip(s: &str, n: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= n {
        return s.to_string();
    }
    let mut out: String = s.chars().take(n).collect();
    out.push('…');
    out
}

/// Start of element `name` (`<name>` or `<name attr…>`), returning the index of
/// its `<` and of the first byte after its opening tag.
fn open_at(s: &str, name: &str, from: usize) -> Option<(usize, usize, bool)> {
    let pat = format!("<{name}");
    let mut at = from;
    loop {
        let i = s[at..].find(&pat)? + at;
        let after = i + pat.len();
        match s.as_bytes().get(after) {
            Some(b'>') => return Some((i, after + 1, false)),
            Some(c) if c.is_ascii_whitespace() || *c == b'/' => {
                let e = s[after..].find('>')? + after;
                let selfclose = s[..e].ends_with('/');
                return Some((i, e + 1, selfclose));
            }
            _ => at = after,
        }
    }
}

/// Every `<name …>…</name>` in `s`: (opening tag, inner text).
fn elements<'a>(s: &'a str, name: &str) -> Vec<(&'a str, &'a str)> {
    let close = format!("</{name}>");
    let mut out = vec![];
    let mut at = 0;
    while let Some((i, body, selfclose)) = open_at(s, name, at) {
        if selfclose {
            out.push((&s[i..body], ""));
            at = body;
            continue;
        }
        let Some(e) = s[body..].find(&close) else { break };
        out.push((&s[i..body], &s[body..body + e]));
        at = body + e + close.len();
    }
    out
}

fn first<'a>(s: &'a str, name: &str) -> Option<(&'a str, &'a str)> {
    elements(s, name).into_iter().next()
}

fn cdata(v: &str) -> &str {
    let v = v.trim();
    v.strip_prefix("<![CDATA[").and_then(|x| x.strip_suffix("]]>")).unwrap_or(v).trim()
}

/// Attribute value in an opening tag, quoted with ' or ".
fn attr(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let mut at = 0;
    while let Some(i) = lower[at..].find(name) {
        let i = i + at;
        let before = lower.as_bytes().get(i.wrapping_sub(1)).copied().unwrap_or(b' ');
        let rest = lower[i + name.len()..].trim_start();
        if (before.is_ascii_whitespace()) && rest.starts_with('=') {
            let off = tag.len() - rest.len() + 1;
            let v = tag[off..].trim_start();
            let q = v.chars().next()?;
            if q == '"' || q == '\'' {
                let end = v[1..].find(q)?;
                return Some(decode_entities(&v[1..1 + end]));
            }
            return Some(decode_entities(v.split(|c: char| c.is_whitespace() || c == '>' || c == '/').next()?));
        }
        at = i + name.len();
    }
    None
}

/// A feed item's summary as Markdown (it is often HTML): paragraphs, emphasis
/// and links kept, cut at `max` characters.
fn md(v: &str, max: usize) -> String {
    let v = cdata(v);
    let v = if v.contains("&lt;") { decode_entities(v) } else { v.to_string() };
    let m = if v.contains('<') { html_to_markdown(&v, "") } else { decode_entities(&v).split_whitespace().collect::<Vec<_>>().join(" ") };
    clip(m.trim(), max)
}

/// Plain text of a feed field: CDATA unwrapped, escaped HTML decoded and stripped.
fn text(v: &str, max: usize) -> String {
    let v = cdata(v);
    let v = if v.contains("&lt;") { decode_entities(v) } else { v.to_string() };
    let t = if v.contains('<') { html_to_text(&v) } else { decode_entities(&v) };
    clip(t.split_whitespace().collect::<Vec<_>>().join(" ").trim(), max)
}

fn http(u: &str) -> Option<String> {
    let u = u.trim();
    (u.starts_with("https://") || u.starts_with("http://")).then(|| u.to_string())
}

/// Parse RSS 2.0, RSS 1.0 (RDF) or Atom. Unknown documents give no items.
pub fn parse(xml: &str) -> Feed {
    let xml = xml.trim_start_matches('\u{feff}');
    let mut f = Feed::default();
    let is_atom = open_at(xml, "feed", 0).is_some() && open_at(xml, "entry", 0).is_some();
    if is_atom {
        let head = xml.split("<entry").next().unwrap_or("");
        f.title = first(head, "title").map(|(_, v)| text(v, 120)).unwrap_or_default();
        f.site = elements(head, "link")
            .into_iter()
            .find(|(t, _)| attr(t, "rel").is_none_or(|r| r == "alternate"))
            .and_then(|(t, _)| attr(t, "href"))
            .unwrap_or_default();
        for (_, e) in elements(xml, "entry").into_iter().take(MAX_ITEMS) {
            let links = elements(e, "link");
            let url = links
                .iter()
                .find(|(t, _)| attr(t, "rel").is_none_or(|r| r == "alternate"))
                .or(links.first())
                .and_then(|(t, _)| attr(t, "href"))
                .and_then(|u| http(&u));
            let Some(url) = url else { continue };
            let title = first(e, "title").map(|(_, v)| text(v, 220)).unwrap_or_default();
            if title.is_empty() {
                continue;
            }
            let summary = first(e, "summary").or_else(|| first(e, "content")).map(|(_, v)| md(v, 400)).unwrap_or_default();
            let published = first(e, "published").or_else(|| first(e, "updated")).map(|(_, v)| cdata(v).to_string()).unwrap_or_default();
            f.items.push(Item { title, url, summary, published, source: String::new() });
        }
        return f;
    }
    let head = xml.split("<item").next().unwrap_or("");
    let chan = first(head, "channel").map(|(_, v)| v).unwrap_or(head);
    f.title = first(chan, "title").map(|(_, v)| text(v, 120)).unwrap_or_default();
    f.site = first(chan, "link").and_then(|(_, v)| http(cdata(v))).unwrap_or_default();
    for (tag, it) in elements(xml, "item").into_iter().take(MAX_ITEMS) {
        let url = first(it, "link")
            .and_then(|(_, v)| http(cdata(v)))
            .or_else(|| first(it, "guid").filter(|(t, _)| attr(t, "ispermalink").is_none_or(|p| p != "false")).and_then(|(_, v)| http(cdata(v))))
            .or_else(|| attr(tag, "rdf:about").and_then(|u| http(&u)));
        let Some(url) = url else { continue };
        let title = first(it, "title").map(|(_, v)| text(v, 220)).unwrap_or_default();
        if title.is_empty() {
            continue;
        }
        let summary = first(it, "description").map(|(_, v)| md(v, 400)).unwrap_or_default();
        let published = first(it, "pubDate").or_else(|| first(it, "dc:date")).map(|(_, v)| cdata(v).to_string()).unwrap_or_default();
        let source = first(it, "source").and_then(|(t, _)| attr(t, "url")).and_then(|u| http(&u)).unwrap_or_default();
        f.items.push(Item { title, url, summary, published, source });
    }
    f
}

/// The feed address a web page advertises, made absolute against the page.
pub fn discover(html: &str, base: &str) -> Option<String> {
    let base = reqwest::Url::parse(base).ok()?;
    let mut cut = html.len().min(200_000);
    while !html.is_char_boundary(cut) {
        cut -= 1;
    }
    let head = &html[..cut];
    let mut at = 0;
    while let Some((i, end, _)) = open_at(head, "link", at) {
        at = end;
        let t = &head[i..end];
        let rel = attr(t, "rel").unwrap_or_default().to_ascii_lowercase();
        let ty = attr(t, "type").unwrap_or_default().to_ascii_lowercase();
        if rel.split_whitespace().any(|r| r == "alternate") && (ty.contains("rss") || ty.contains("atom")) {
            let href = attr(t, "href")?;
            return base.join(&href).ok().map(|u| u.to_string());
        }
    }
    None
}

/// Normalise what a person typed: add https:// when no scheme was given, and
/// require a public http(s) address.
pub fn normalise(input: &str) -> Option<String> {
    let s = input.trim();
    if s.is_empty() || s.len() > 2_000 || s.contains(char::is_whitespace) {
        return None;
    }
    let s = if s.contains("://") { s.to_string() } else { format!("https://{s}") };
    crate::public::public_url(&s).ok().map(|u| u.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discover_long_multibyte_page() {
        // A page over 200 KB whose cut falls inside a character must not panic.
        let page = |pad: &str| {
            format!(
                "<html><head><link rel=\"alternate\" type=\"application/rss+xml\" href=\"/feed\"></head><body>{pad}{}</body>",
                "é".repeat(120_000)
            )
        };
        let html = [page("a"), page("ab")].into_iter().find(|h| !h.is_char_boundary(200_000)).unwrap();
        assert_eq!(discover(&html, "https://example.com/").as_deref(), Some("https://example.com/feed"));
    }

    const RSS: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:dc="http://purl.org/dc/elements/1.1/"><channel>
<title><![CDATA[Example &amp; Co]]></title><link>https://example.com/</link>
<item><title>First &#8220;story&#8221;</title><link>https://example.com/a?utm_source=rss</link>
<description><![CDATA[<p>Some <b>bold</b> claim.</p><img src="x.jpg">]]></description>
<pubDate>Mon, 14 Dec 2026 10:00:00 GMT</pubDate></item>
<item><title>Escaped</title><guid isPermaLink="true">https://example.com/b</guid>
<description>&lt;p&gt;Escaped &amp;amp; html&lt;/p&gt;</description></item>
<item><title>No link</title></item>
</channel></rss>"#;

    const ATOM: &str = r#"<?xml version="1.0"?><feed xmlns="http://www.w3.org/2005/Atom">
<title type="text">Atom site</title><link rel="self" href="https://ex.org/feed"/><link href="https://ex.org/"/>
<entry><title>Entry one</title><link rel="alternate" type="text/html" href="https://ex.org/1"/>
<summary type="html">&lt;b&gt;Short&lt;/b&gt; summary</summary><updated>2026-12-14T09:00:00Z</updated></entry>
<entry><title>Entry two</title><link href='https://ex.org/2'/><content>Body</content></entry>
</feed>"#;

    #[test]
    fn parses_rss() {
        let f = parse(RSS);
        assert_eq!(f.title, "Example & Co");
        assert_eq!(f.site, "https://example.com/");
        assert_eq!(f.items.len(), 2);
        assert_eq!(f.items[0].title, "First \u{201c}story\u{201d}");
        assert_eq!(f.items[0].url, "https://example.com/a?utm_source=rss");
        assert_eq!(f.items[0].summary, "Some **bold** claim.");
        assert!(f.items[0].published.starts_with("Mon, 14 Dec"));
        assert_eq!(f.items[1].url, "https://example.com/b");
        assert_eq!(f.items[1].summary, "Escaped & html");
    }

    #[test]
    fn parses_atom() {
        let f = parse(ATOM);
        assert_eq!(f.title, "Atom site");
        assert_eq!(f.site, "https://ex.org/");
        assert_eq!(f.items.len(), 2);
        assert_eq!(f.items[0].url, "https://ex.org/1");
        assert_eq!(f.items[0].summary, "**Short** summary");
        assert_eq!(f.items[0].published, "2026-12-14T09:00:00Z");
        assert_eq!(f.items[1].url, "https://ex.org/2");
        assert_eq!(f.items[1].summary, "Body");
    }

    #[test]
    fn junk_gives_nothing() {
        assert!(parse("<html><body>hello</body></html>").items.is_empty());
        assert!(parse("").items.is_empty());
    }

    #[test]
    fn discovers_feed_links() {
        let html = r#"<html><head><link rel="stylesheet" href="/s.css"><link rel="alternate" type="application/rss+xml" title="News" href="/rss.xml"></head></html>"#;
        assert_eq!(discover(html, "https://site.example/news/").as_deref(), Some("https://site.example/rss.xml"));
        assert_eq!(discover("<html></html>", "https://site.example/"), None);
    }

    #[test]
    fn normalises_input() {
        assert_eq!(normalise("example.com/feed").as_deref(), Some("https://example.com/feed"));
        assert_eq!(normalise("http://localhost/x"), None);
        assert_eq!(normalise("two words"), None);
        assert_eq!(normalise(""), None);
    }
}
