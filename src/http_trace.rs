use crate::audit::write_event;
use anyhow::{Context, Result};
use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::{
    StatusCode,
    blocking::{RequestBuilder, Response},
    header::HeaderMap,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{self, Cursor, Read},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
};

/// A private, per-invocation HTTP trace shared by both account clients.
#[derive(Clone, Default)]
pub struct HttpTrace {
    writer: Option<Arc<Mutex<Writer>>>,
    account: Option<&'static str>,
}

struct Writer {
    file: File,
    next_id: u64,
}

#[derive(Clone, Copy)]
pub(crate) enum Traffic {
    WebApi,
    OAuth,
}

impl HttpTrace {
    /// Create a companion to the run audit, using the same run identifier.
    pub fn start(audit_path: &Path) -> Result<(Self, PathBuf)> {
        let path = audit_path.with_extension("http.jsonl");
        let directory = path.parent().context("HTTP trace directory missing")?;
        let file = tempfile::NamedTempFile::new_in(directory)
            .context("create HTTP trace")?
            .persist_noclobber(&path)
            .context("retain HTTP trace")?;
        #[cfg(unix)]
        File::open(directory)?
            .sync_all()
            .context("sync HTTP trace directory")?;
        Ok((
            Self {
                writer: Some(Arc::new(Mutex::new(Writer { file, next_id: 1 }))),
                account: None,
            },
            path,
        ))
    }

    pub fn for_account(&self, account: &'static str) -> Self {
        Self {
            account: Some(account),
            ..self.clone()
        }
    }

    pub(crate) fn send(&self, builder: RequestBuilder, traffic: Traffic) -> Result<TracedResponse> {
        let Some(writer) = &self.writer else {
            return Ok(TracedResponse {
                response: builder.send().map_err(|error| error.without_url())?,
                body: None,
            });
        };
        let (client, request) = builder.build_split();
        let oauth = matches!(traffic, Traffic::OAuth);
        let request = request.map_err(|error| error.without_url())?;
        let mut url = request.url().clone();
        let _ = url.set_password(None);
        let _ = url.set_username("");
        url.set_fragment(None);
        if oauth {
            url.set_query(None);
        }
        let body = if oauth {
            json!({"redacted": true})
        } else {
            match request.body() {
                Some(body) => payload(
                    body.as_bytes()
                        .context("cannot trace a streaming request")?,
                ),
                None => Value::Null,
            }
        };
        let id = {
            let mut writer = lock(writer)?;
            let id = writer.next_id;
            writer.next_id += 1;
            // Persist before sending so a crash leaves evidence of the attempt.
            let details = json!({
                "id": id, "account": self.account, "method": request.method().as_str(),
                "url": url.as_str(), "headers": headers(request.headers(), oauth), "body": body,
            });
            write_event(&mut writer.file, "http_request", details)
                .context("record HTTP request")?;
            id
        };

        let mut response = match client.execute(request) {
            Ok(response) => response,
            Err(error) => {
                let kind = if error.is_timeout() {
                    "timeout"
                } else if error.is_connect() {
                    "connect"
                } else {
                    "transport"
                };
                write_event(
                    &mut lock(writer)?.file,
                    "http_error",
                    json!({"id": id, "error": kind}),
                )
                .context("record HTTP transport error")?;
                return Err(error.without_url().into());
            }
        };
        let mut bytes = Vec::new();
        let read = if oauth {
            Ok(0)
        } else {
            response.read_to_end(&mut bytes)
        };
        let body = if oauth {
            json!({"redacted": true})
        } else {
            payload(&bytes)
        };
        write_event(
            &mut lock(writer)?.file,
            "http_response",
            json!({
                "id": id, "status": response.status().as_u16(),
                "headers": headers(response.headers(), oauth), "body": body,
                "body_complete": (!oauth).then(|| read.is_ok()),
            }),
        )
        .context("record HTTP response")?;
        read.context("read Spotify response for HTTP trace")?;
        Ok(TracedResponse {
            response,
            body: (!oauth).then(|| Cursor::new(bytes)),
        })
    }
}

fn lock(writer: &Mutex<Writer>) -> Result<MutexGuard<'_, Writer>> {
    writer
        .lock()
        .map_err(|_| anyhow::anyhow!("HTTP trace lock is poisoned"))
}

fn headers(headers: &HeaderMap, oauth: bool) -> Value {
    // Keep repeated fields in order. OAuth is metadata-only, including on errors.
    json!(
        headers
            .iter()
            .filter_map(|(name, value)| {
                let name = name.as_str();
                if oauth
                    && !matches!(
                        name,
                        "content-type" | "content-length" | "retry-after" | "date"
                    )
                {
                    return None;
                }
                let redacted = value.is_sensitive()
                    || matches!(
                        name,
                        "authorization" | "proxy-authorization" | "cookie" | "set-cookie"
                    );
                Some((
                    name,
                    if redacted {
                        json!({"redacted": true})
                    } else {
                        payload(value.as_bytes())
                    },
                ))
            })
            .collect::<Vec<_>>()
    )
}

fn payload(bytes: &[u8]) -> Value {
    match std::str::from_utf8(bytes) {
        Ok(text) => json!({"text": text}),
        Err(_) => json!({"base64": STANDARD.encode(bytes)}),
    }
}

pub(crate) struct TracedResponse {
    response: Response,
    body: Option<Cursor<Vec<u8>>>,
}

impl TracedResponse {
    pub(crate) fn status(&self) -> StatusCode {
        self.response.status()
    }

    pub(crate) fn headers(&self) -> &HeaderMap {
        self.response.headers()
    }

    pub(crate) fn json<T: DeserializeOwned>(self) -> Result<T> {
        match self.body {
            Some(body) => Ok(serde_json::from_slice(body.get_ref())?),
            None => Ok(self.response.json().map_err(|error| error.without_url())?),
        }
    }
}

impl Read for TracedResponse {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match &mut self.body {
            Some(body) => body.read(buf),
            None => self.response.read(buf),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{audit::Audit, oauth::http_client};
    use std::{net::TcpListener, thread, time::Duration};

    #[test]
    fn oauth_credentials_are_used_but_not_traced() {
        let directory = tempfile::tempdir().unwrap();
        let (_audit, audit_path) = Audit::start(directory.path()).unwrap();
        let (trace, path) = HttpTrace::start(&audit_path).unwrap();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/api/token", server.server_addr());
        let worker = thread::spawn(move || {
            let mut request = server
                .recv_timeout(Duration::from_secs(4))
                .unwrap()
                .unwrap();
            let mut form = String::new();
            request.as_reader().read_to_string(&mut form).unwrap();
            assert!(form.contains("secret-verifier"));
            request
                .respond(tiny_http::Response::from_string(
                    r#"{"access_token":"secret-access","refresh_token":"secret-refresh"}"#,
                ))
                .unwrap();
        });
        let client = http_client().unwrap();
        let response: Value = trace
            .for_account("source")
            .send(
                client
                    .post(format!("{endpoint}?code=secret-code"))
                    .form(&[("code_verifier", "secret-verifier")]),
                Traffic::OAuth,
            )
            .unwrap()
            .json()
            .unwrap();
        assert_eq!(response["access_token"], "secret-access");
        worker.join().unwrap();
        let dump = std::fs::read_to_string(path).unwrap();
        assert!(!dump.contains("secret-"));
        let events: Vec<Value> = dump
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(events[0]["details"]["url"], endpoint);
        assert_eq!(events[0]["details"]["account"], "source");
        assert_eq!(events[1]["details"]["status"], 200);
        assert_eq!(events[0]["details"]["body"]["redacted"], true);
        assert_eq!(events[1]["details"]["body"]["redacted"], true);
    }

    #[test]
    fn pairs_failed_transport_with_its_attempt() {
        let directory = tempfile::tempdir().unwrap();
        let (_audit, audit_path) = Audit::start(directory.path()).unwrap();
        let (trace, path) = HttpTrace::start(&audit_path).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/v1/me", listener.local_addr().unwrap());
        let worker = thread::spawn(move || drop(listener.accept().unwrap()));
        assert!(
            trace
                .send(http_client().unwrap().get(endpoint), Traffic::WebApi)
                .is_err()
        );
        worker.join().unwrap();
        let events: Vec<Value> = std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["event"], "http_request");
        assert_eq!(events[1]["event"], "http_error");
        assert_eq!(events[0]["details"]["id"], events[1]["details"]["id"]);
    }
}
