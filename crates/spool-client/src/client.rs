use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use reqwest::header::{ETAG, IF_MATCH, IF_NONE_MATCH};
use reqwest::{StatusCode, Url};
use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::events::EventStream;
use crate::types::{Doc, Entry, Event, HistoryEntry, Precondition};

const DEFAULT_UPDATE_RETRIES: usize = 8;

/// Typed HTTP client for a `spool` server.
///
/// The bearer token is redacted from [`fmt::Debug`] output so it is never
/// accidentally logged.
#[derive(Clone)]
pub struct Client {
    base_url: Arc<str>,
    token: Arc<str>,
    http: reqwest::Client,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("base_url", &self.base_url)
            .field("token", &"[REDACTED]")
            .finish()
    }
}

#[derive(Debug, Serialize)]
struct StrReplaceRequest<'a> {
    old: &'a str,
    new: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    if_match: Option<&'a str>,
}

#[derive(Debug, Serialize)]
struct RestoreRequest<'a> {
    etag: &'a str,
}

#[derive(Debug, Deserialize)]
struct EtagResponse {
    etag: String,
}

#[derive(Debug, Deserialize)]
struct MatchConflictResponse {
    count: usize,
    etag: String,
    content: String,
}

#[derive(Debug, Deserialize)]
struct AppendLogResponse {
    key: String,
    etag: String,
}

#[derive(Debug, Deserialize)]
struct LongPollResponse {
    events: Vec<Event>,
    cursor: u64,
}

impl Client {
    /// Create a new client targeting `base_url` with a Bearer `token`.
    #[must_use]
    pub fn new(base_url: impl Into<String>, token: impl Into<String>) -> Self {
        Self::with_http(base_url, token, reqwest::Client::new())
    }

    /// Create a new client with a caller-configured [`reqwest::Client`].
    #[must_use]
    pub fn with_http(
        base_url: impl Into<String>,
        token: impl Into<String>,
        http: reqwest::Client,
    ) -> Self {
        let base = base_url.into();
        let trimmed = base.trim_end_matches('/').to_owned();
        Self {
            base_url: Arc::from(trimmed),
            token: Arc::from(token.into()),
            http,
        }
    }

    /// Return the normalized base URL (without a trailing slash).
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// `GET /healthz` (unauthenticated).
    pub async fn healthz(&self) -> Result<(), Error> {
        let resp = self
            .http
            .get(format!("{}/healthz", self.base_url))
            .send()
            .await?;
        if resp.status().is_success() {
            Ok(())
        } else {
            Err(map_error(resp, false).await)
        }
    }

    /// `GET /o/{key}` — returns `Ok(None)` on `404 Not Found`.
    pub async fn get(&self, key: &str) -> Result<Option<Doc>, Error> {
        let resp = self
            .http
            .get(self.object_url(key))
            .bearer_auth(&*self.token)
            .send()
            .await?;

        match resp.status() {
            StatusCode::OK => {
                let etag = extract_etag(&resp)?.ok_or_else(|| {
                    Error::Protocol(format!("GET /o/{key} succeeded without ETag header"))
                })?;
                let content = resp.text().await?;
                Ok(Some(Doc { content, etag }))
            }
            StatusCode::NOT_FOUND => Ok(None),
            _ => Err(map_error(resp, false).await),
        }
    }

    /// `HEAD /o/{key}` — returns `Ok(Some(etag))` or `Ok(None)` on `404 Not Found`.
    pub async fn head(&self, key: &str) -> Result<Option<String>, Error> {
        let resp = self
            .http
            .head(self.object_url(key))
            .bearer_auth(&*self.token)
            .send()
            .await?;

        match resp.status() {
            StatusCode::OK => {
                let etag = extract_etag(&resp)?.ok_or_else(|| {
                    Error::Protocol(format!("HEAD /o/{key} succeeded without ETag header"))
                })?;
                Ok(Some(etag))
            }
            StatusCode::NOT_FOUND => Ok(None),
            _ => Err(map_error(resp, false).await),
        }
    }

    /// `PUT /o/{key}` with an optional precondition. Returns the new bare ETag.
    pub async fn put(
        &self,
        key: &str,
        content: impl AsRef<str>,
        precondition: Precondition,
    ) -> Result<String, Error> {
        let mut req = self
            .http
            .put(self.object_url(key))
            .bearer_auth(&*self.token)
            .body(content.as_ref().to_owned());

        match precondition {
            Precondition::None => {}
            Precondition::IfMatch(etag) => {
                req = req.header(IF_MATCH, format_if_match(&etag));
            }
            Precondition::IfAbsent => {
                req = req.header(IF_NONE_MATCH, "*");
            }
        }

        let resp = req.send().await?;
        match resp.status() {
            StatusCode::OK | StatusCode::CREATED => extract_etag(&resp)?.ok_or_else(|| {
                Error::Protocol(format!("PUT /o/{key} succeeded without ETag header"))
            }),
            _ => Err(map_error(resp, false).await),
        }
    }

    /// Create a new object only if it does not already exist (`PUT` with `If-None-Match: *`).
    pub async fn create(&self, key: &str, content: impl AsRef<str>) -> Result<String, Error> {
        self.put(key, content, Precondition::IfAbsent).await
    }

    /// `DELETE /o/{key}` with an optional `If-Match` ETag.
    pub async fn delete(&self, key: &str, if_match: Option<&str>) -> Result<(), Error> {
        let mut req = self
            .http
            .delete(self.object_url(key))
            .bearer_auth(&*self.token);

        if let Some(etag) = if_match {
            req = req.header(IF_MATCH, format_if_match(etag));
        }

        let resp = req.send().await?;
        if resp.status() == StatusCode::NO_CONTENT || resp.status().is_success() {
            Ok(())
        } else {
            Err(map_error(resp, false).await)
        }
    }

    /// `POST /o/{key}?op=str_replace` — replaces `old` with `new` if it occurs exactly once.
    ///
    /// Returns [`Error::Match`] on `409 Conflict` (0 or >1 matches) and [`Error::Conflict`] on
    /// `412 Precondition Failed`.
    pub async fn str_replace(
        &self,
        key: &str,
        old: &str,
        new: &str,
        if_match: Option<&str>,
    ) -> Result<String, Error> {
        let resp = self
            .http
            .post(format!("{}/o/{key}?op=str_replace", self.base_url))
            .bearer_auth(&*self.token)
            .json(&StrReplaceRequest { old, new, if_match })
            .send()
            .await?;

        if resp.status().is_success() {
            let parsed: EtagResponse = resp
                .json()
                .await
                .map_err(|e| Error::Protocol(format!("invalid str_replace response JSON: {e}")))?;
            Ok(unquote_etag(&parsed.etag))
        } else {
            Err(map_error(resp, true).await)
        }
    }

    /// `POST /o/{key}?op=restore` — restores `key` to a prior ETag from its reflog.
    pub async fn restore(&self, key: &str, etag: &str) -> Result<String, Error> {
        let resp = self
            .http
            .post(format!("{}/o/{key}?op=restore", self.base_url))
            .bearer_auth(&*self.token)
            .json(&RestoreRequest { etag })
            .send()
            .await?;

        if resp.status().is_success() {
            let parsed: EtagResponse = resp
                .json()
                .await
                .map_err(|e| Error::Protocol(format!("invalid restore response JSON: {e}")))?;
            Ok(unquote_etag(&parsed.etag))
        } else {
            Err(map_error(resp, false).await)
        }
    }

    /// `POST /log/{prefix}` (or `POST /log` when `prefix` is empty) — appends a ULID-named entry.
    ///
    /// Returns `(key, etag)`.
    pub async fn append_log(
        &self,
        prefix: &str,
        content: impl AsRef<str>,
    ) -> Result<(String, String), Error> {
        let trimmed = prefix.trim_matches('/');
        let url = if trimmed.is_empty() {
            format!("{}/log", self.base_url)
        } else {
            format!("{}/log/{trimmed}", self.base_url)
        };

        let resp = self
            .http
            .post(url)
            .bearer_auth(&*self.token)
            .body(content.as_ref().to_owned())
            .send()
            .await?;

        if resp.status() == StatusCode::CREATED || resp.status().is_success() {
            let parsed: AppendLogResponse = resp
                .json()
                .await
                .map_err(|e| Error::Protocol(format!("invalid append_log response JSON: {e}")))?;
            Ok((parsed.key, unquote_etag(&parsed.etag)))
        } else {
            Err(map_error(resp, false).await)
        }
    }

    /// `GET /o?prefix=` — lists entries matching `prefix` readable by this token.
    pub async fn list(&self, prefix: &str) -> Result<Vec<Entry>, Error> {
        let mut url = Url::parse(&format!("{}/o", self.base_url))
            .map_err(|e| Error::Invalid(format!("invalid base URL: {e}")))?;
        url.query_pairs_mut().append_pair("prefix", prefix);

        let resp = self.http.get(url).bearer_auth(&*self.token).send().await?;

        if resp.status().is_success() {
            resp.json()
                .await
                .map_err(|e| Error::Protocol(format!("invalid list response JSON: {e}")))
        } else {
            Err(map_error(resp, false).await)
        }
    }

    /// `GET /history/{key}` — returns the reflog history for `key`.
    pub async fn history(&self, key: &str) -> Result<Vec<HistoryEntry>, Error> {
        let resp = self
            .http
            .get(format!("{}/history/{key}", self.base_url))
            .bearer_auth(&*self.token)
            .send()
            .await?;

        if resp.status().is_success() {
            resp.json()
                .await
                .map_err(|e| Error::Protocol(format!("invalid history response JSON: {e}")))
        } else {
            Err(map_error(resp, false).await)
        }
    }

    /// `GET /events?prefix=&since=&wait=` — performs a single JSON long-poll.
    ///
    /// Returns `(events, cursor)`.
    pub async fn events_poll(
        &self,
        prefix: &str,
        cursor: Option<u64>,
        wait: Duration,
    ) -> Result<(Vec<Event>, u64), Error> {
        let wait_secs = wait.as_secs().to_string();
        let mut url = Url::parse(&format!("{}/events", self.base_url))
            .map_err(|e| Error::Invalid(format!("invalid base URL: {e}")))?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("prefix", prefix);
            pairs.append_pair("wait", &wait_secs);
            if let Some(since) = cursor {
                pairs.append_pair("since", &since.to_string());
            }
        }

        let resp = self.http.get(url).bearer_auth(&*self.token).send().await?;

        if resp.status().is_success() {
            let parsed: LongPollResponse = resp
                .json()
                .await
                .map_err(|e| Error::Protocol(format!("invalid events response JSON: {e}")))?;
            Ok((parsed.events, parsed.cursor))
        } else {
            Err(map_error(resp, false).await)
        }
    }

    /// Create an [`EventStream`] that continuously long-polls `prefix` starting from `start_cursor`,
    /// retrying transient errors with exponential backoff and yielding events in `seq` order.
    #[must_use]
    pub fn watch(&self, prefix: impl Into<String>, start_cursor: Option<u64>) -> EventStream {
        EventStream::new(self.clone(), prefix.into(), start_cursor)
    }

    /// Read-modify-write helper with bounded retries on `412 Conflict`.
    ///
    /// Calls `f(current_content)` with the latest content (or `None` if the key does not exist).
    /// - If `f` returns `None`, no write is performed and `Ok(None)` is returned.
    /// - If `f` returns `Some(next)`, writes conditionally (`IfMatch` or `IfAbsent`) and returns
    ///   `Ok(Some(new_etag))`.
    /// - On `Error::Conflict`, updates `current` from the server's 412 payload and retries up to
    ///   8 times before returning [`Error::RetryExhausted`].
    pub async fn update<F>(&self, key: &str, f: F) -> Result<Option<String>, Error>
    where
        F: FnMut(Option<&str>) -> Option<String>,
    {
        self.update_with_retries(key, DEFAULT_UPDATE_RETRIES, f)
            .await
    }

    /// Like [`Client::update`], with a caller-specified maximum number of attempts.
    pub async fn update_with_retries<F>(
        &self,
        key: &str,
        max_attempts: usize,
        mut f: F,
    ) -> Result<Option<String>, Error>
    where
        F: FnMut(Option<&str>) -> Option<String>,
    {
        let attempts = max_attempts.max(1);
        let mut current = self.get(key).await?;

        for _ in 0..attempts {
            let Some(next_content) = f(current.as_ref().map(|d| d.content.as_str())) else {
                return Ok(None);
            };

            let precondition = match &current {
                Some(doc) => Precondition::IfMatch(doc.etag.clone()),
                None => Precondition::IfAbsent,
            };

            match self.put(key, &next_content, precondition).await {
                Ok(etag) => return Ok(Some(etag)),
                Err(Error::Conflict { current: latest }) => {
                    current = latest;
                }
                Err(err) => return Err(err),
            }
        }

        Err(Error::RetryExhausted { attempts })
    }

    fn object_url(&self, key: &str) -> String {
        format!("{}/o/{key}", self.base_url)
    }
}

fn format_if_match(etag: &str) -> String {
    let trimmed = etag.trim();
    if trimmed == "*" || (trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2)
    {
        trimmed.to_owned()
    } else {
        format!("\"{trimmed}\"")
    }
}

fn unquote_etag(raw: &str) -> String {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(trimmed)
        .to_owned()
}

fn extract_etag(resp: &reqwest::Response) -> Result<Option<String>, Error> {
    let Some(val) = resp.headers().get(ETAG) else {
        return Ok(None);
    };
    let s = val
        .to_str()
        .map_err(|e| Error::Protocol(format!("non-ASCII ETag header: {e}")))?;
    Ok(Some(unquote_etag(s)))
}

async fn map_error(resp: reqwest::Response, is_str_replace: bool) -> Error {
    let status = resp.status();
    let etag = extract_etag(&resp).ok().flatten();
    let body = resp.text().await.unwrap_or_default();

    match status {
        StatusCode::UNAUTHORIZED => Error::Unauthorized,
        StatusCode::FORBIDDEN => Error::Forbidden,
        StatusCode::NOT_FOUND => Error::NotFound(body),
        StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY => Error::Invalid(body),
        StatusCode::PRECONDITION_FAILED => {
            let current = etag.map(|e| Doc {
                content: body,
                etag: e,
            });
            Error::Conflict { current }
        }
        StatusCode::CONFLICT if is_str_replace => {
            if body.trim().is_empty() {
                return Error::Http {
                    status: status.as_u16(),
                    body,
                };
            }
            match serde_json::from_str::<MatchConflictResponse>(&body) {
                Ok(m) => Error::Match {
                    count: m.count,
                    current: Doc {
                        content: m.content,
                        etag: unquote_etag(&m.etag),
                    },
                },
                Err(e) => Error::Protocol(format!("invalid 409 match response JSON: {e}: {body}")),
            }
        }
        _ => Error::Http {
            status: status.as_u16(),
            body,
        },
    }
}
