//! Tests for `src/ui/token_filter/request/body.rs`, attached to it by `#[path]`.

use super::*;

/// Only one element of bytes is read, up to the cap; anything else CEF holds is refused, never
/// read in part.
#[test]
fn only_one_element_of_bytes_within_the_cap_is_a_readable_body() {
    let bytes = Some(PostdataelementType::BYTES);
    for (excluded, kinds, size, expected) in [
        (false, vec![], 0, BodyLayout::Absent),
        (false, vec![bytes], 0, BodyLayout::OneBytes),
        (false, vec![bytes], MAX_TOKEN_BODY, BodyLayout::OneBytes),
        (false, vec![bytes], MAX_TOKEN_BODY + 1, BodyLayout::Oversize),
        (true, vec![bytes], 0, BodyLayout::Unreadable),
        (true, vec![], 0, BodyLayout::Unreadable),
        (
            false,
            vec![Some(PostdataelementType::FILE)],
            MAX_TOKEN_BODY + 1,
            BodyLayout::Unreadable,
        ),
        (false, vec![bytes, bytes], 0, BodyLayout::Unreadable),
        (false, vec![None], 0, BodyLayout::Unreadable),
    ] {
        assert_eq!(
            body_layout(excluded, &kinds, size),
            expected,
            "{excluded} {kinds:?} {size}"
        );
    }
}
