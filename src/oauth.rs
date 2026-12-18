use crate::http_trace::{HttpTrace, Traffic};
pub use crate::oauth_cache::OAuthCache;
use crate::oauth_cache::Slot;
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::blocking::Client;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};
use tiny_http::{Method, Response, Server};
use url::Url;

const AUTHORIZE: &str = "https://accounts.spotify.com/authorize";
const TOKEN: &str = "https://accounts.spotify.com/api/token";
const CALLBACK: &str = "/callback";

pub(crate) fn random_string<const N: usize>() -> Result<String> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes)
        .map_err(|error| anyhow::anyhow!("OS randomness failed: {error}"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

pub fn http_client() -> Result<Client> {
    Ok(Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(30))
        .build()?)
}

fn challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn authorization_url(
    client_id: &str,
    redirect: &str,
    scopes: &[&str],
    state: &str,
    verifier: &str,
) -> Url {
    let mut url = Url::parse(AUTHORIZE).expect("valid Spotify authorization URL");
    url.query_pairs_mut().extend_pairs([
        ("client_id", client_id),
        ("response_type", "code"),
        ("redirect_uri", redirect),
        ("scope", &scopes.join(" ")),
        ("state", state),
        ("code_challenge_method", "S256"),
        ("code_challenge", &challenge(verifier)),
        ("show_dialog", "true"),
    ]);
    url
}

#[derive(Debug, PartialEq, Eq)]
enum Callback {
    Ignore,
    Denied,
    Code(String),
}

fn parse_callback(target: &str, state: &str) -> Callback {
    let Some((CALLBACK, query)) = target.split_once('?') else {
        return Callback::Ignore;
    };
    let mut received_state = None;
    let mut code = None;
    let mut error = None;
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        let field = match key.as_ref() {
            "state" => &mut received_state,
            "code" => &mut code,
            "error" => &mut error,
            _ => continue,
        };
        if field.replace(value).is_some() {
            return Callback::Ignore;
        }
    }
    if received_state.as_deref() != Some(state) {
        return Callback::Ignore;
    }
    match (code, error) {
        (Some(code), None) if !code.is_empty() => Callback::Code(code.into_owned()),
        (None, Some(_)) => Callback::Denied,
        _ => Callback::Ignore,
    }
}

#[derive(Deserialize)]
struct Token {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: u64,
    scope: Option<String>,
}

pub struct Session {
    client_id: String,
    access_token: String,
    refresh_token: String,
    refresh_at: Instant,
    scopes: Vec<String>,
    slot: Option<Slot>,
}

impl Session {
    pub(crate) fn access(&mut self, client: &Client, trace: &HttpTrace) -> Result<&str> {
        if self.refresh_at <= Instant::now() {
            self.refresh(client, trace)?;
        }
        Ok(&self.access_token)
    }

    pub(crate) fn refresh(&mut self, client: &Client, trace: &HttpTrace) -> Result<()> {
        self.refresh_from(client, trace, TOKEN)
    }

    fn refresh_from(&mut self, client: &Client, trace: &HttpTrace, endpoint: &str) -> Result<()> {
        let token = request_token(
            client,
            trace,
            endpoint,
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", &self.refresh_token),
                ("client_id", &self.client_id),
            ],
        )?;
        if let Some(granted) = &token.scope {
            check_scopes(granted, self.scopes.iter().map(String::as_str))?;
        }
        let refresh_at = refresh_at(token.expires_in)?;
        if let Some(rotated) = token.refresh_token {
            if let Some(slot) = &self.slot {
                slot.save(&rotated)?;
            }
            self.refresh_token = rotated;
        }
        self.access_token = token.access_token;
        self.refresh_at = refresh_at;
        Ok(())
    }
}

fn refresh_at(expires_in: u64) -> Result<Instant> {
    Instant::now()
        .checked_add(Duration::from_secs(expires_in.saturating_sub(30)))
        .context("Spotify issued an invalid token lifetime")
}

#[derive(Debug)]
struct InvalidGrant;

impl std::fmt::Display for InvalidGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Spotify rejected the OAuth grant (invalid_grant)")
    }
}

impl std::error::Error for InvalidGrant {}

fn request_token(
    client: &Client,
    trace: &HttpTrace,
    endpoint: &str,
    form: &[(&str, &str)],
) -> Result<Token> {
    let response = trace
        .send(client.post(endpoint).form(form), Traffic::OAuth)
        .context("Spotify token request failed")?;
    if response.status() == reqwest::StatusCode::BAD_REQUEST {
        #[derive(Deserialize)]
        struct OAuthError {
            error: String,
        }
        if response
            .json::<OAuthError>()
            .is_ok_and(|error| error.error == "invalid_grant")
        {
            return Err(InvalidGrant.into());
        }
        bail!("Spotify token endpoint returned HTTP 400 Bad Request");
    }
    ensure!(
        response.status().is_success(),
        "Spotify token endpoint returned HTTP {}",
        response.status()
    );
    response
        .json()
        .map_err(|_| anyhow::anyhow!("invalid Spotify token response"))
}

fn check_scopes<'a>(granted: &str, scopes: impl IntoIterator<Item = &'a str>) -> Result<()> {
    for scope in scopes {
        ensure!(
            granted.split_ascii_whitespace().any(|value| value == scope),
            "Spotify did not grant required scope {scope}"
        );
    }
    Ok(())
}

fn resume_cached(
    client: &Client,
    trace: &HttpTrace,
    endpoint: &str,
    client_id: &str,
    scopes: &[&str],
    slot: Slot,
) -> Result<Option<Session>> {
    let Some(refresh_token) = slot.load()? else {
        return Ok(None);
    };
    let mut session = Session {
        client_id: client_id.into(),
        access_token: String::new(),
        refresh_token,
        refresh_at: Instant::now(),
        scopes: scopes.iter().map(|scope| (*scope).into()).collect(),
        slot: Some(slot),
    };
    match session.refresh_from(client, trace, endpoint) {
        Ok(()) => Ok(Some(session)),
        Err(error) if error.is::<InvalidGrant>() => {
            if let Some(slot) = session.slot {
                slot.clear()?;
            }
            Ok(None)
        }
        Err(error) => Err(error).context("refresh cached Spotify authorization"),
    }
}

pub fn authorize(
    client: &Client,
    client_id: &str,
    port: u16,
    role: &str,
    scopes: &[&str],
) -> Result<Session> {
    authorize_traced(client, client_id, port, role, scopes, &HttpTrace::default())
}

pub fn authorize_traced(
    client: &Client,
    client_id: &str,
    port: u16,
    role: &str,
    scopes: &[&str],
    trace: &HttpTrace,
) -> Result<Session> {
    authorize_with_cache(client, client_id, port, role, scopes, trace, None)
}

pub fn authorize_with_cache(
    client: &Client,
    client_id: &str,
    port: u16,
    role: &str,
    scopes: &[&str],
    trace: &HttpTrace,
    cache: Option<&OAuthCache>,
) -> Result<Session> {
    let slot = if let Some(cache) = cache {
        if let Some(session) = resume_cached(
            client,
            trace,
            TOKEN,
            client_id,
            scopes,
            cache.slot(client_id, role, scopes),
        )? {
            eprintln!("Reused cached Spotify authorization for {role}.");
            return Ok(session);
        }
        Some(cache.slot(client_id, role, scopes))
    } else {
        None
    };
    let host = format!("127.0.0.1:{port}");
    let redirect = format!("http://{host}{CALLBACK}");
    let server =
        Server::http(&host).map_err(|error| anyhow::anyhow!("listen on {host}: {error}"))?;
    let state = random_string::<32>()?;
    let verifier = random_string::<32>()?;
    let url = authorization_url(client_id, &redirect, scopes, &state, &verifier);
    eprintln!("\nOpen this URL in the browser profile for the {role} account:\n{url}\n");

    let deadline = Instant::now() + Duration::from_secs(300);
    let code = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        ensure!(!remaining.is_zero(), "Spotify authorization timed out");
        let request = server
            .recv_timeout(remaining)?
            .context("Spotify authorization timed out")?;
        let valid_host = request
            .headers()
            .iter()
            .any(|header| header.field.equiv("Host") && header.value.as_str() == host);
        if !valid_host || request.method() != &Method::Get {
            let _ = request.respond(Response::empty(400));
            continue;
        }
        match parse_callback(request.url(), &state) {
            Callback::Code(code) => {
                let _ = request.respond(Response::from_string(
                    "Authorization received. Return to the terminal.",
                ));
                break code;
            }
            Callback::Denied => {
                let _ =
                    request.respond(Response::from_string("Spotify authorization was declined."));
                bail!("Spotify authorization declined for {role}");
            }
            Callback::Ignore => {
                let _ = request.respond(Response::empty(400));
            }
        }
    };
    drop(server);

    let token = request_token(
        client,
        trace,
        TOKEN,
        &[
            ("grant_type", "authorization_code"),
            ("client_id", client_id),
            ("code", &code),
            ("redirect_uri", &redirect),
            ("code_verifier", &verifier),
        ],
    )?;
    check_scopes(
        token.scope.as_deref().unwrap_or_default(),
        scopes.iter().copied(),
    )?;
    let refresh_token = token
        .refresh_token
        .context("Spotify did not issue a refresh token")?;
    let refresh_at = refresh_at(token.expires_in)?;
    if let Some(slot) = &slot {
        slot.save(&refresh_token)?;
    }
    Ok(Session {
        client_id: client_id.into(),
        access_token: token.access_token,
        refresh_token,
        refresh_at,
        scopes: scopes.iter().map(|scope| (*scope).into()).collect(),
        slot,
    })
}

#[cfg(test)]
pub(crate) fn test_session() -> Session {
    Session {
        client_id: "fixture-client".into(),
        access_token: "fixture-token".into(),
        refresh_token: "fixture-refresh".into(),
        refresh_at: Instant::now() + Duration::from_secs(600),
        scopes: Vec::new(),
        slot: None,
    }
}

#[cfg(test)]
#[path = "oauth_tests.rs"]
mod tests;
