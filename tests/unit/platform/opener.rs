//! Tests for `src/platform/opener.rs`, attached to it by `#[path]`.

use super::{safe_open_url, web_url};

/// A plugin's string reaches `xdg-open` or the shell only as a parsed web URL (https alone for a
/// plugin); what the parser drops or escapes must not get through.
#[test]
fn the_opener_gets_a_parsed_web_url_or_nothing() {
    let opened = |url: Option<url::Url>| url.map(String::from);
    assert_eq!(
        opened(safe_open_url("https://a.example/x?y=1&z=2")),
        Some("https://a.example/x?y=1&z=2".into())
    );
    for refused in ["http://a.example/", "file:///etc/passwd", "javascript:1"] {
        assert_eq!(opened(safe_open_url(refused)), None, "{refused:?}");
    }
    assert_eq!(
        opened(web_url("http://a.example/")),
        Some("http://a.example/".into())
    );
    for refused in ["file:///etc/passwd", "tidal://x"] {
        assert_eq!(opened(web_url(refused)), None, "{refused:?}");
    }
}
