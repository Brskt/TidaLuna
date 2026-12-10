import { sendIpc, isLoginCallback } from "../ipc";

export const createApplicationController = () => {
    let delegate: any = null;


    window.__TIDAL_CALLBACKS__ = window.__TIDAL_CALLBACKS__ || {};
    window.__TIDAL_CALLBACKS__.application = {
        trigger: (method: string, ...args: any[]) => {
            if (delegate && delegate[method]) {
                delegate[method](...args);
            }
        }
    };

    return {
        // TIDAL's own updater; ours replaces it. Its toast, the only caller, is never raised.
        applyUpdate: () => {},
        // TIDAL's hourly tick: our check runs in its place.
        checkForUpdatesSilently: () => sendIpc("updater.check.silently"),
        getDesktopReleaseNotes: () => JSON.stringify({}),
        getPlatform: () => window.__TIDALUNAR_PLATFORM__,
        getPlatformTarget: () => "standalone",
        // Seconds, like the official `process.uptime()`: the page's own clock runs on its differences.
        getProcessUptime: () => performance.now() / 1000,
        // Our build, never an official one: the page puts it in About and in TIDAL's error telemetry.
        getVersion: () => window.__TIDALUNAR_HOST_VERSION__ || "TidaLunar",
        getWindowsVersionNumber: () => Promise.resolve("10.0.0"),
        ready: () => {
            if (isLoginCallback()) return;
            sendIpc("web.loaded");
        },
        // TIDAL's own updater, as `applyUpdate`.
        reenableAutoUpdater: () => {},
        registerDelegate: (d: any) => { delegate = d; },
        reload: () => window.location.reload(),
        // Told to TIDAL's own updater, which ours replaces; nothing here reads it.
        setWebVersion: (_v: string) => {},
    };
};
