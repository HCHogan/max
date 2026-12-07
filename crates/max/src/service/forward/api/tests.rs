use std::collections::BTreeMap;

use super::*;

fn secret_file() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("max-api-{:016x}", rand::random::<u64>()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("mail-api-key");
    std::fs::write(&file, "s3cret\n").unwrap();
    file
}

fn mail(base_url: &str) -> config::Api {
    let rule = |text: &str| Rule::try_from(text.to_owned()).unwrap();
    config::Api {
        base_url: base_url.to_owned().try_into().unwrap(),
        secret_file: secret_file(),
        headers: BTreeMap::from([("Authorization".into(), "Bearer {secret}".into())]),
        query: BTreeMap::new(),
        allow: Some(vec![
            rule("POST /emails"),
            rule("GET /emails/*"),
            rule("GET /moved"),
        ]),
        per_hour: Some(3),
        about: "发邮件。".into(),
    }
}

#[test]
fn a_call_stays_below_the_base() {
    let mut api = mail("https://mail.example/v1/");
    api.query = BTreeMap::from([("key".into(), "{secret}".into())]);
    let api = Api::load(&api).unwrap();
    let url = |path: &str, query: Option<&str>| {
        api.url(path, query)
            .map(|(url, below)| (url.to_string(), below))
    };
    assert_eq!(
        url("/emails", Some("key=mine&page=2")),
        Some((
            "https://mail.example/v1/emails?page=2&key=s3cret".into(),
            "/emails".into()
        ))
    );
    assert_eq!(
        url("", None),
        Some(("https://mail.example/v1?key=s3cret".into(), "/".into()))
    );
    for away in [
        "/../emails",
        "/%2e%2E/emails",
        "/emails%2Fbatch",
        "/a%5C..%5Cb",
        "/emails/../../v2",
    ] {
        assert_eq!(url(away, None), None, "{away}");
    }
    // Normalized path remains under the base URL.
    assert_eq!(
        url("/domains/../emails", None).map(|(_, below)| below),
        Some("/emails".into())
    );
}

/// Verifies that response headers containing the raw or query-encoded secret
/// (e.g. a redirect `Location` echoing query params) are detected and stripped.
#[test]
fn an_answer_s_header_with_the_key_isn_t_passed_on() {
    let mut api = mail("https://mail.example/v1/");
    std::fs::write(&api.secret_file, "s3cret/+\n").unwrap();
    api.query = BTreeMap::from([("key".into(), "{secret}".into())]);
    let api = Api::load(&api).unwrap();
    let header = |value: &str| HeaderValue::from_str(value).unwrap();
    let (asked, _) = api.url("/emails", None).unwrap();
    assert!(asked.as_str().ends_with("?key=s3cret%2F%2B"), "{asked}");
    assert!(api.tells(&header(&format!("{asked}/"))));
    assert!(api.tells(&header("https://elsewhere.example/?next=s3cret/+")));
    assert!(!api.tells(&header("https://mail.example/v1/emails/")));
    assert!(!api.tells(&header("application/json")));
}
