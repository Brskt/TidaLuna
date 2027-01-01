//! React and the libraries TIDAL bundles beside it: the root factory, overlayscrollbars-react,
//! react-dnd and react-intersection-observer.

use super::cursor::Cursor;

/// Bind TIDAL's own `createRoot` to a global by tagging the assignment that
/// defines it: `X.createRoot=` becomes `X.createRoot=globalThis.__lunaCreateRoot=`.
/// Evaluating the module then leaves the host's root factory reachable whichever chunk the
/// bundler put it in: `render/src/modules.ts` completes a captured react-dom that lacks
/// `createRoot` from it, and `cache_heal.js` reads it as the sign that root factory ran. Only the
/// first assignment is tagged; the other mentions of the name are calls. Returns
/// `js` unchanged when the pattern is absent (a chunk that merely carries the
/// signal costs nothing).
pub(super) fn tag_create_root(js: &str) -> String {
    const NEEDLE: &str = ".createRoot";
    const TAG: &str = "globalThis.__lunaCreateRoot=";
    let bytes = js.as_bytes();
    let mut from = 0;
    while let Some(rel) = js[from..].find(NEEDLE) {
        let start = from + rel;
        from = start + NEEDLE.len();
        // A property of an identifier, not the tail of some longer name.
        let is_property = bytes[..start]
            .last()
            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'$');
        if !is_property {
            continue;
        }
        // An assignment, not a call or a comparison: one `=` with no `=` after it.
        let mut eq = from;
        while bytes.get(eq).is_some_and(u8::is_ascii_whitespace) {
            eq += 1;
        }
        if bytes.get(eq) != Some(&b'=') || bytes.get(eq + 1) == Some(&b'=') {
            continue;
        }
        let mut out = String::with_capacity(js.len() + TAG.len());
        out.push_str(&js[..=eq]);
        out.push_str(TAG);
        out.push_str(&js[eq + 1..]);
        return out;
    }
    js.to_string()
}

/// Library-only signals of the rewrites below (overlayscrollbars-react, react-dnd,
/// react-intersection-observer): TIDAL's own `<main data-overlayscrollbars-initialize>` has no hook.
pub(super) const OS_CONTENTS: &str = "data-overlayscrollbars-contents";
pub(super) const OS_VALID: &str = ".valid(";
pub(super) const DND_SOURCE: &str = "dragSource:(";
pub(super) const DND_RECONNECT: &str = "this.reconnectDragSource()";
pub(super) const IO_VISIBILITY: &str = "trackVisibility:";
pub(super) const IO_ONCE: &str = "triggerOnce:";

/// The slot `frontend/early-src/native_scroll.ts` pins, and the one the rewritten call reads.
const NATIVE_SCROLL_SLOT: &str = "globalThis.__lunaNativeScroll";

/// overlayscrollbars-react's init `let t=o.current;if(V.valid(t))return;let ..,u=()=>o.current=V(e,r,a);`:
/// the minifier renames the locals, not `.current;if(` or `.valid(`. Only the `V(` factory call moves
/// to the slot (`V` when it is absent). Every match; `js` comes back unchanged on none.
pub(super) fn native_scroll(js: &str) -> String {
    const HEAD: &str = "=>{let ";
    const INIT_REACH: usize = 160;
    let mut out = String::new();
    let mut copied = 0;
    let mut from = 0;
    while let Some(rel) = js[from..].find(HEAD) {
        from += rel + HEAD.len();
        let mut c = Cursor { js, at: from };
        let Some((factory_at, factory)) = (|| {
            let current = c.ident()?;
            c.lit("=")?;
            let holder = c.ident()?;
            c.lit(".current;if(")?;
            let factory = c.ident()?;
            c.lit(".valid(")?;
            c.same(current)?;
            c.lit("))return;let ")?;
            let init = format!("=()=>{holder}.current={factory}(");
            let rest = &js[c.at..];
            let statement = &rest[..rest.find(';').unwrap_or(rest.len())];
            let at = statement.find(&init).filter(|at| *at <= INIT_REACH)?;
            Some((c.at + at + init.len() - 1 - factory.len(), factory))
        })() else {
            continue;
        };
        out.push_str(&js[copied..factory_at]);
        out.push_str(&format!("({NATIVE_SCROLL_SLOT}||{factory})"));
        copied = factory_at + factory.len();
        from = copied;
    }
    if copied == 0 {
        return js.to_string();
    }
    out.push_str(&js[copied..]);
    out
}

/// react-dnd's `dragSource:(e,t)=>{this.clearDragSource(),..,this.reconnectDragSource()}` runs with null
/// then the node in one commit: a null reconnects in a microtask, once the node is back.
/// Every match; `js` comes back unchanged on none.
pub(super) fn settle_drag_source(js: &str) -> String {
    let mut out = String::new();
    let mut copied = 0;
    let mut from = 0;
    while let Some(rel) = js[from..].find(DND_SOURCE) {
        from += rel + DND_SOURCE.len();
        let mut c = Cursor { js, at: from };
        let Some((node, call_at)) = (|| {
            let node = c.ident()?;
            c.lit(",")?;
            c.ident()?;
            c.lit(")=>{this.clearDragSource(),")?;
            // The first brace after the head must be the closing one, preceded by the call.
            let body = &js[c.at..];
            let close = body.find(['{', '}'])?;
            (body.as_bytes()[close] == b'}').then_some(())?;
            body[..close].strip_suffix(DND_RECONNECT)?;
            Some((node, c.at + close - DND_RECONNECT.len()))
        })() else {
            continue;
        };
        out.push_str(&js[copied..call_at]);
        out.push_str(&format!(
            "{node}?{DND_RECONNECT}:queueMicrotask(()=>{DND_RECONNECT})"
        ));
        copied = call_at + DND_RECONNECT.len();
        from = copied;
    }
    if copied == 0 {
        return js.to_string();
    }
    out.push_str(&js[copied..]);
    out
}

/// useInView's `{threshold:..,triggerOnce:A,..}` then `.useEffect(()=>{if(P.current===void 0&&(..),X||!Y)return;`:
/// with `triggerOnce` and an element already seen (`P.current`) the effect does not observe again.
/// Every match; `js` comes back unchanged on none.
pub(super) fn once_in_view(js: &str) -> String {
    const HEAD: &str = "{threshold:";
    const EFFECT: &str = ".useEffect(()=>{if(";
    const REACH: usize = 300;
    let mut out = String::new();
    let mut copied = 0;
    let mut from = 0;
    while let Some(rel) = js[from..].find(HEAD) {
        from += rel + HEAD.len();
        let mut c = Cursor { js, at: from };
        let Some((insert_at, once, seen)) = (|| {
            c.ident()?;
            c.lit(",delay:")?;
            c.ident()?;
            c.lit(",trackVisibility:")?;
            c.ident()?;
            c.lit(",rootMargin:")?;
            c.ident()?;
            c.lit(",root:")?;
            c.ident()?;
            c.lit(",triggerOnce:")?;
            let once = c.ident()?;
            c.lit(",")?;
            let body = c.at;
            let mut end = (body + REACH + EFFECT.len()).min(js.len());
            while !js.is_char_boundary(end) {
                end -= 1;
            }
            js[body..end].match_indices(EFFECT).find_map(|(at, _)| {
                let mut d = Cursor {
                    js,
                    at: body + at + EFFECT.len(),
                };
                let seen = d.ident()?;
                d.lit(".current===void 0&&(")?;
                d.same(seen)?;
                d.lit(".current=")?;
                d.ident()?;
                d.lit("),")?;
                d.ident()?;
                d.lit("||!")?;
                d.ident()?;
                js[d.at..]
                    .starts_with(")return;")
                    .then_some((d.at, once, seen))
            })
        })() else {
            continue;
        };
        out.push_str(&js[copied..insert_at]);
        out.push_str(&format!("||{once}&&{seen}.current"));
        copied = insert_at;
        from = copied;
    }
    if copied == 0 {
        return js.to_string();
    }
    out.push_str(&js[copied..]);
    out
}

#[cfg(test)]
#[path = "../../../tests/unit/ui/module_capture/react.rs"]
mod tests;
