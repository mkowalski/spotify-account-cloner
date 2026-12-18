use super::*;

#[cfg(unix)]
fn mock_token_endpoint(
    responses: Vec<(&'static str, u16, &'static str)>,
) -> (String, std::thread::JoinHandle<()>) {
    let server = Server::http("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/api/token", server.server_addr());
    let thread = std::thread::spawn(move || {
        for (expected, status, body) in responses {
            let mut request = server
                .recv_timeout(Duration::from_secs(4))
                .unwrap()
                .unwrap();
            assert_eq!(request.url(), "/api/token");
            let mut form = String::new();
            request.as_reader().read_to_string(&mut form).unwrap();
            assert_eq!(
                form,
                format!("grant_type=refresh_token&refresh_token={expected}&client_id=client")
            );
            request
                .respond(Response::from_string(body).with_status_code(status))
                .unwrap();
        }
    });
    (endpoint, thread)
}

#[cfg(unix)]
#[test]
fn resumes_without_a_browser_and_persists_rotation_during_session() {
    let dir = tempfile::tempdir().unwrap();
    let cache = OAuthCache::open(dir.path()).unwrap();
    cache
        .slot("client", "SOURCE", &["read"])
        .save("original")
        .unwrap();
    let (endpoint, thread) = mock_token_endpoint(vec![
        (
            "original",
            200,
            r#"{"access_token":"access-1","expires_in":3600,"scope":"read","refresh_token":"rotated"}"#,
        ),
        (
            "rotated",
            200,
            r#"{"access_token":"access-2","expires_in":3600,"refresh_token":"newest"}"#,
        ),
        (
            "newest",
            200,
            r#"{"access_token":"access-3","expires_in":3600}"#,
        ),
    ]);
    let (client, trace) = (http_client().unwrap(), HttpTrace::default());
    let mut session = resume_cached(
        &client,
        &trace,
        &endpoint,
        "client",
        &["read"],
        cache.slot("client", "SOURCE", &["read"]),
    )
    .unwrap()
    .unwrap();
    assert_eq!(session.access(&client, &trace).unwrap(), "access-1");
    session.refresh_from(&client, &trace, &endpoint).unwrap();
    assert_eq!(session.access(&client, &trace).unwrap(), "access-2");
    drop((session, cache));
    let reopened = OAuthCache::open(dir.path()).unwrap();
    let session = resume_cached(
        &client,
        &trace,
        &endpoint,
        "client",
        &["read"],
        reopened.slot("client", "SOURCE", &["read"]),
    )
    .unwrap()
    .unwrap();
    assert_eq!(session.access_token, "access-3");
    assert_eq!(
        reopened
            .slot("client", "SOURCE", &["read"])
            .load()
            .unwrap()
            .as_deref(),
        Some("newest")
    );
    thread.join().unwrap();
}

#[cfg(unix)]
#[test]
fn invalid_grant_prompts_for_login_but_other_failures_preserve_the_cache() {
    let dir = tempfile::tempdir().unwrap();
    let cache = OAuthCache::open(dir.path()).unwrap();
    let slot = || cache.slot("client", "SOURCE", &["read"]);
    slot().save("original").unwrap();
    let (endpoint, thread) = mock_token_endpoint(vec![
        ("original", 503, "temporary failure"),
        (
            "original",
            400,
            r#"{"error":"invalid_grant","error_description":"secret"}"#,
        ),
    ]);
    let (client, trace) = (http_client().unwrap(), HttpTrace::default());
    assert!(resume_cached(&client, &trace, &endpoint, "client", &["read"], slot()).is_err());
    assert_eq!(slot().load().unwrap().as_deref(), Some("original"));
    assert!(
        resume_cached(&client, &trace, &endpoint, "client", &["read"], slot())
            .unwrap()
            .is_none()
    );
    assert!(slot().load().unwrap().is_none());
    thread.join().unwrap();
}

#[test]
fn matches_rfc_7636_challenge() {
    assert_eq!(
        challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
        "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
    );
}

#[test]
fn callback_requires_exact_state() {
    for target in [
        "/callback?code=hello",
        "/callback?code=hello&state=wrong",
        "/callback?code=hello&state=right&state=right",
        "/callback?code=hello&code=again&state=right",
        "/other?code=hello&state=right",
        "//example.com/callback?code=hello&state=right",
    ] {
        assert_eq!(
            parse_callback(target, "right"),
            Callback::Ignore,
            "{target}"
        );
    }
    assert_eq!(
        parse_callback("/callback?state=right&code=abc%2F123", "right"),
        Callback::Code("abc/123".into())
    );
}

#[test]
fn denial_requires_matching_state() {
    assert_eq!(
        parse_callback("/callback?state=right&error=access_denied", "right"),
        Callback::Denied
    );
    assert_eq!(
        parse_callback("/callback?state=wrong&error=access_denied", "right"),
        Callback::Ignore
    );
}

#[test]
fn authorize_url_has_only_a_challenge_and_no_password_or_secret() {
    let url = authorization_url(
        "test-client",
        "http://127.0.0.1:8888/callback",
        &["user-library-read"],
        "test-state",
        "test-verifier",
    );
    let parameters: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
    assert_eq!(parameters["response_type"], "code");
    assert_eq!(parameters["code_challenge_method"], "S256");
    assert_eq!(parameters["code_challenge"], challenge("test-verifier"));
    assert_eq!(parameters["state"], "test-state");
    assert_eq!(parameters["scope"], "user-library-read");
    assert!(!url.as_str().contains("test-verifier"));
}
