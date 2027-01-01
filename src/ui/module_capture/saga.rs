//! TIDAL's sagas: the store's `put`, the volume a page load restores, and the stall watchdog.

use super::cursor::{Cursor, ident_end, ident_start, is_ident_byte};

/// The two halves of redux-saga's PUT runner `tap_saga_put` keys on, the signal for it as well.
pub(super) const SAGA_PUT: &str = ".put:";
pub(super) const SAGA_DISPATCH: &str = ".dispatch)(";

/// Route redux-saga's PUT effect through `globalThis.__lunaSagaPut` (why: `installSagaPutTap`,
/// exposeTidalInternals.ts).
///
/// The runner is library code, `(r?r.put:e.dispatch)(i)`: the minifier renames its locals but
/// not `.put` or `.dispatch`. Only the store arm is wrapped (a channel put is no store action),
/// called unbound as the pick called it. The first match is taken; `js` comes back unchanged
/// when there is none, and the host warns once no put ever arrived.
pub(super) fn tap_saga_put(js: &str) -> String {
    let bytes = js.as_bytes();
    let mut from = 0;
    while let Some(rel) = js[from..].find(SAGA_PUT) {
        let put = from + rel;
        from = put + SAGA_PUT.len();
        // `(` channel `?` channel `.put:`, both channels the same name.
        let chan_start = ident_start(bytes, put);
        if chan_start == put || chan_start < 2 || bytes[chan_start - 1] != b'?' {
            continue;
        }
        let test_end = chan_start - 1;
        let test_start = ident_start(bytes, test_end);
        if test_start == test_end || test_start == 0 || bytes[test_start - 1] != b'(' {
            continue;
        }
        if bytes[test_start..test_end] != bytes[chan_start..put] {
            continue;
        }
        // `env` `.dispatch)(` action `)`.
        let env_end = ident_end(bytes, from);
        if env_end == from || !js[env_end..].starts_with(SAGA_DISPATCH) {
            continue;
        }
        let action_start = env_end + SAGA_DISPATCH.len();
        let action_end = ident_end(bytes, action_start);
        if action_end == action_start || bytes.get(action_end) != Some(&b')') {
            continue;
        }
        let chan = &js[chan_start..put];
        let env = &js[from..env_end];
        let action = &js[action_start..action_end];
        let tapped = format!(
            "({chan}?{chan}.put:(__lunaPutAction=>globalThis.__lunaSagaPut\
             ?globalThis.__lunaSagaPut(__lunaPutAction,{env}.dispatch)\
             :(0,{env}.dispatch)(__lunaPutAction)))({action})"
        );
        let mut out = String::with_capacity(js.len() + tapped.len());
        out.push_str(&js[..test_start - 1]);
        out.push_str(&tapped);
        out.push_str(&js[action_end + 1..]);
        return out;
    }
    js.to_string()
}

/// The action the volume restore saga takes first, the signal for `route_volume_restore`.
pub(super) const RESTORE_ACTION: &str = "BOOTSTRAP_DONE";

/// Route TIDAL's page-load volume restore through `globalThis.__lunaRestoreVolume`.
///
/// After `take(BOOTSTRAP_DONE)` one saga reads the account's saved level
/// (`let e=yield call(read);if(!e)return;`) and puts back `e.mute`, `e.volume`, `e.volumeUnmute`
/// where they differ from the store, which would undo the one level this install plays. The read
/// is wrapped for the slot in `volume_restore.js`, which answers `null` once a level was chosen;
/// the saga's own guard reads that as nothing saved. The match keys on the action type and the
/// three fields, which the minifier keeps (the sibling saga that takes the same action first reads
/// no `volumeUnmute`). With no slot the read passes through; `js` comes back unchanged on no match.
pub(super) fn route_volume_restore(js: &str) -> String {
    const TAKE_END: &str = ");let ";
    const YIELD: &str = "=yield ";
    const GUARD_END: &str = ")return;";
    let bytes = js.as_bytes();
    let mut from = 0;
    while let Some(rel) = js[from..].find(RESTORE_ACTION) {
        let action = from + rel;
        from = action + RESTORE_ACTION.len();
        // The quote closing the action type, whichever one the minifier chose.
        if !matches!(bytes.get(from), Some(b'`' | b'"' | b'\''))
            || !js[from + 1..].starts_with(TAKE_END)
        {
            continue;
        }
        let saved_start = from + 1 + TAKE_END.len();
        let saved_end = ident_end(bytes, saved_start);
        if saved_end == saved_start || !js[saved_end..].starts_with(YIELD) {
            continue;
        }
        let call_start = saved_end + YIELD.len();
        let call_end = ident_end(bytes, call_start);
        if call_end == call_start || bytes.get(call_end) != Some(&b'(') {
            continue;
        }
        let read_start = call_end + 1;
        let read_end = ident_end(bytes, read_start);
        if read_end == read_start || bytes.get(read_end) != Some(&b')') {
            continue;
        }
        let saved = &js[saved_start..saved_end];
        let guard = format!(";if(!{saved}{GUARD_END}");
        if !js[read_end + 1..].starts_with(&guard) {
            continue;
        }
        // The rest of this saga, up to the next generator: the volume restore reads all three.
        let body_start = read_end + 1 + guard.len();
        let body_end = js[body_start..]
            .find("function*")
            .map_or(js.len(), |rel| body_start + rel);
        let body = &js[body_start..body_end];
        // A field, not the head of a longer one (`volume` in `volumeUnmute`) nor the tail of
        // another name ending in the saved one.
        let reads = |field: &str| {
            let needle = format!("{saved}.{field}");
            body.match_indices(&needle).any(|(at, _)| {
                let before = at.checked_sub(1).and_then(|i| body.as_bytes().get(i));
                let after = body.as_bytes().get(at + needle.len());
                !before.is_some_and(|b| is_ident_byte(*b))
                    && !after.is_some_and(|b| is_ident_byte(*b))
            })
        };
        if !(reads("mute") && reads("volume") && reads("volumeUnmute")) {
            continue;
        }
        let read = &js[read_start..read_end];
        let routed =
            format!("()=>(globalThis.__lunaRestoreVolume||(__lunaSaved=>__lunaSaved))({read}())");
        let mut out = String::with_capacity(js.len() + routed.len());
        out.push_str(&js[..read_start]);
        out.push_str(&routed);
        out.push_str(&js[read_end..]);
        return out;
    }
    js.to_string()
}

/// The type a refusal and TIDAL's own error path both put, the signal (with `timeout1:`) for
/// `end_stall_watchdog`: a chunk without it has no stop for the watchdog to take.
pub(super) const STOP_ACTION: &str = "playbackControls/STOP";
const STALL_STATE: &str = "STALLED";

/// End TIDAL's one second stall watchdog on a STOP, and on the error or PLAYING it ignores while
/// parked on the next IDLE: released later, it paints a spinner nothing clears.
///
/// Every TIDAL identifier comes from the matched saga; `js` comes back unchanged on no match.
pub(super) fn end_stall_watchdog(js: &str) -> String {
    let mut from = 0;
    while let Some(rel) = js[from..].find("function*") {
        let start = from + rel;
        from = start + "function*".len();
        let mut c = Cursor { js, at: from };
        let Some(rebuilt) = (|| {
            let name = c.ident()?;
            c.lit("(){let{timeout1:")?;
            let first = c.ident()?;
            c.lit("}=yield ")?;
            let race = c.ident()?;
            c.lit("({error:")?;
            let take = c.ident()?;
            c.lit("(")?;
            let error = c.ident()?;
            c.lit("),playing:")?;
            c.same(take)?;
            c.lit("(")?;
            let playing = c.ident()?;
            c.lit("),timeout1:")?;
            let delay = c.ident()?;
            c.lit("(1e3),transition:")?;
            c.same(take)?;
            c.lit("(")?;
            let transition = c.ident()?;
            c.lit(")});if(")?;
            c.same(first)?;
            c.lit("){yield ")?;
            let put = c.ident()?;
            c.lit("(")?;
            let set_state = c.ident()?;
            c.lit("(")?;
            let quote = c.quoted(STALL_STATE)?;
            c.lit(")),yield ")?;
            c.same(take)?;
            c.lit("(")?;
            let idle = c.ident()?;
            c.lit(");let{timeout2:")?;
            let second = c.ident()?;
            c.lit("}=yield ")?;
            c.same(race)?;
            c.lit("({error:")?;
            c.same(take)?;
            c.lit("(")?;
            c.same(error)?;
            c.lit("),playing:")?;
            c.same(take)?;
            c.lit("(")?;
            c.same(playing)?;
            c.lit("),timeout2:")?;
            c.same(delay)?;
            c.lit("(1e3)});")?;
            c.same(second)?;
            c.lit("&&(yield ")?;
            c.same(put)?;
            c.lit("(")?;
            c.same(set_state)?;
            c.lit("(")?;
            if c.quoted(STALL_STATE)? != quote {
                return None;
            }
            c.lit(")))}}")?;
            let stop = format!("stop:{take}(__lunaStop=>__lunaStop.type===\"{STOP_ACTION}\")");
            let stalled = format!("{put}({set_state}({quote}{STALL_STATE}{quote}))");
            let ends = format!(
                "error:{take}({error}),playing:{take}({playing}),transition:{take}({transition}),{stop}"
            );
            Some(format!(
                "function*{name}(){{let{{timeout1:{first}}}=yield {race}({{timeout1:{delay}(1e3),{ends}}});\
                 if({first}){{yield {stalled};\
                 let{{idle:__lunaIdle}}=yield {race}({{idle:{take}({idle}),error:{take}({error}),\
                 playing:{take}({playing}),{stop}}});if(!__lunaIdle)return;\
                 let{{timeout2:{second}}}=yield {race}({{timeout2:{delay}(1e3),{ends}}});\
                 {second}&&(yield {stalled})}}}}"
            ))
        })() else {
            continue;
        };
        let mut out = String::with_capacity(js.len() + rebuilt.len());
        out.push_str(&js[..start]);
        out.push_str(&rebuilt);
        out.push_str(&js[c.at..]);
        return out;
    }
    js.to_string()
}

#[cfg(test)]
#[path = "../../../tests/unit/ui/module_capture/saga.rs"]
mod tests;
