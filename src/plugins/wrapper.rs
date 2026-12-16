//! Security wrapper for plugin code injected into CEF.
//!
//! Wraps plugin JS in an IIFE that:
//!   - Shadows dangerous globals (localStorage, eval, XMLHttpRequest, etc.)
//!   - Shadows sensitive globals (cefQuery, nativeInterface, IPC helpers, token globals)
//!   - Provides a controlled `fetch()` that routes through Rust (token injection, audit)
//!   - Provides a controlled `storage` API (per-plugin SQLite via IPC)
//!   - Tracks unload callbacks for cleanup, and runs only if the page's load registry
//!     (`early-runtime/plugin_loads.js`) grants its load id the url
//!
//! The real `window.cefQuery` is captured as a private `__cq` parameter -
//! used internally by the controlled APIs but not exposed to plugin code.
//!
//! ## Threat model & limitations
//!
//! This wrapper **reduces accidental token exposure** to third-party plugins.
//! It is **NOT a hard security boundary**.
//!
//! All plugins share the same V8 context as the TIDAL app. A determined malicious
//! plugin can bypass all IIFE-based protections because:
//!   - `document.defaultView` returns the real `Window` object
//!   - `window.window` and `window.self` also return the `Window`
//!   - Prototype chain traversal can reach unshadowed globals
//!   - No amount of JS-level shadowing can fully hide the real `Window`
//!
//! True plugin isolation would require separate V8 isolates, Web Workers,
//! or separate renderer processes.
//!
//! Current protections (defense in depth, weakest to strongest):
//!   1. IIFE parameter shadowing - blocks bare identifiers only (`cefQuery` blocked,
//!      `window.cefQuery` not)
//!   2. XHR/fetch prototype freeze - `Object.defineProperty` with `writable: false,
//!      configurable: false` (silent failure on reassignment in sloppy mode)
//!   3. Token never stored as JS global, nor taken from the page: it lives only in Rust
//!      `AppState`, from the token responses Rust itself filters
//!   4. `getCredentials()` / `getAuthHeaders()` removed from `@luna/lib` public API

/// Escape a string for safe embedding in a JS single-quoted string literal.
pub(super) fn escape_js(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('\'', "\\'")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\0', "\\0")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

/// Wrap plugin code in a security closure for CEF injection.
///
/// `plugin_id` - unique identifier (URL) for the plugin, used for storage namespace & audit.
/// `code` - already transpiled+bundled JS (no ES module syntax, ready for eval).
///
/// Returns a self-executing JS string safe to pass to `frame.execute_java_script()`.
pub fn wrap_plugin_code(
    plugin_id: &str,
    code: &str,
    load_id: u64,
    nonce: u64,
    capability: &str,
) -> String {
    let escaped_id = escape_js(plugin_id);
    // Escaped like the id. `random_capability` emits hex only, but the escape keeps a future
    // generator change from injecting into the surrounding JS string literal.
    let escaped_cap = escape_js(capability);

    // Template uses string concatenation to avoid format!() escaping hell with JS braces.
    // The IIFE parameters shadow dangerous globals - they receive `undefined` as arguments.
    let mut js = String::with_capacity(code.len() + 4096);

    // Pre-build ack request string with serde_json (no JS-side JSON.stringify dependency)
    let ack_request = serde_json::to_string(&serde_json::json!({
        "channel": "jsrt.plugin_ready",
        "args": [plugin_id, load_id.to_string(), nonce.to_string()]
    }))
    .unwrap_or_default();
    let escaped_ack = escape_js(&ack_request);

    // Outer (sloppy mode): shadows `eval` and `Function` as parameters.
    // Captures Promise.prototype.then + cefQuery + nonce BEFORE plugin code runs.
    js.push_str("(function(eval, Function) {\n");
    // Capture primitives in outer scope - plugin code can't reach these (shadowed below)
    js.push_str("var __pThen = Promise.prototype.then;\n");
    js.push_str("var __ackCq = window.cefQuery;\n");
    js.push_str("var __ackReq = '");
    js.push_str(&escaped_ack);
    js.push_str("';\n");
    // Claims the url for this load before any plugin line, after the captures so the replaced
    // instance's cleanup cannot patch them. No registry, or a newer load owns the url: no run.
    js.push_str("var __plBind = window.__pluginLoads && window.__pluginLoads.claim('");
    js.push_str(&escaped_id);
    js.push_str("', ");
    js.push_str(&load_id.to_string());
    js.push_str(");\nif (!__plBind) return;\n");
    // Inner IIFE is async to support top-level await (plugin .mjs files are ES modules).
    // __pThen, __ackCq, __ackReq are shadowed to undefined in the inner scope.
    js.push_str("__pThen.call(\n");
    // Sensitive globals are shadowed as parameters (receive undefined at call site).
    // This only blocks bare identifiers - window.X still works (shared V8 context limitation).
    js.push_str("(async function(__pid, __cq, __gen, __cap, __bind, localStorage, sessionStorage, XMLHttpRequest, indexedDB, caches, ServiceWorker, importScripts, __pThen, __ackCq, __ackReq, __LUNAR_CAPTURED_TOKEN__, __LUNAR_SEND_IPC__, __LUNAR_INVOKE_IPC__, __LUNAR_IPC_LISTENERS__, __LUNAR_IPC_ON__, __LUNAR_IPC_EMIT__, __LUNAR_CONFIG__, __LUNAR_SESSION_DELEGATE__, nativeInterface, cefQuery, __plBind) {\n");
    js.push_str("'use strict';\n");

    // Routes all network requests through Rust via cefQuery.
    // Rust injects the OAuth token and can filter/audit URLs.
    js.push_str(r#"
var fetch = function(input, init) {
    var url = typeof input === 'string' ? input : (input && input.url) || String(input);
    var opts = init || {};
    var method = opts.method == null ? 'GET' : opts.method;
    var headers = {};
    if (opts.headers) {
        if (Array.isArray(opts.headers)) {
            for (var i = 0; i < opts.headers.length; i++) headers[opts.headers[i][0]] = opts.headers[i][1];
        } else if (typeof opts.headers.entries === 'function') {
            for (var pair of opts.headers.entries()) headers[pair[0]] = pair[1];
        } else if (typeof opts.headers === 'object') {
            headers = opts.headers;
        }
    }
    return new Promise(function(resolve, reject) {
        __cq({
            request: JSON.stringify({ channel: 'plugin.fetch', args: [__pid, url, JSON.stringify({ method: method, headers: headers, body: opts.body == null ? null : opts.body })], id: String(++fetch.__seq), cap: __cap }),
            onSuccess: function(raw) {
                try {
                    var r = JSON.parse(raw);
                    // A body that is not UTF-8 comes as base64 (`ReplyBody` in fetch.rs).
                    var bytes = function() {
                        return r.bodyBase64 == null ? new TextEncoder().encode(r.body) : Uint8Array.fromBase64(r.bodyBase64);
                    };
                    var text = function() {
                        return r.bodyBase64 == null ? r.body : new TextDecoder().decode(bytes());
                    };
                    resolve({
                        ok: r.ok, status: r.status, statusText: r.statusText, url: r.url,
                        headers: new Headers(r.headers),
                        text: function() { return Promise.resolve(text()); },
                        json: function() { return Promise.resolve(JSON.parse(text())); },
                        arrayBuffer: function() { return Promise.resolve(bytes().buffer); },
                        clone: function() { return Object.assign({}, this); },
                        blob: function() { return Promise.resolve(new Blob([bytes()])); }
                    });
                } catch(e) { reject(e); }
            },
            onFailure: function(code, msg) {
                var err = new Error(msg);
                err.code = code;
                reject(err);
            }
        });
    });
};
fetch.__seq = 0;
"#);

    // Per-plugin key/value storage backed by Rust SQLite via IPC.
    js.push_str(r#"
var __idbKeyval = {
    get: function(key) {
        return new Promise(function(resolve, reject) {
            __cq({
                request: JSON.stringify({ channel: 'plugin.storage.get', args: [__pid, key], id: String(++__idbKeyval.__seq), cap: __cap }),
                onSuccess: function(raw) {
                    try { resolve(raw === '' ? undefined : JSON.parse(raw)); } catch(e) { resolve(raw); }
                },
                onFailure: function(code, msg) { reject(new Error(msg)); }
            });
        });
    },
    set: function(key, value) {
        return new Promise(function(resolve, reject) {
            __cq({
                request: JSON.stringify({ channel: 'plugin.storage.set', args: [__pid, key, JSON.stringify(value)], id: String(++__idbKeyval.__seq), cap: __cap }),
                onSuccess: function() { resolve(); },
                onFailure: function(code, msg) { reject(new Error(msg)); }
            });
        });
    },
    del: function(key) {
        return new Promise(function(resolve, reject) {
            __cq({
                request: JSON.stringify({ channel: 'plugin.storage.del', args: [__pid, key], id: String(++__idbKeyval.__seq), cap: __cap }),
                onSuccess: function() { resolve(); },
                onFailure: function(code, msg) { reject(new Error(msg)); }
            });
        });
    },
    keys: function() {
        return new Promise(function(resolve, reject) {
            __cq({
                request: JSON.stringify({ channel: 'plugin.storage.keys', args: [__pid], id: String(++__idbKeyval.__seq), cap: __cap }),
                onSuccess: function(raw) {
                    try { resolve(JSON.parse(raw)); } catch(e) { resolve([]); }
                },
                onFailure: function(code, msg) { reject(new Error(msg)); }
            });
        });
    },
    __seq: 0
};
"#);

    // The upstream build tool inlines `__ipcRenderer.invoke("__Luna.registerNative", ...)` straight
    // into a plugin's bundle, against the bare identifier. Shadowed here so that call carries the
    // capability this wrapper holds, which is the whole point: read off an argument instead, the
    // acting plugin's identity was only ever checked for naming something that exists.
    //
    // Built on `__cq` like the shims above rather than by delegating, to keep the capability in
    // this scope. Only the two methods acting on the caller's identity are rebound; the rest
    // forward to the page's object, registering a listener acting on nobody's identity and
    // forwarding keeping the unsubscribe those return.
    js.push_str(
        r#"
var __ipcRenderer = {
    invoke: function(channel) {
        var args = Array.prototype.slice.call(arguments, 1);
        return new Promise(function(resolve, reject) {
            __cq({
                request: JSON.stringify({ channel: channel, args: args, id: String(++__ipcRenderer.__seq), cap: __cap }),
                onSuccess: function(raw) { try { resolve(JSON.parse(raw)); } catch(e) { resolve(raw); } },
                onFailure: function(code, msg) { var err = new Error(msg); err.code = code; err.channel = channel; reject(err); }
            });
        });
    },
    send: function(channel) {
        var args = Array.prototype.slice.call(arguments, 1);
        __cq({ request: JSON.stringify({ channel: channel, args: args, cap: __cap }), onSuccess: function() {}, onFailure: function() {} });
    },
    on: function() { var r = window.__ipcRenderer; return r && r.on.apply(r, arguments); },
    once: function() { var r = window.__ipcRenderer; return r && r.once.apply(r, arguments); },
    onOpenUrl: function() { var r = window.__ipcRenderer; return r && r.onOpenUrl.apply(r, arguments); },
    __seq: 0
};
"#,
    );

    // Plugins register cleanup callbacks via onUnload(); the registry runs them on this load's
    // unload. Once unloaded, a plugin resuming from an await gets its late callbacks run at once.
    js.push_str(
        r#"
var __unloads = [];
var __dead = false;
var __expHost = null;
var __expMine = null;
var onUnload = function(fn) {
    if (typeof fn !== 'function') return;
    if (__dead) { try { fn(); } catch(e) { console.error('[plugin:unload]', __pid, e); } return; }
    __unloads.push(fn);
};
__bind(function() {
    __dead = true;
    for (var i = __unloads.length - 1; i >= 0; i--) {
        try { __unloads[i](); } catch(e) { console.error('[plugin:unload]', __pid, e); }
    }
    __unloads = [];
    if (__expHost && __expHost[__pid] === __expMine) delete __expHost[__pid];
});
__bind = undefined;
"#,
    );

    js.push_str("\n// --- Plugin: ");
    js.push_str(&escaped_id);
    js.push_str(" ---\n");
    js.push_str(code);
    js.push('\n');

    // strip_esm_syntax converts `export{F as Settings, T as unloads}` to
    // `var __exports = {Settings: F, unloads: T}`. We register this on window
    // for extractSettings() to read without re-executing the plugin.
    // Also wire the plugin's own unloads Set into our cleanup system.
    js.push_str(
        r#"
if (typeof __exports !== 'undefined') {
    // Only expose Settings - the sole export consumed by the bundle (extractSettings).
    // Other exports (unloads, internal state, functions) stay private to the IIFE scope.
    if (!__dead && __exports.Settings) {
        if (!window.__pluginExports) window.__pluginExports = {};
        __expHost = window.__pluginExports;
        __expMine = { Settings: __exports.Settings };
        __expHost[__pid] = __expMine;
    }
    if (__exports.unloads instanceof Set) {
        for (var __fn of __exports.unloads) onUnload(__fn);
    }
}
"#,
    );

    // Arguments: pluginId, cefQuery ref, load_id, capability, the registry's bind, then
    // undefined for all shadowed globals.
    // 10 original shadows (localStorage..importScripts, __pThen, __ackCq, __ackReq)
    // + 11 security shadows (__LUNAR_CAPTURED_TOKEN__..__LUNAR_SESSION_DELEGATE__, nativeInterface, cefQuery, __plBind)
    js.push_str("})('");
    js.push_str(&escaped_id);
    js.push_str("', window.cefQuery, ");
    js.push_str(&load_id.to_string());
    js.push_str(", '");
    js.push_str(&escaped_cap);
    js.push_str("', __plBind");
    js.push_str(
        ", undefined, undefined, undefined, undefined, undefined, undefined, undefined\
         , undefined, undefined, undefined\
         , undefined, undefined, undefined, undefined, undefined, undefined, undefined, undefined, undefined, undefined\
         , undefined)",
    );

    // Sent via .then() in the OUTER scope after the async IIFE fully resolves.
    // Uses captured __pThen (original Promise.prototype.then), __ackCq (original cefQuery),
    // and __ackReq (pre-serialized by Rust). All three are shadowed to undefined in the
    // inner IIFE; plugin code cannot access or forge them.
    // NOTE: This protects against self-spoofing by the current plugin. It does NOT protect
    // against cross-plugin spoofing (a previously loaded plugin could have patched globals
    // before this wrapper captured them). Full isolation would require separate V8 isolates.
    js.push_str(",\nfunction() {\n");
    js.push_str("__ackCq({ request: __ackReq, onSuccess: function(){}, onFailure: function(c,m){ console.error('[plugin:ready]',c,m); } });\n");
    js.push_str("});\n");

    // Passes undefined for eval and Function
    js.push_str("})(undefined, undefined);\n");

    js
}

#[cfg(test)]
#[path = "../../tests/unit/plugins/wrapper.rs"]
mod tests;
