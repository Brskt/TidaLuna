// Plugin loads: one live instance per plugin url, decided by load id, and the acks each load sends
// Wrapped code and unloads carry Rust's rising load id and reach the page in any order: a load
// runs only above every id seen for its url, once the instance it replaces is unloaded.

var _plRecords = Object.create(null);

// The bind it returns gives the instance's unload hook; null means a newer id owns the url.
function _plClaim(url, id) {
    var cur = _plRecords[url];
    if (cur !== undefined && cur.id >= id) return null;
    if (cur !== undefined && cur.unload) {
        var prev = cur.unload;
        cur.unload = null;
        try { prev(); } catch (e) { console.error('[plugin:unload]', url, e); }
    }
    var rec = { id: id, unload: null };
    _plRecords[url] = rec;
    return function(fn) {
        if (rec.id === id && typeof fn === 'function') rec.unload = fn;
    };
}

// Unloads the instance of this id or older. Arriving before its load, it leaves the id behind
// so that load is refused.
function _plUnload(url, id) {
    var rec = _plRecords[url];
    if (rec === undefined) {
        _plRecords[url] = { id: id, unload: null };
        return;
    }
    if (rec.id > id) return;
    var hook = rec.unload;
    rec.id = id;
    rec.unload = null;
    if (hook) {
        try { hook(); } catch (e) { console.error('[plugin:unload]', url, e); }
    }
}

// Taken before any page script runs: no plugin can have patched them, and the acks go out through
// these alone.
var _plApply = Reflect.apply;
var _plThen = Promise.prototype.then;
var _plDefine = Object.defineProperty;
var _plStringify = JSON.stringify;
var _plString = String;
var _plSlice = String.prototype.slice;
var _plWellFormed = String.prototype.toWellFormed;
var _plCq = window.cefQuery;

function _plSend(request, tag) {
    _plCq({
        request: request,
        onSuccess: function() {},
        onFailure: function(code, msg) { try { console.error(tag, code, msg); } catch (e) {} }
    });
}

// At most 300 units and well formed: a lone surrogate leaves JSON.stringify an escape that the
// host's parser refuses.
function _plReason(e) {
    try {
        var text = _plString(e && e.message !== undefined ? e.message : e);
        return _plApply(_plWellFormed, _plApply(_plSlice, text, [0, 300]), []);
    } catch (x) {
        return '';
    }
}

// Sends `ready` once `done` fulfils, `head` and the reason once it rejects. `then` reads
// `done.constructor` and then `Symbol.species`, which a plugin can patch: an own undefined
// `constructor` ends that lookup at the default.
function _plSettle(done, ready, head) {
    _plApply(_plDefine, undefined, [done, 'constructor', { __proto__: null, value: undefined }]);
    _plApply(_plThen, done, [
        function() { _plSend(ready, '[plugin:ready]'); },
        function(e) {
            _plSend(head + ',' + _plStringify(_plReason(e)) + ']}', '[plugin:start]');
            try { console.error('[plugin:start]', e); } catch (x) {}
        }
    ]);
}

// Frozen and fixed: a plugin can call these, not replace them or reach the records.
Object.defineProperty(self, '__pluginLoads', {
    value: Object.freeze({ claim: _plClaim, unload: _plUnload, settle: _plSettle })
});
