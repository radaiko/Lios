//! CalDAV (RFC 4791), read only: find the account's calendars and ask each for the events
//! of a window. Series are written out here, as servers differ in doing it.
//!
//! The password goes only to the configured server, and over HTTPS to sibling hosts of
//! it, which iCloud redirects to.

use std::collections::HashSet;
use std::time::Duration;

use chrono_tz::Tz;
use lios_connector_sdk::{ConnectorError, ErrorKind};
use reqwest::{Method, StatusCode, Url};
use roxmltree::{Document, Node};

use crate::calendar::{clip, read_ics, CalendarEvent, Read, Window};

const TIMEOUT: Duration = Duration::from_secs(30);
const MAX_BYTES: usize = 10 * 1024 * 1024;
const MAX_REDIRECTS: usize = 4;
const MAX_CALENDARS: usize = 40;
const DAV: &str = "DAV:";
const CALDAV: &str = "urn:ietf:params:xml:ns:caldav";

/// No `Debug`: it holds the password.
#[derive(Clone, PartialEq, Eq)]
pub struct CalDavEndpoint {
    url: Url,
    username: String,
    password: String,
}

impl CalDavEndpoint {
    pub fn new(
        url: Option<String>,
        username: Option<String>,
        password: Option<String>,
    ) -> Option<Self> {
        let url = Url::parse(url?.trim()).ok()?;
        let username = username?;
        let password = password?;
        (matches!(url.scheme(), "http" | "https") && !username.is_empty() && !password.is_empty())
            .then_some(Self {
                url,
                username,
                password,
            })
    }
}

/// Redirects are followed by hand, so that the client must not follow them itself.
pub fn client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .user_agent("lios-server/0.1")
        .redirect(reqwest::redirect::Policy::none())
        .timeout(TIMEOUT)
        .build()
}

fn failed(kind: ErrorKind, message: &str) -> ConnectorError {
    ConnectorError::new(kind, None, message)
}

/// Whether the password may go to `to`.
fn trusted(base: &Url, to: &Url) -> bool {
    if base.origin() == to.origin() {
        return true;
    }
    // The domain someone registered: `co.uk` or `github.io` are shared by strangers.
    let owner = |url: &Url| url.domain().and_then(psl::domain_str).map(str::to_string);
    base.scheme() == "https"
        && to.scheme() == "https"
        && owner(base).is_some()
        && owner(base) == owner(to)
}

struct Dav<'a> {
    http: &'a reqwest::Client,
    endpoint: &'a CalDavEndpoint,
}

impl Dav<'_> {
    /// The answer's XML and the address that gave it.
    async fn send(
        &self,
        method: &'static str,
        url: Url,
        depth: &'static str,
        body: String,
    ) -> Result<(String, Url), ConnectorError> {
        let method = Method::from_bytes(method.as_bytes()).expect("valid method");
        let mut url = url;
        for _ in 0..=MAX_REDIRECTS {
            if !trusted(&self.endpoint.url, &url) {
                return Err(failed(
                    ErrorKind::Parse,
                    "the calendar server points to another host",
                ));
            }
            let mut response = self
                .http
                .request(method.clone(), url.clone())
                .basic_auth(&self.endpoint.username, Some(&self.endpoint.password))
                .header("Depth", depth)
                .header("Content-Type", "application/xml; charset=utf-8")
                .body(body.clone())
                .send()
                .await
                .map_err(|_| ConnectorError::network("the calendar server could not be reached"))?;
            let status = response.status();
            if status.is_redirection() {
                url = response
                    .headers()
                    .get("location")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| url.join(v).ok())
                    .ok_or_else(|| failed(ErrorKind::Parse, "a redirect leads nowhere"))?;
                continue;
            }
            if status != StatusCode::MULTI_STATUS {
                return Err(ConnectorError::http(status.as_u16(), "calendar server"));
            }
            let mut data = Vec::new();
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|_| ConnectorError::network("the calendar server broke off"))?
            {
                if data.len() + chunk.len() > MAX_BYTES {
                    return Err(failed(ErrorKind::Parse, "the calendar answer is too large"));
                }
                data.extend_from_slice(&chunk);
            }
            let text = String::from_utf8(data)
                .map_err(|_| failed(ErrorKind::Parse, "the calendar answer is not text"))?;
            return Ok((text, url));
        }
        Err(failed(ErrorKind::Parse, "too many redirects"))
    }
}

fn xml(text: &str) -> Result<Document<'_>, ConnectorError> {
    Document::parse(text).map_err(|_| failed(ErrorKind::Parse, "the answer is not XML"))
}

fn child<'a, 'i>(node: Node<'a, 'i>, ns: &str, name: &str) -> Option<Node<'a, 'i>> {
    node.descendants().find(|n| n.has_tag_name((ns, name)))
}

fn href(node: Node, ns: &str, name: &str, base: &Url) -> Option<Url> {
    let href = child(child(node, ns, name)?, DAV, "href")?.text()?;
    base.join(href.trim()).ok()
}

struct Calendar {
    url: Url,
    name: String,
}

/// The calendars that can hold events.
fn calendars(document: &Document, base: &Url) -> Vec<Calendar> {
    document
        .descendants()
        .filter(|n| n.has_tag_name((DAV, "response")))
        .filter_map(|response| {
            let kind = child(response, DAV, "resourcetype")?;
            child(kind, CALDAV, "calendar")?;
            // A calendar that names its components and leaves events out holds tasks.
            if let Some(set) = child(response, CALDAV, "supported-calendar-component-set") {
                if !set
                    .children()
                    .any(|c| c.attribute("name") == Some("VEVENT"))
                {
                    return None;
                }
            }
            let url = base
                .join(child(response, DAV, "href")?.text()?.trim())
                .ok()?;
            let name = child(response, DAV, "displayname")
                .and_then(|n| n.text())
                .map(clip)
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| "Calendar".to_string());
            Some(Calendar { url, name })
        })
        .collect()
}

fn propfind(props: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <d:propfind xmlns:d=\"DAV:\" xmlns:c=\"{CALDAV}\"><d:prop>{props}</d:prop></d:propfind>"
    )
}

async fn discover(dav: &Dav<'_>) -> Result<Vec<Calendar>, ConnectorError> {
    let principal_query = propfind("<d:current-user-principal/>");
    let start = dav.endpoint.url.clone();
    let first = dav
        .send("PROPFIND", start.clone(), "0", principal_query.clone())
        .await;
    let (text, url) = match first {
        // A bare host name usually points to the service from here (RFC 6764).
        Err(e) if start.path() == "/" && !matches!(e.status, Some(401 | 403)) => {
            let known = start.join("/.well-known/caldav").expect("valid path");
            dav.send("PROPFIND", known, "0", principal_query)
                .await
                .map_err(|_| e)?
        }
        other => other?,
    };
    let principal = href(xml(&text)?.root(), DAV, "current-user-principal", &url)
        .ok_or_else(|| failed(ErrorKind::Parse, "the server names no user; check the URL"))?;
    let (text, url) = dav
        .send(
            "PROPFIND",
            principal,
            "0",
            propfind("<c:calendar-home-set/>"),
        )
        .await?;
    let home = href(xml(&text)?.root(), CALDAV, "calendar-home-set", &url)
        .ok_or_else(|| failed(ErrorKind::Parse, "the server names no calendar home"))?;
    let (text, url) = dav
        .send(
            "PROPFIND",
            home,
            "1",
            propfind("<d:resourcetype/><d:displayname/><c:supported-calendar-component-set/>"),
        )
        .await?;
    let mut found = calendars(&xml(&text)?, &url);
    found.truncate(MAX_CALENDARS);
    Ok(found)
}

pub struct Fetched {
    pub events: Vec<CalendarEvent>,
    /// Calendars that could not be read; their events are unknown, not gone.
    pub unread: Vec<String>,
    /// Those of them whose name no other calendar has, so earlier events can be told apart.
    pub keep: Vec<String>,
    /// Entries that could not be read in calendars that could.
    pub unreadable: usize,
}

/// Every event of every calendar in the window. A calendar that cannot be read is named;
/// the fetch fails when none can.
pub async fn fetch(
    http: &reqwest::Client,
    endpoint: &CalDavEndpoint,
    window: Window,
    local: Tz,
) -> Result<Fetched, ConnectorError> {
    let dav = Dav { http, endpoint };
    let stamp = "%Y%m%dT%H%M%SZ";
    // A day wider on both sides: whole-day events have no zone.
    let from = (window.from - chrono::Duration::days(1)).format(stamp);
    let to = (window.to + chrono::Duration::days(1)).format(stamp);
    let report = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <c:calendar-query xmlns:d=\"DAV:\" xmlns:c=\"{CALDAV}\">\
         <d:prop><c:calendar-data/></d:prop>\
         <c:filter><c:comp-filter name=\"VCALENDAR\"><c:comp-filter name=\"VEVENT\">\
         <c:time-range start=\"{from}\" end=\"{to}\"/>\
         </c:comp-filter></c:comp-filter></c:filter></c:calendar-query>"
    );
    let calendars = discover(&dav).await?;
    let total = calendars.len();
    let mut events = Vec::new();
    let mut unreadable = 0;
    let mut unread = Vec::new();
    let mut names = HashSet::new();
    let mut error = None;
    for calendar in calendars {
        match read(&dav, &calendar, report.clone(), window, local).await {
            Ok(found) => {
                events.extend(found.events);
                unreadable += found.unreadable;
                names.insert(calendar.name);
            }
            Err(e) => {
                unread.push(calendar.name);
                error = Some(e);
            }
        }
    }
    let keep = unread
        .iter()
        .filter(|name| !names.contains(*name))
        .cloned()
        .collect();
    match error {
        Some(e) if unread.len() == total => Err(e),
        _ => Ok(Fetched {
            events,
            unread,
            keep,
            unreadable,
        }),
    }
}

async fn read(
    dav: &Dav<'_>,
    calendar: &Calendar,
    report: String,
    window: Window,
    local: Tz,
) -> Result<Read, ConnectorError> {
    let (text, _) = dav
        .send("REPORT", calendar.url.clone(), "1", report)
        .await?;
    let mut found = Read::default();
    for data in xml(&text)?
        .descendants()
        .filter(|n| n.has_tag_name((CALDAV, "calendar-data")))
        .filter_map(|n| n.text())
    {
        let entry = read_ics(data, &calendar.name, window, local);
        found.events.extend(entry.events);
        found.unreadable += entry.unreadable;
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_password_stays_with_the_server() {
        let url = |u: &str| Url::parse(u).unwrap();
        let base = url("https://caldav.cloud.example/");
        assert!(trusted(&base, &url("https://caldav.cloud.example/x")));
        assert!(trusted(&base, &url("https://p12.cloud.example/x")));
        assert!(!trusted(&base, &url("http://p12.cloud.example/x")));
        assert!(!trusted(&base, &url("https://cloud.other.example.org/x")));
        let shared = url("https://calendar.example.co.uk/");
        assert!(!trusted(&shared, &url("https://stranger.co.uk/")));
        let pages = url("https://one.github.io/");
        assert!(!trusted(&pages, &url("https://two.github.io/")));
        let local = url("http://192.168.1.5:5232/");
        assert!(trusted(&local, &url("http://192.168.1.5:5232/u/")));
        assert!(!trusted(&local, &url("http://192.168.1.6:5232/u/")));
    }
}
