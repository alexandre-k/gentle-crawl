//! HTML entity decoding, plain-text extraction, Markdown conversion, and page
//! metadata parsing.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize)]
pub struct Page {
    pub url: String,
    pub title: String,
    pub site: String,
    pub description: String,
    pub lang: String,
    pub text: String,
    /// What page analysis needs from the HTML (dates, byline, picture, links,
    /// longer plain text). Omitted from JSON serialization.
    #[serde(skip)]
    pub meta: PageMeta,
}

/// Facts a page states about itself, for provenance and timing checks.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PageMeta {
    pub published: String,
    pub modified: String,
    pub author: String,
    pub image: String,
    pub video: String,
    /// Absolute http(s) links in the page, in order, without repeats.
    pub links: Vec<String>,
    /// The readable plain text, longer than `Page::text`.
    pub full: String,
}

/// Bare host of a URL without a leading `www.`.
pub fn domain(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.trim_start_matches("www.").to_string()))
        .unwrap_or_default()
}

fn clip(s: &str, n: usize) -> String {
    s.trim().chars().take(n).collect()
}

fn find_ci(hay: &str, needle: &str, from: usize) -> Option<usize> {
    hay.get(from..)?
        .to_ascii_lowercase()
        .find(&needle.to_ascii_lowercase())
        .map(|i| i + from)
}

fn attr(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let mut from = 0;
    while let Some(i) = lower[from..].find(&format!("{name}=")) {
        let i = from + i;
        // Whole attribute name only (not data-content=).
        let ok = i == 0 || !lower.as_bytes()[i - 1].is_ascii_alphanumeric() && lower.as_bytes()[i - 1] != b'-';
        let rest = &tag[i + name.len() + 1..];
        if ok {
            let q = rest.chars().next()?;
            if q == '"' || q == '\'' {
                return rest[1..].find(q).map(|e| rest[1..1 + e].to_string());
            }
            return Some(rest.split(|c: char| c.is_whitespace() || c == '>').next()?.to_string());
        }
        from = i + 1;
    }
    None
}

fn meta(html: &str, key: &str) -> Option<String> {
    let mut from = 0;
    let head_end = find_ci(html, "</head>", 0).unwrap_or(html.len().min(200_000));
    while let Some(i) = find_ci(html, "<meta", from) {
        if i > head_end {
            break;
        }
        let end = html[i..].find('>').map(|e| i + e).unwrap_or(html.len());
        let tag = &html[i..end];
        let k = attr(tag, "property").or_else(|| attr(tag, "name"));
        if k.as_deref().map(|k| k.eq_ignore_ascii_case(key)) == Some(true)
            && let Some(c) = attr(tag, "content")
            && !c.trim().is_empty()
        {
            return Some(c.trim().to_string());
        }
        from = end;
    }
    None
}

fn tag_text(html: &str, tag: &str) -> Option<String> {
    let s = find_ci(html, &format!("<{tag}"), 0)?;
    let s = s + html[s..].find('>')? + 1;
    let e = find_ci(html, &format!("</{tag}>"), s)?;
    Some(html[s..e].split_whitespace().collect::<Vec<_>>().join(" "))
}

fn html_lang(html: &str) -> String {
    find_ci(html, "<html", 0)
        .and_then(|i| {
            let end = html[i..].find('>').map(|e| i + e)?;
            attr(&html[i..end], "lang")
        })
        .map(|l| l.split(['-', '_']).next().unwrap_or("").to_ascii_lowercase())
        .unwrap_or_default()
}

/// The first `"key": "value"` in the page's JSON-LD (or any inline JSON).
fn json_ld_str(html: &str, key: &str) -> Option<String> {
    let k = format!("\"{key}\"");
    let i = html.find(&k)? + k.len();
    let rest = html[i..].trim_start().strip_prefix(':')?.trim_start().strip_prefix('"')?;
    let e = rest.find('"')?;
    Some(rest[..e].to_string()).filter(|v| !v.is_empty())
}

/// JSON-LD `"author": {"name": ...}` or `"author": [{"name": ...}]`.
fn json_ld_author(html: &str) -> Option<String> {
    let i = html.find("\"author\"")?;
    let win = &html[i..html.len().min(i + 400)];
    let j = win.find("\"name\"")?;
    let rest = win[j + 6..].trim_start().strip_prefix(':')?.trim_start().strip_prefix('"')?;
    Some(rest[..rest.find('"')?].to_string()).filter(|v| !v.is_empty())
}

fn time_datetime(html: &str) -> Option<String> {
    let i = find_ci(html, "<time", 0)?;
    let end = html[i..].find('>').map(|e| i + e)?;
    attr(&html[i..end], "datetime")
}

/// Extract a page's title, site, description, language, Markdown text (capped at
/// `max_chars` bytes on a UTF-8 boundary), and [`PageMeta`].
pub fn parse_page(url: &str, html: &str, max_chars: usize) -> Page {
    let title = meta(html, "og:title")
        .or_else(|| tag_text(html, "title"))
        .unwrap_or_default();
    let mut text = html_to_markdown(html, url);
    if text.len() > max_chars {
        let mut cut = max_chars;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
    }
    Page {
        url: url.to_string(),
        title: clip(&decode_entities(&title), 220),
        site: decode_entities(&meta(html, "og:site_name").unwrap_or_else(|| domain(url))),
        description: clip(
            &decode_entities(
                &meta(html, "og:description")
                    .or_else(|| meta(html, "description"))
                    .unwrap_or_default(),
            ),
            500,
        ),
        lang: html_lang(html),
        text,
        meta: page_meta(url, html),
    }
}

/// Dates, byline, main picture or video, outbound links, and full plain text
/// from a page's meta tags, JSON-LD, and anchors.
pub fn page_meta(url: &str, html: &str) -> PageMeta {
    let base = reqwest::Url::parse(url).ok();
    let abs = |u: &str| -> String {
        let u = decode_entities(u.trim());
        let joined = match &base {
            Some(b) => b.join(&u).ok(),
            None => reqwest::Url::parse(&u).ok(),
        };
        joined.filter(|x| matches!(x.scheme(), "http" | "https")).map(|x| x.to_string()).unwrap_or_default()
    };
    let first = |keys: &[&str]| keys.iter().find_map(|k| meta(html, k)).unwrap_or_default();
    let published = {
        let m = first(&["article:published_time", "og:published_time", "datePublished", "pubdate", "publishdate", "date", "dc.date", "sailthru.date", "parsely-pub-date"]);
        if !m.is_empty() { m } else { json_ld_str(html, "datePublished").or_else(|| time_datetime(html)).unwrap_or_default() }
    };
    let modified = {
        let m = first(&["article:modified_time", "og:updated_time", "dateModified"]);
        if !m.is_empty() { m } else { json_ld_str(html, "dateModified").unwrap_or_default() }
    };
    let author = {
        let m = first(&["author", "article:author", "byl", "parsely-author", "dc.creator", "sailthru.author"]);
        let m = if m.is_empty() || m.starts_with("http") { json_ld_author(html).unwrap_or(m) } else { m };
        clip(&decode_entities(&m), 160)
    };
    let image = abs(&first(&["og:image", "og:image:url", "og:image:secure_url", "twitter:image", "twitter:image:src"]));
    let video = abs(&first(&["og:video", "og:video:url", "og:video:secure_url", "twitter:player"]));
    let mut links = vec![];
    let mut seen = std::collections::HashSet::new();
    let mut from = 0;
    while let Some(i) = find_ci(html, "<a ", from) {
        let end = html[i..].find('>').map(|e| i + e).unwrap_or(html.len());
        if let Some(h) = attr(&html[i..end], "href") {
            let u = abs(&h);
            if !u.is_empty() && seen.insert(u.clone()) {
                links.push(u);
                if links.len() >= 300 {
                    break;
                }
            }
        }
        from = end;
    }
    let mut full = html_to_text(html);
    if full.len() > 40_000 {
        let mut cut = 40_000;
        while !full.is_char_boundary(cut) {
            cut -= 1;
        }
        full.truncate(cut);
    }
    PageMeta { published: clip(&published, 60), modified: clip(&modified, 60), author, image, video, links, full }
}

/// Decode common named and numeric HTML character entities.
pub fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        // Look for ';' in the next 12 bytes. Bytes, not a str slice: byte 12 can fall
        // inside a multi-byte character ("&ç…"), and ';' is ASCII, so the index found
        // is always a character boundary.
        let Some(end) = rest.as_bytes().iter().take(12).position(|&b| b == b';') else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let ent = &rest[1..end];
        let ch = match ent {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some(' '),
            "#39" => Some('\''),
            e if e.starts_with("#x") || e.starts_with("#X") => {
                u32::from_str_radix(&e[2..], 16).ok().and_then(char::from_u32)
            }
            e if e.starts_with('#') => e[1..].parse().ok().and_then(char::from_u32),
            _ => None,
        };
        match ch {
            Some(c) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Crude, allocation-light HTML → text (drops script/style/nav/footer/head).
pub fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 4);
    let lower = html.to_ascii_lowercase();
    let bytes = html.as_bytes();
    let mut i = 0;
    let mut last_space = true;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let rest = &lower[i..];
            let mut skipped = false;
            for tag in ["script", "style", "noscript", "svg", "nav", "footer", "head", "aside", "form"] {
                if rest.starts_with(&format!("<{tag}"))
                    && rest.as_bytes().get(tag.len() + 1).is_some_and(|c| !c.is_ascii_alphanumeric())
                {
                    let close = format!("</{tag}>");
                    i = match rest.find(&close) {
                        Some(p) => i + p + close.len(),
                        None => bytes.len(),
                    };
                    skipped = true;
                    break;
                }
            }
            if !skipped {
                i = match rest.find('>') {
                    Some(p) => i + p + 1,
                    None => bytes.len(),
                };
            }
            if !last_space {
                out.push(' ');
                last_space = true;
            }
            continue;
        }
        let ch = html[i..].chars().next().unwrap_or(' ');
        i += ch.len_utf8();
        if ch.is_whitespace() {
            if !last_space {
                out.push(' ');
                last_space = true;
            }
        } else {
            out.push(ch);
            last_space = false;
        }
    }
    decode_entities(&out)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// HTML → Markdown: headings, paragraphs, lists, quotes, tables, emphasis and
/// links (absolute, http(s) only) survive; scripts, styles, menus, footers, forms
/// and pictures do not. Prefers `<article>` or `<main>` when one holds most of
/// the text. `base` resolves relative links; `""` keeps only absolute ones.
pub fn html_to_markdown(html: &str, base: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let region = |open: &str, close: &str| -> Option<&str> {
        let a = find_tag(&lower, open, 0)?;
        let b = lower.rfind(close)?;
        (b > a).then(|| &html[a..b + close.len()])
    };
    let whole = md_convert(html, base);
    for (open, close) in [("article", "</article>"), ("main", "</main>")] {
        if let Some(part) = region(open, close) {
            let m = md_convert(part, base);
            // A teaser <article> is not the article: keep the part only when it holds most of the text.
            if m.chars().count() >= 200 && m.chars().count() * 3 >= whole.chars().count() {
                return m;
            }
        }
    }
    whole
}

/// Where `<tag` (followed by a space, `>` or `/`) first appears at or after `from`.
fn find_tag(lower: &str, tag: &str, mut from: usize) -> Option<usize> {
    let open = format!("<{tag}");
    while let Some(p) = lower[from..].find(&open) {
        let at = from + p;
        if lower.as_bytes().get(at + open.len()).is_some_and(|c| matches!(c, b' ' | b'>' | b'/' | b'\n' | b'\t' | b'\r')) {
            return Some(at);
        }
        from = at + open.len();
    }
    None
}

struct MdFrame {
    tag: &'static str,
    buf: String,
    href: String,
    rows: Vec<Vec<String>>,
    row: Vec<String>,
}

fn md_frame(tag: &'static str) -> MdFrame {
    MdFrame { tag, buf: String::new(), href: String::new(), rows: vec![], row: vec![] }
}

/// End the current line, or the paragraph (`n` = 2), unless at the start already.
fn md_break(buf: &mut String, n: usize) {
    while buf.ends_with(' ') {
        buf.pop();
    }
    if buf.is_empty() {
        return;
    }
    let have = buf.len() - buf.trim_end_matches('\n').len();
    for _ in have..n {
        buf.push('\n');
    }
}

fn md_text(buf: &mut String, text: &str, pre: bool) {
    if pre {
        buf.push_str(text);
        return;
    }
    let at_start = buf.is_empty() || buf.ends_with('\n');
    let mut last_space = at_start || buf.ends_with(' ');
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !last_space {
                buf.push(' ');
                last_space = true;
            }
        } else {
            // Characters that would start Markdown by accident are escaped.
            if matches!(ch, '*' | '_' | '`' | '[' | ']' | '\\') {
                buf.push('\\');
            }
            buf.push(ch);
            last_space = false;
        }
    }
}

fn md_convert(html: &str, base: &str) -> String {
    const SKIP: &[&str] = &["script", "style", "noscript", "svg", "nav", "footer", "head", "aside", "form", "button", "select", "template", "iframe", "object"];
    let base = reqwest::Url::parse(base).ok();
    let lower = html.to_ascii_lowercase();
    let mut st: Vec<MdFrame> = vec![md_frame("")];
    let mut lists: Vec<(bool, usize)> = vec![];
    let mut pre = 0usize;
    let mut i = 0;
    let bytes = html.as_bytes();
    while i < bytes.len() {
        if bytes[i] != b'<' {
            let next = html[i..].find('<').map(|p| i + p).unwrap_or(html.len());
            let text = decode_entities(&html[i..next]);
            let top = st.last_mut().expect("root frame");
            md_text(&mut top.buf, &text, pre > 0);
            i = next;
            continue;
        }
        if lower[i..].starts_with("<!--") {
            i = lower[i..].find("-->").map(|p| i + p + 3).unwrap_or(bytes.len());
            continue;
        }
        let end = match html[i..].find('>') {
            Some(p) => i + p,
            None => break,
        };
        let raw = &html[i + 1..end];
        let closing = raw.starts_with('/');
        let name: String = raw.trim_start_matches('/').chars().take_while(|c| c.is_ascii_alphanumeric()).collect::<String>().to_ascii_lowercase();
        i = end + 1;
        if !closing && let Some(skip) = SKIP.iter().find(|s| **s == name) {
            let close = format!("</{skip}>");
            i = lower[i..].find(&close).map(|p| i + p + close.len()).unwrap_or(bytes.len());
            continue;
        }
        let top = st.last_mut().expect("root frame");
        match (name.as_str(), closing) {
            ("br", _) => {
                if pre > 0 { top.buf.push('\n') } else { md_break(&mut top.buf, 1) }
            }
            ("hr", false) => {
                md_break(&mut top.buf, 2);
                top.buf.push_str("---\n\n");
            }
            ("p" | "div" | "section" | "article" | "main" | "header" | "figure" | "figcaption" | "dl" | "dt" | "dd" | "address" | "details" | "summary", _) => md_break(&mut top.buf, 2),
            (h @ ("h1" | "h2" | "h3" | "h4" | "h5" | "h6"), false) => {
                md_break(&mut top.buf, 2);
                let n = h[1..].parse::<usize>().unwrap_or(2);
                top.buf.push_str(&"#".repeat(n));
                top.buf.push(' ');
            }
            ("h1" | "h2" | "h3" | "h4" | "h5" | "h6", true) => md_break(&mut top.buf, 2),
            (l @ ("ul" | "ol"), false) => {
                md_break(&mut top.buf, if lists.is_empty() { 2 } else { 1 });
                lists.push((l == "ol", 0));
            }
            ("ul" | "ol", true) => {
                lists.pop();
                md_break(&mut top.buf, if lists.is_empty() { 2 } else { 1 });
            }
            ("li", false) => {
                md_break(&mut top.buf, 1);
                let depth = lists.len().max(1);
                top.buf.push_str(&"  ".repeat(depth - 1));
                match lists.last_mut() {
                    Some((true, k)) => {
                        *k += 1;
                        top.buf.push_str(&format!("{k}. "));
                    }
                    _ => top.buf.push_str("- "),
                }
            }
            ("li", true) => md_break(&mut top.buf, 1),
            ("blockquote", false) => st.push(md_frame("blockquote")),
            ("pre", false) => {
                pre += 1;
                st.push(md_frame("pre"));
            }
            ("strong" | "b", false) => st.push(md_frame("strong")),
            ("em" | "i", false) => st.push(md_frame("em")),
            ("code", false) if pre == 0 => st.push(md_frame("code")),
            ("a", false) => {
                let href = attr(raw, "href").unwrap_or_default();
                let href = decode_entities(href.trim());
                let joined = match &base {
                    Some(b) => b.join(&href).ok(),
                    None => reqwest::Url::parse(&href).ok(),
                };
                let mut f = md_frame("a");
                f.href = joined.filter(|u| matches!(u.scheme(), "http" | "https")).map(|u| u.to_string()).unwrap_or_default();
                st.push(f);
            }
            ("table", false) => st.push(md_frame("table")),
            ("td" | "th", false) => st.push(md_frame("cell")),
            ("tr", true) => {
                // A row ends: cells still open are closed first.
                while st.last().is_some_and(|f| f.tag == "cell") {
                    close_frame(&mut st);
                }
                if let Some(t) = st.iter_mut().rev().find(|f| f.tag == "table") {
                    let row = std::mem::take(&mut t.row);
                    if !row.is_empty() {
                        t.rows.push(row);
                    }
                }
            }
            (n @ ("blockquote" | "pre" | "strong" | "b" | "em" | "i" | "code" | "a" | "table" | "td" | "th"), true) => {
                let want = match n {
                    "b" => "strong",
                    "i" => "em",
                    "td" | "th" => "cell",
                    other => other,
                };
                // Close up to the matching frame; a stray closing tag is ignored.
                if st.iter().skip(1).any(|f| f.tag == want) {
                    while let Some(f) = st.last() {
                        let done = f.tag == want;
                        if f.tag == "pre" {
                            pre = pre.saturating_sub(1);
                        }
                        close_frame(&mut st);
                        if done {
                            break;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    while st.len() > 1 {
        close_frame(&mut st);
    }
    let out = st.pop().map(|f| f.buf).unwrap_or_default();
    // Tidy: no trailing spaces, at most one blank line in a row.
    let mut tidy = String::with_capacity(out.len());
    let mut blank = 0;
    for line in out.lines() {
        let line = line.trim_end();
        if line.trim().is_empty() {
            blank += 1;
            continue;
        }
        if !tidy.is_empty() {
            tidy.push_str(if blank > 0 { "\n\n" } else { "\n" });
        }
        blank = 0;
        tidy.push_str(line);
    }
    tidy
}

/// Close the innermost frame, writing what it holds into the one around it.
fn close_frame(st: &mut Vec<MdFrame>) {
    let Some(f) = st.pop() else { return };
    let Some(parent) = st.last_mut() else { return };
    let inner = f.buf.trim().to_string();
    let one_line = || inner.split_whitespace().collect::<Vec<_>>().join(" ");
    match f.tag {
        "strong" | "em" | "code" if inner.is_empty() => {}
        "strong" => md_inline(&mut parent.buf, &format!("**{}**", one_line())),
        "em" => md_inline(&mut parent.buf, &format!("*{}*", one_line())),
        "code" => md_inline(&mut parent.buf, &format!("`{}`", one_line().replace("\\`", "'").replace('`', "'"))),
        "a" => {
            let text = one_line();
            if text.is_empty() {
            } else if f.href.is_empty() {
                md_inline(&mut parent.buf, &text);
            } else {
                md_inline(&mut parent.buf, &format!("[{text}]({})", f.href.replace(' ', "%20").replace(')', "%29")));
            }
        }
        "blockquote" if !inner.is_empty() => {
            md_break(&mut parent.buf, 2);
            for line in inner.lines() {
                parent.buf.push_str(if line.trim().is_empty() { ">" } else { "> " });
                parent.buf.push_str(line.trim_end());
                parent.buf.push('\n');
            }
            parent.buf.push('\n');
        }
        "pre" if !f.buf.trim().is_empty() => {
            md_break(&mut parent.buf, 2);
            parent.buf.push_str("```\n");
            parent.buf.push_str(f.buf.trim_matches('\n'));
            parent.buf.push_str("\n```\n\n");
        }
        "cell" => {
            if let Some(t) = st.iter_mut().rev().find(|x| x.tag == "table") {
                t.row.push(one_line().replace('|', "\\|"));
            }
        }
        "table" => {
            let mut rows = f.rows;
            if !f.row.is_empty() {
                rows.push(f.row);
            }
            let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
            if cols == 0 {
                md_inline(&mut parent.buf, &inner);
                return;
            }
            md_break(&mut parent.buf, 2);
            for (k, r) in rows.iter().enumerate() {
                let cells: Vec<&str> = (0..cols).map(|c| r.get(c).map(String::as_str).unwrap_or("")).collect();
                parent.buf.push_str(&format!("| {} |\n", cells.join(" | ")));
                if k == 0 {
                    parent.buf.push_str(&format!("|{}\n", " --- |".repeat(cols)));
                }
            }
            parent.buf.push('\n');
        }
        _ => md_inline(&mut parent.buf, &inner),
    }
}

/// An inline piece, written as is: the spaces around it are the HTML's own.
fn md_inline(buf: &mut String, s: &str) {
    buf.push_str(s);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn article_html_becomes_markdown() {
        let html = r#"<html><head><title>T</title><style>p{}</style></head><body><nav><a href="/">Home</a></nav>
<article><h1>Ledger confirms a flaw</h1><p>Ledger said on <b>Tuesday</b> that older apps are
affected, see <a href="/advisory?id=1">the advisory</a> and <a href="javascript:x()">this</a>.</p>
<ul><li>Update to <code>2.6.0</code></li><li>Move funds<ul><li>if exposed</li></ul></li></ul>
<ol><li>One</li><li>Two</li></ol>
<blockquote><p>We fixed it weeks ago.</p></blockquote>
<table><tr><th>Bloc</th><th>Outlet</th></tr><tr><td>Russia</td><td>Kakeru | x</td></tr></table>
<p>snake_case and 2*3 stay text.<br>New line.</p><script>bad()</script></article>
<footer>© Example</footer></body></html>"#;
        let md = html_to_markdown(html, "https://news.example/2026/a.html");
        let want = "# Ledger confirms a flaw\n\nLedger said on **Tuesday** that older apps are affected, see [the advisory](https://news.example/advisory?id=1) and this.\n\n- Update to `2.6.0`\n- Move funds\n  - if exposed\n\n1. One\n2. Two\n\n> We fixed it weeks ago.\n\n| Bloc | Outlet |\n| --- | --- |\n| Russia | Kakeru \\| x |\n\nsnake\\_case and 2\\*3 stay text.\nNew line.";
        assert_eq!(md, want);
        assert!(!md.contains("Home") && !md.contains("Example") && !md.contains("bad"));
        // Without an article element, the whole body; a relative link with no base is dropped.
        assert_eq!(html_to_markdown("<p>A <a href=\"/x\">b</a> <i>c</i></p><p>d</p>", ""), "A b *c*\n\nd");
    }

    #[test]
    fn entities_near_multibyte_text() {
        // An '&' with a multi-byte character across byte 12 used to panic
        // (seen in production on a French page).
        assert_eq!(decode_entities("&amp ça français"), "&amp ça français");
        assert_eq!(decode_entities("a & façonnée ç"), "a & façonnée ç");
        assert_eq!(decode_entities("&eacute;té &amp; ç"), "&eacute;té & ç");
        assert_eq!(decode_entities("日本&語の記事です&#233;"), "日本&語の記事です\u{e9}");
        assert_eq!(html_to_text("<p>Le & ça, très bien</p>"), "Le & ça, très bien");
    }

    #[test]
    fn html_text() {
        let t = html_to_text(
            "<html><head><title>x</title></head><body><script>var a=1</script><p>Hello&nbsp;<b>world</b> &#233;</p>\n<style>p{}</style>ok</body>",
        );
        assert_eq!(t, "Hello world é ok");
    }

    #[test]
    fn page_metadata() {
        let p = parse_page(
            "https://www.example.org/a",
            r#"<html lang="fr-FR"><head><meta property="og:title" content="Le titre &amp; plus"><meta name="description" content="Résumé"><meta property="og:site_name" content="Exemple"></head><body>Texte</body></html>"#,
            100,
        );
        assert_eq!(p.title, "Le titre & plus");
        assert_eq!(p.site, "Exemple");
        assert_eq!(p.description, "Résumé");
        assert_eq!(p.lang, "fr");
        assert_eq!(p.text, "Texte");
    }
}
