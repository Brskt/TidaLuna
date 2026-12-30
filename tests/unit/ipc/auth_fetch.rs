//! Tests for `src/ipc/plugin/auth_fetch.rs`, attached to it by `#[path]`.

use super::*;

// The page waits for the network on a 504 alone. Any other status refuses the track for good.
#[tokio::test]
async fn a_refused_connection_is_a_504_for_the_page_alone() {
    let request = OutboundRequest::from_object("http://127.0.0.1:1/", "{}").unwrap();
    let client = Egress::Shared.client().await.unwrap();
    let Err(e) = crate::plugins::fetch::plugin_fetch(client, "test", request, "").await else {
        panic!("nothing listens there");
    };
    assert_eq!(failure_status(&e, true), 504, "{e}");
    assert_eq!(failure_status(&e, false), 500, "{e}");
}
