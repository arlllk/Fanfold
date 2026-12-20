//! [`PageWatcher`] for Wattpad, which sends no update notifications: a look is one request
//! to Wattpad's public story API (the one FanFicFare's Wattpad adapter reads too), asking
//! only for the fields that tell a new chapter apart. No login, no download.
//!
//! `modifyDate` is not asked for: Wattpad moves it for edits that bring no chapter.

use std::time::Duration;

use async_trait::async_trait;
use fanfold_app::{error::LookError, ports::PageWatcher};
use fanfold_domain::{Timestamp, site::SiteRef, source::Source, watch::PageState};
use serde::Deserialize;
use tokio::{sync::Mutex, time::Instant};

/// Where Wattpad's API is.
pub const WATTPAD: &str = "https://www.wattpad.com";

/// The fields a look asks for.
const FIELDS: &str = "id,numParts,completed,deleted,lastPublishedPart(createDate)";

/// Least time between two requests, so a round of looks is gentle on Wattpad.
pub const MIN_INTERVAL: Duration = Duration::from_secs(2);

/// Sent with every look: Wattpad refuses requests without a User-Agent (HTTP 403).
pub const USER_AGENT: &str = "Fanfold (update check)";

/// Wattpad's `error_code` for a story it does not have.
const STORY_NOT_FOUND: u32 = 1017;

/// Looks at Wattpad stories.
#[derive(Debug)]
pub struct WattpadPages {
    client: reqwest::Client,
    base: String,
    min_interval: Duration,
    last_request: Mutex<Option<Instant>>,
}

impl WattpadPages {
    /// Looks through `client` (which sets the timeout) at the API under `base`
    /// ([`WATTPAD`], or a test server).
    #[must_use]
    pub fn new(client: reqwest::Client, base: impl Into<String>) -> Self {
        Self {
            client,
            base: base.into().trim_end_matches('/').to_owned(),
            min_interval: MIN_INTERVAL,
            last_request: Mutex::new(None),
        }
    }

    /// Wait at least `interval` between requests (default [`MIN_INTERVAL`]).
    #[must_use]
    pub const fn with_min_interval(mut self, interval: Duration) -> Self {
        self.min_interval = interval;
        self
    }

    /// Wait until the next request may go; requests are made one at a time.
    async fn pace(&self) -> tokio::sync::MutexGuard<'_, Option<Instant>> {
        let mut last = self.last_request.lock().await;
        if let Some(at) = *last {
            tokio::time::sleep_until(at + self.min_interval).await;
        }
        *last = Some(Instant::now());
        last
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Story {
    num_parts: u32,
    #[serde(default)]
    completed: bool,
    #[serde(default)]
    deleted: bool,
    last_published_part: Option<Part>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Part {
    create_date: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ApiError {
    error_code: Option<u32>,
}

/// What Wattpad's answer (`status`, `body`) says about the story.
fn read_answer(status: u16, body: &[u8]) -> Result<PageState, LookError> {
    if status == 404
        || (status == 400
            && serde_json::from_slice::<ApiError>(body)
                .is_ok_and(|e| e.error_code == Some(STORY_NOT_FOUND)))
    {
        return Err(LookError::Gone);
    }
    if status != 200 {
        return Err(LookError::Unavailable(format!(
            "Wattpad answered HTTP {status}"
        )));
    }
    let story: Story = serde_json::from_slice(body).map_err(|e| {
        LookError::Unavailable(format!("Wattpad's answer is not a story as expected: {e}"))
    })?;
    if story.deleted {
        return Err(LookError::Gone);
    }
    let last_published = story
        .last_published_part
        .and_then(|p| p.create_date)
        .and_then(|date| date.parse::<Timestamp>().ok());
    Ok(PageState {
        chapters: story.num_parts,
        last_published,
        complete: story.completed,
    })
}

#[async_trait]
impl PageWatcher for WattpadPages {
    fn watches(&self, site: SiteRef) -> bool {
        site == SiteRef::WATTPAD
    }

    async fn look(&self, source: &Source) -> Result<PageState, LookError> {
        if source.site() != SiteRef::WATTPAD {
            return Err(LookError::Unavailable(format!(
                "{source} is not on Wattpad"
            )));
        }
        let url = format!(
            "{}/api/v3/stories/{}?fields={FIELDS}",
            self.base,
            source.site_id()
        );
        let _turn = self.pace().await;
        let response = self
            .client
            .get(&url)
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .send()
            .await
            .map_err(|e| {
                LookError::Unavailable(format!("cannot reach Wattpad: {}", without_url(&e)))
            })?;
        let status = response.status().as_u16();
        let body = response.bytes().await.map_err(|e| {
            LookError::Unavailable(format!("Wattpad's answer broke off: {}", without_url(&e)))
        })?;
        read_answer(status, &body)
    }
}

/// The error without the address (the story number is already in the log line).
fn without_url(e: &reqwest::Error) -> String {
    let mut text = e.to_string();
    if let Some(url) = e.url() {
        text = text.replace(&format!(" for url ({url})"), "");
    }
    if e.is_timeout() && !text.contains("timed out") {
        text.push_str(" (timed out)");
    }
    text
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]

    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    use super::*;

    fn at(text: &str) -> Timestamp {
        text.parse().unwrap()
    }

    #[test]
    fn a_story_tells_its_parts_its_latest_part_and_whether_it_is_complete() {
        let body = br#"{"id":"388460902","completed":false,"numParts":62,
            "lastPublishedPart":{"createDate":"2026-12-17T10:34:12Z"},"deleted":false}"#;
        assert_eq!(
            read_answer(200, body),
            Ok(PageState {
                chapters: 62,
                last_published: Some(at("2026-12-17T10:34:12Z")),
                complete: false,
            })
        );
        let complete = br#"{"id":"1","completed":true,"numParts":50}"#;
        assert_eq!(
            read_answer(200, complete),
            Ok(PageState {
                chapters: 50,
                last_published: None,
                complete: true,
            })
        );
    }

    #[test]
    fn a_missing_or_deleted_story_is_gone() {
        let not_found = br#"{"error_code":1017,"error_type":"NotFound","message":"Story not found","fields":["story_id"]}"#;
        assert_eq!(read_answer(400, not_found), Err(LookError::Gone));
        assert_eq!(read_answer(404, b""), Err(LookError::Gone));
        let deleted = br#"{"id":"1","numParts":3,"deleted":true}"#;
        assert_eq!(read_answer(200, deleted), Err(LookError::Gone));
    }

    #[test]
    fn anything_else_is_unavailable_not_gone() {
        for (status, body) in [
            (400, &br#"{"error_code":1001}"#[..]),
            (429, b"slow down"),
            (503, b""),
            (200, b"<html>a challenge page</html>"),
            (200, br#"{"id":"1"}"#),
        ] {
            assert!(
                matches!(read_answer(status, body), Err(LookError::Unavailable(_))),
                "{status} {}",
                String::from_utf8_lossy(body)
            );
        }
    }

    /// Answers each request with the next of `answers`, returning the request lines seen.
    async fn serve(
        answers: Vec<(&'static str, &'static str)>,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move {
            let mut seen = Vec::new();
            for (status, body) in answers {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buf = [0u8; 4096];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = stream.read(&mut buf).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&buf[..n]);
                }
                let text = String::from_utf8_lossy(&request).into_owned();
                assert!(
                    text.to_lowercase()
                        .contains(&format!("user-agent: {}", USER_AGENT.to_lowercase())),
                    "{text}"
                );
                seen.push(text.lines().next().unwrap_or_default().to_owned());
                stream
                    .write_all(
                        format!(
                            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
            seen
        });
        (base, handle)
    }

    fn story(id: &str) -> Source {
        Source::new(SiteRef::WATTPAD, id).unwrap()
    }

    #[tokio::test]
    async fn looks_ask_the_story_api_for_a_few_fields_one_at_a_time() {
        let (base, server) = serve(vec![
            ("200 OK", r#"{"id":"42","numParts":3,"completed":false}"#),
            (
                "400 Bad Request",
                r#"{"error_code":1017,"error_type":"NotFound"}"#,
            ),
        ])
        .await;
        let pages = WattpadPages::new(reqwest::Client::new(), format!("{base}/"))
            .with_min_interval(Duration::from_millis(200));
        assert!(pages.watches(SiteRef::WATTPAD));
        assert!(!pages.watches(SiteRef::AO3));
        let started = Instant::now();
        assert_eq!(
            pages.look(&story("42")).await,
            Ok(PageState {
                chapters: 3,
                last_published: None,
                complete: false,
            })
        );
        assert_eq!(pages.look(&story("7")).await, Err(LookError::Gone));
        assert!(started.elapsed() >= Duration::from_millis(200), "paced");
        let seen = server.await.unwrap();
        assert_eq!(
            seen,
            vec![
                format!("GET /api/v3/stories/42?fields={FIELDS} HTTP/1.1"),
                format!("GET /api/v3/stories/7?fields={FIELDS} HTTP/1.1"),
            ]
        );
    }

    #[tokio::test]
    async fn an_unreachable_site_is_unavailable() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let pages = WattpadPages::new(reqwest::Client::new(), base);
        let Err(LookError::Unavailable(why)) = pages.look(&story("42")).await else {
            panic!("expected unavailable");
        };
        assert!(why.starts_with("cannot reach Wattpad"), "{why}");
        assert!(!why.contains("127.0.0.1"), "{why}");
    }

    /// Against the real Wattpad: `WATTPAD_LIVE_STORY=<number> cargo test -p
    /// fanfold-adapter-wattpad -- --ignored`.
    #[tokio::test]
    #[ignore = "needs the network and WATTPAD_LIVE_STORY"]
    async fn live_story() {
        let Ok(id) = std::env::var("WATTPAD_LIVE_STORY") else {
            return;
        };
        let pages = WattpadPages::new(reqwest::Client::new(), WATTPAD);
        let state = pages.look(&story(&id)).await.unwrap();
        assert!(state.chapters > 0, "{state:?}");
        assert!(state.last_published.is_some(), "{state:?}");
        assert_eq!(pages.look(&story("1")).await, Err(LookError::Gone));
    }
}
