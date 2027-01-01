//! The body CEF holds for a request: read only as one element of bytes within a size cap, and
//! replaced by one that Rust wrote.

use cef::*;

use crate::ui::token_filter::userfree_to_string;

const CONTENT_TYPE: &str = "Content-Type";

/// The largest token body read. A legitimate one holds a 505-character code and a 128-character
/// verifier. No protocol bounds the body: the page picks its size.
const MAX_TOKEN_BODY: usize = 64 * 1024;

/// A token-endpoint body as CEF exposes it, judged before a byte of it is read.
pub(crate) enum TokenBody {
    /// No post data, or post data holding no element.
    Absent,
    /// One element of bytes: the form the SDK sends.
    Bytes(Vec<u8>),
    /// One element of bytes larger than a token request ever is: never read.
    Oversize,
    /// A blob, a stream, a file or several elements: what would leave cannot be read here.
    Unreadable,
}

/// The layout half of [`TokenBody`], apart from the CEF objects so a table can pin it.
#[derive(Debug, PartialEq, Eq)]
enum BodyLayout {
    Absent,
    OneBytes,
    Oversize,
    Unreadable,
}

/// `size` is the byte count of the first element, judged only when it is the one element of bytes.
fn body_layout(excluded: bool, kinds: &[Option<PostdataelementType>], size: usize) -> BodyLayout {
    match kinds {
        _ if excluded => BodyLayout::Unreadable,
        [] => BodyLayout::Absent,
        [Some(kind)] if *kind == PostdataelementType::BYTES && size > MAX_TOKEN_BODY => {
            BodyLayout::Oversize
        }
        [Some(kind)] if *kind == PostdataelementType::BYTES => BodyLayout::OneBytes,
        _ => BodyLayout::Unreadable,
    }
}

pub(in crate::ui::token_filter) fn read_token_body(req: &mut Request) -> TokenBody {
    let Some(post_data) = req.post_data() else {
        return TokenBody::Absent;
    };
    let count = post_data.element_count();
    // Several elements are refused unread: nothing is sized by a count the page picks.
    if count > 1 {
        return TokenBody::Unreadable;
    }
    let mut elements: Vec<Option<PostDataElement>> = vec![None; count];
    if count > 0 {
        post_data.elements(Some(&mut elements));
    }
    let kinds: Vec<_> = elements
        .iter()
        .map(|el| el.as_ref().map(|el| el.get_type()))
        .collect();
    // CEF asserts that only a bytes element is asked its byte count.
    let size = elements
        .first()
        .and_then(Option::as_ref)
        .filter(|el| el.get_type() == PostdataelementType::BYTES)
        .map_or(0, |el| el.bytes_count());
    match body_layout(post_data.has_excluded_elements() != 0, &kinds, size) {
        BodyLayout::Absent => TokenBody::Absent,
        BodyLayout::Oversize => TokenBody::Oversize,
        BodyLayout::Unreadable => TokenBody::Unreadable,
        BodyLayout::OneBytes => {
            let Some(el) = elements.into_iter().flatten().next() else {
                return TokenBody::Unreadable;
            };
            let n = el.bytes_count();
            let mut buf = vec![0u8; n];
            let read = if n == 0 {
                0
            } else {
                el.bytes(n, buf.as_mut_ptr())
            };
            buf.truncate(read);
            TokenBody::Bytes(buf)
        }
    }
}

/// The `Content-Type` TIDAL's SDK sends its token requests with, set by Rust on every body it sends.
const FORM_CONTENT_TYPE: &str = "application/x-www-form-urlencoded; charset=UTF-8";

/// Puts Rust's body and its `Content-Type` on the request, then reads both back: CEF reports no
/// failure of either. Only what reads back as written counts as sent. The URL is never touched
/// here, which would revert the body.
pub(super) fn exchange(req: &mut Request, body: &str) -> bool {
    let (Some(mut post_data), Some(mut el)) = (post_data_create(), post_data_element_create())
    else {
        return false;
    };
    let bytes = body.as_bytes();
    el.set_to_bytes(bytes.len(), bytes.as_ptr());
    if post_data.add_element(Some(&mut el)) == 0 {
        return false;
    }
    req.set_post_data(Some(&mut post_data));
    if !matches!(read_token_body(req), TokenBody::Bytes(sent) if sent == bytes) {
        return false;
    }
    let name = CefString::from(CONTENT_TYPE);
    req.set_header_by_name(Some(&name), Some(&CefString::from(FORM_CONTENT_TYPE)), 1);
    userfree_to_string(&req.header_by_name(Some(&name))) == FORM_CONTENT_TYPE
}

#[cfg(test)]
#[path = "../../../../tests/unit/ui/token_filter/request/body.rs"]
mod tests;
