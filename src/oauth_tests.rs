use super::*;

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
