// The text key TIDAL's error saga shows for each device failure its native player reports, by the
// event name Rust emits for it. A refusal showing the same key is dropped by TIDAL's banner reducer
// when TIDAL's own banner already stands, and the other way round.
const DEVICE_FAILURE_KEYS: Record<string, string> = {
    deviceformatnotsupported: "t-output-format-not-supported",
    devicelocked: "t-media-locked",
    devicenotfound: "t-device-not-found",
    deviceunknownerror: "t-device-unkown-error",
};

/**
 * The banner text for a refused exclusive mode, by the event name Rust emits and the platform;
 * undefined for any other event. Only Windows has a setting that turns the mode off.
 */
export function exclusiveRefusal(event: string | undefined): string | undefined {
    let reason: string;
    if (event === "deviceexclusiveinitfailed") reason = "The sound device could not be opened in this mode.";
    else if (event !== "deviceexclusivemodenotallowed") return undefined;
    else if (window.__TIDALUNAR_PLATFORM__ === "win32") reason = "It is turned off for this device in Windows.";
    else if (window.__TIDALUNAR_PLATFORM__ === "linux") reason = "It is not available for this output on this system.";
    else reason = "It is only available on Windows and Linux.";
    return `TidaLunar could not use exclusive mode.\n${reason}`;
}

/**
 * What a refusal's banner says: ours for a refused exclusive mode, TIDAL's key for another device
 * failure `cause` names, while TIDAL's dictionary still holds it (a renamed key would show raw), else
 * `message`. Never throws: a store not published yet has no dictionary to read.
 */
export function refusalMessage(store: () => { getState: () => any }, message: string, cause?: string): string {
    const exclusive = exclusiveRefusal(cause);
    if (exclusive !== undefined) return exclusive;
    const key = cause === undefined ? undefined : DEVICE_FAILURE_KEYS[cause];
    if (key === undefined) return message;
    try {
        const locale = store().getState()?.locale;
        // TIDAL renders its English dictionary overlaid by the current one, English always loaded.
        for (const bundle of ["en-us", locale?.currentBundleName]) {
            const text = locale?.bundles?.[bundle]?.i18n?.[key];
            if (typeof text === "string" && text !== "") return key;
        }
    } catch (_) {}
    return message;
}

// TIDAL's banner folds a line break into a space.
function keepLineBreaks(): void {
    if (document.querySelector("style[data-luna-banner]")) return;
    const style = document.createElement("style");
    style.dataset.lunaBanner = "";
    style.textContent = `[data-test="notification-message"] { white-space: pre-line; }`;
    document.head.append(style);
}

/**
 * TIDAL clears a "PLAYBACK" banner when the next track starts playing; an "OTHER" one stays until
 * the listener closes it.
 */
export function showErrorBanner(store: { dispatch: (action: unknown) => void }, category: "PLAYBACK" | "OTHER", message: string): void {
    if (message.includes("\n")) keepLineBreaks();
    store.dispatch({
        type: "message/MESSAGE_ERROR",
        payload: {
            id: Date.now(),
            category,
            severity: "ERROR",
            message,
        },
    });
}

const CONNECTION_LOST = "TidaLunar lost its internet connection.\nThe music may stop until it is back.";

// Once per loss: a repeat would reopen a notice the listener closed.
let lossTold = false;

/** The grey notice stays until the connection is back, which removes it and announces the return. */
export function showConnectionNotice(store: { dispatch: (action: unknown) => void }, online: boolean): void {
    if (online) {
        lossTold = false;
        store.dispatch({ type: "message/CLEAR_MESSAGES_BY_MESSAGE", payload: { message: CONNECTION_LOST } });
        store.dispatch({ type: "message/MESSAGE_INFO", payload: { id: Date.now(), category: "OTHER", severity: "INFO", message: "TidaLunar is back online." } });
        return;
    }
    if (lossTold) return;
    keepLineBreaks();
    store.dispatch({ type: "message/MESSAGE_WARN", payload: { id: Date.now(), category: "OTHER", severity: "WARN", message: CONNECTION_LOST } });
    // After the dispatch, which throws while the store is not there yet.
    lossTold = true;
}
