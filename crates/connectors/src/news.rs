//! RSS 2.0 and Atom feeds over HTTP with conditional GET. Entries come out as plain
//! text with a bounded snippet; the article text itself is not kept.
//!
//! Errors never quote a feed's content or address: a private feed's URL may hold a key.

use std::time::Duration;

use chrono::{DateTime, Utc};
use lios_connector_sdk::{ConnectorError, ErrorKind};
use reqwest::header::{ETAG, IF_MODIFIED_SINCE, IF_NONE_MATCH, LAST_MODIFIED};
use reqwest::{StatusCode, Url};

pub const SNIPPET_CHARS: usize = 300;
const TITLE_CHARS: usize = 300;
/// Identifiers longer than this are cut; they are only compared.
const KEY_CHARS: usize = 1000;
const TIMEOUT: Duration = Duration::from_secs(20);
const MAX_BYTES: usize = 10 * 1024 * 1024;
/// All entries of a feed count for the first-run baseline, up to this many.
const MAX_ENTRIES: usize = 5000;
/// Only this much of an entry's HTML is looked at for the snippet.
const MAX_HTML_CHARS: usize = 20_000;

#[derive(Debug, Clone, PartialEq)]
pub struct FeedEntry {
    pub guid: Option<String>,
    pub url: String,
    pub title: String,
    pub published: Option<DateTime<Utc>>,
    pub snippet: String,
}

#[derive(Debug, Default)]
pub struct FeedDocument {
    /// In the feed's own order.
    pub entries: Vec<FeedEntry>,
    /// Entries without a title or a web link.
    pub invalid: usize,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

#[derive(Debug)]
pub enum Fetched {
    NotModified,
    Document(FeedDocument),
}

fn failed(kind: ErrorKind, message: &str) -> ConnectorError {
    ConnectorError::new(kind, None, message)
}

pub async fn fetch(
    http: &reqwest::Client,
    url: &str,
    etag: Option<&str>,
    last_modified: Option<&str>,
) -> Result<Fetched, ConnectorError> {
    let mut request = http.get(url).timeout(TIMEOUT).header(
        reqwest::header::ACCEPT,
        "application/rss+xml, application/atom+xml, application/xml;q=0.9, */*;q=0.8",
    );
    if let Some(etag) = etag {
        request = request.header(IF_NONE_MATCH, etag);
    }
    if let Some(since) = last_modified {
        request = request.header(IF_MODIFIED_SINCE, since);
    }
    let mut response = request.send().await.map_err(|e| {
        if e.is_timeout() {
            ConnectorError::network("the feed did not answer in time")
        } else {
            ConnectorError::network("the feed could not be reached")
        }
    })?;
    if response.status() == StatusCode::NOT_MODIFIED {
        return Ok(Fetched::NotModified);
    }
    if !response.status().is_success() {
        return Err(ConnectorError::http(response.status().as_u16(), "feed"));
    }
    let header = |name| {
        response
            .headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    let (etag, last_modified) = (header(ETAG), header(LAST_MODIFIED));
    let base = response.url().to_string();
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| ConnectorError::network("the feed broke off"))?
    {
        if body.len() + chunk.len() > MAX_BYTES {
            return Err(failed(ErrorKind::Parse, "the feed is too large"));
        }
        body.extend_from_slice(&chunk);
    }
    let mut document = parse(&body, &base)?;
    document.etag = etag;
    document.last_modified = last_modified;
    Ok(Fetched::Document(document))
}

pub fn parse(body: &[u8], base: &str) -> Result<FeedDocument, ConnectorError> {
    let feed = feed_rs::parser::Builder::new()
        .base_uri(Some(base))
        // Without a GUID an entry is known by its address only.
        .id_generator(|_, _, _| String::new())
        .build()
        .parse(body)
        .map_err(|_| failed(ErrorKind::Parse, "not a readable RSS or Atom feed"))?;
    let mut document = FeedDocument::default();
    for entry in feed.entries.into_iter().take(MAX_ENTRIES) {
        let title = entry
            .title
            .map(|t| plain_text(&t.content, TITLE_CHARS))
            .unwrap_or_default();
        let link = entry
            .links
            .iter()
            .find(|l| l.rel.as_deref() == Some("alternate"))
            .or_else(|| entry.links.iter().find(|l| l.rel.is_none()))
            .map(|l| l.href.trim().to_string())
            .filter(|href| canonical_url(href).is_some());
        let (Some(url), false) = (link, title.is_empty()) else {
            document.invalid += 1;
            continue;
        };
        let guid: String = entry.id.trim().chars().take(KEY_CHARS).collect();
        let html = entry
            .summary
            .map(|t| t.content)
            .or_else(|| entry.content.and_then(|c| c.body))
            .unwrap_or_default();
        document.entries.push(FeedEntry {
            guid: (!guid.is_empty()).then_some(guid),
            url,
            title,
            published: entry.published.or(entry.updated),
            snippet: plain_text(&html, SNIPPET_CHARS),
        });
    }
    Ok(document)
}

/// The form in which two links to the same article are equal: no fragment, no tracking
/// parameters, `http` and `https` alike. `None` for anything but a web address.
pub fn canonical_url(url: &str) -> Option<String> {
    let mut url = Url::parse(url.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = url.host_str()?.to_string();
    url.set_fragment(None);
    let kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| {
            !(k.starts_with("utm_") || matches!(k.as_ref(), "fbclid" | "gclid" | "mc_cid"))
        })
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if kept.is_empty() {
        url.set_query(None);
    } else {
        url.query_pairs_mut().clear().extend_pairs(kept);
    }
    let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
    let query = url.query().map(|q| format!("?{q}")).unwrap_or_default();
    let path = url.path().trim_end_matches('/');
    Some(
        format!("{host}{port}{path}{query}")
            .chars()
            .take(KEY_CHARS)
            .collect(),
    )
}

/// HTML to one line of plain text of at most `max` characters.
pub fn plain_text(html: &str, max: usize) -> String {
    let html: String = html.chars().take(MAX_HTML_CHARS).collect();
    let mut text = String::new();
    let mut rest = html.as_str();
    while let Some(start) = rest.find('<') {
        text.push_str(&rest[..start]);
        let tag = &rest[start..];
        // A '<' that does not open a tag is text, as in "a < b".
        let opens =
            tag[1..].starts_with(|c: char| c.is_ascii_alphabetic() || matches!(c, '/' | '!' | '?'));
        if !opens {
            text.push('<');
            rest = &tag[1..];
            continue;
        }
        let name: String = tag[1..]
            .chars()
            .take_while(char::is_ascii_alphanumeric)
            .collect::<String>()
            .to_ascii_lowercase();
        let end = if tag.starts_with("<!--") {
            tag.find("-->").map(|i| i + 3)
        } else if matches!(name.as_str(), "script" | "style") {
            // Their content is not text either.
            let close = format!("</{name}");
            tag.to_ascii_lowercase()
                .find(&close)
                .and_then(|i| tag[i..].find('>').map(|j| i + j + 1))
        } else {
            tag.find('>').map(|i| i + 1)
        };
        // Inline tags do not split words.
        if !matches!(
            name.as_str(),
            "a" | "b" | "i" | "em" | "strong" | "span" | "code" | "sup" | "sub"
        ) && !matches!(
            tag.get(..4),
            Some("</a>" | "</b>" | "</i>" | "</em" | "</st" | "</sp" | "</co" | "</su")
        ) {
            text.push(' ');
        }
        rest = end.map_or("", |end| &tag[end..]);
    }
    text.push_str(rest);
    let decoded = decode_entities(&text);
    let words: Vec<&str> = decoded
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|w| !w.is_empty())
        .collect();
    words.join(" ").chars().take(max).collect()
}

fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let decoded = rest
            .find(';')
            .filter(|end| *end <= 10)
            .and_then(|end| Some((entity(&rest[1..end])?, end)));
        match decoded {
            Some((c, end)) => {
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

fn entity(name: &str) -> Option<char> {
    if let Some(number) = name.strip_prefix('#') {
        let code = match number.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16).ok()?,
            None => number.parse().ok()?,
        };
        return char::from_u32(code);
    }
    Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => ' ',
        "ndash" => '–',
        "mdash" => '—',
        "hellip" => '…',
        "lsquo" => '‘',
        "rsquo" => '’',
        "ldquo" => '“',
        "rdquo" => '”',
        "auml" => 'ä',
        "ouml" => 'ö',
        "uuml" => 'ü',
        "Auml" => 'Ä',
        "Ouml" => 'Ö',
        "Uuml" => 'Ü',
        "szlig" => 'ß',
        "euro" => '€',
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_html() {
        assert_eq!(
            plain_text(
                "<p>A <b>bold</b>ly&nbsp;written &amp; <script>x()</script>safe<br/>line, 1 < 2 &#x263a;</p><!-- no -->",
                100
            ),
            "A boldly written & safe line, 1 < 2 ☺"
        );
        assert_eq!(plain_text(&"ü".repeat(50), 10).chars().count(), 10);
        assert_eq!(plain_text("open <a href='x", 100), "open");
    }

    #[test]
    fn canonical_urls_ignore_tracking() {
        let same = canonical_url("https://News.example/post/?utm_source=x#top");
        assert_eq!(same, canonical_url("http://news.example/post"));
        assert_ne!(same, canonical_url("http://news.example/post?id=2"));
        assert_eq!(canonical_url("javascript:alert(1)"), None);
    }

    #[test]
    fn reads_rss_and_atom_and_skips_broken_entries() {
        let rss = br#"<?xml version="1.0"?><rss version="2.0"><channel><title>t</title>
            <item><guid isPermaLink="false">a1</guid><title>One &amp; two</title>
              <link>https://feed.example/one</link><description>&lt;p&gt;Body&lt;/p&gt;</description>
              <pubDate>Mon, 02 Mar 2026 10:00:00 GMT</pubDate></item>
            <item><title>No link</title></item>
            <item><link>https://feed.example/untitled</link></item>
            <item><title>No guid</title><link>/two</link><pubDate>not a date</pubDate></item>
            </channel></rss>"#;
        let document = parse(rss, "https://feed.example/rss").unwrap();
        assert_eq!(document.invalid, 2);
        assert_eq!(document.entries[0].title, "One & two");
        assert_eq!(document.entries[0].snippet, "Body");
        assert_eq!(document.entries[0].guid.as_deref(), Some("a1"));
        assert!(document.entries[0].published.is_some());
        assert_eq!(document.entries[1].guid, None);
        assert_eq!(document.entries[1].url, "https://feed.example/two");

        let atom = br#"<feed xmlns="http://www.w3.org/2005/Atom"><title>t</title><id>f</id>
            <entry><id>urn:x:1</id><title type="html">&lt;em&gt;Hi&lt;/em&gt;</title>
              <link rel="self" href="https://feed.example/api/1"/>
              <link rel="alternate" href="https://feed.example/1"/>
              <updated>2026-03-02T10:00:00Z</updated><content type="html">&lt;p&gt;Text&lt;/p&gt;</content>
            </entry></feed>"#;
        let document = parse(atom, "https://feed.example/atom").unwrap();
        assert_eq!(document.entries[0].title, "Hi");
        assert_eq!(document.entries[0].url, "https://feed.example/1");
        assert_eq!(document.entries[0].snippet, "Text");

        assert!(parse(b"<html><body>Not a feed</body></html>", "https://x.example").is_err());
    }
}
