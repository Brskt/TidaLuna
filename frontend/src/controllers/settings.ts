import { showErrorBanner } from "../banner";
import { invokeIpc } from "../ipc";

// TIDAL's Startup and close-to-tray switches, which it reads here as its page boots. Rust holds
// their state: the system's login entry, the tray.

const ask = (channel: string): Promise<boolean> =>
    invokeIpc(channel).then(
        (on) => on === true,
        (e) => {
            console.error(`[settings] ${channel} failed:`, e);
            return false;
        },
    );

const appStore = () => require("../../plugins/lib/src/redux/store").store;

const showDesktop = (change: { autoStartMode?: number; closeToTray?: boolean }) => {
    const store = appStore();
    const desktop = store.getState().settings?.desktop;
    store.dispatch({ type: "settings/DESKTOP_SETTINGS_UPDATED", payload: { ...desktop, ...change } });
};

// One click: Rust acts and answers the state it reads back. Anything but the state asked puts the
// switch back and says why.
const apply = async (
    channel: string,
    on: boolean,
    putBack: (actual: boolean) => void,
    refusal: (why?: string) => string,
) => {
    let actual = !on;
    let why: string | undefined;
    try {
        actual = (await invokeIpc(channel, on)) === true;
    } catch (e) {
        console.error(`[settings] ${channel} failed:`, e);
        why = (e as Error).message;
    }
    if (actual === on) return;
    putBack(actual);
    showErrorBanner(appStore(), "OTHER", refusal(why));
};

export const createUserSettings = () => {
    const others = new Map<string, any>();
    // TIDAL's toggle reads this and writes its opposite: it has to answer in the same tick, or two
    // quick clicks both read the old value. A promise only until Rust's first answer is in.
    let closeToTray: boolean | Promise<boolean> = ask("settings.close_to_tray_state");
    const first = closeToTray;
    first.then((on) => {
        if (closeToTray === first) closeToTray = on;
    });

    return {
        get: (key: string) => {
            if (key === "autostart") return ask("settings.autostart_state").then(Number);
            if (key === "closeToTray") return closeToTray;
            return others.get(key);
        },
        set: (key: string, value: any) => {
            if (key === "autostart") {
                void apply(
                    "settings.set_autostart",
                    !!value,
                    (actual) => showDesktop({ autoStartMode: Number(actual) }),
                    (why) =>
                        why
                            ? `TidaLunar could not change its launch at login: ${why}.`
                            : "Launch at login is switched off in your system's startup apps.",
                );
            } else if (key === "closeToTray") {
                closeToTray = !!value;
                void apply(
                    "settings.set_close_to_tray",
                    !!value,
                    (actual) => {
                        closeToTray = actual;
                        showDesktop({ closeToTray: actual });
                    },
                    () => "TidaLunar could not create its tray icon.",
                );
            } else {
                others.set(key, value);
            }
        },
    };
};
