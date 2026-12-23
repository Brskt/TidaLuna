import { isStoreNotPublished } from "../../plugins/lib/src/redux/storeNotPublished";
import { sendIpc, invokeIpc } from "../ipc";
import type { MdnsDevice, MediaInfo, QueueLoadRequestData, RepeatMode } from "./types";

export function createTidalConnectController(getState: () => any) {
    // TIDAL holds the device picked in its list as `deviceToConnectTo` until a connect or an end
    // settles it. Its own reconnect of the persisted device sets none, and can run before the
    // store is published.
    const isPicked = (device: MdnsDevice): boolean => {
        try {
            return getState().remotePlayback?.deviceToConnectTo?.fullname === device.fullname;
        } catch (e) {
            if (!isStoreNotPublished(e)) throw e;
            return false;
        }
    };
    return {
        // TIDAL starts Connect only when this and `initialize` exist; events reach the store
        // through `setupConnectEventListeners`, leaving the delegate unused.
        registerDelegate() {},
        // The server URLs it passes are not forwarded: plugins can call this channel too, and
        // Rust knows TIDAL's hosts itself.
        initialize() {},
        discoverDevices() {
            sendIpc("connect.controller.discover");
        },
        refreshDevices() {
            sendIpc("connect.controller.refresh");
        },
        connectToDevice(device: MdnsDevice): Promise<unknown> {
            return invokeIpc("connect.controller.connect", device, isPicked(device));
        },
        disconnect(stopCasting: boolean): Promise<void> {
            return invokeIpc("connect.controller.disconnect", stopCasting);
        },
        // Only the account id is sent: Rust takes the token from its own store at cast time.
        setAuthentication(credentials: string) {
            sendIpc("connect.controller.set_auth", credentials);
        },
        loadMedia(rawMediaInfo: MediaInfo): Promise<unknown> {
            return invokeIpc("connect.controller.load_media", rawMediaInfo);
        },
        loadQueue(queueLoadRequestData: QueueLoadRequestData): Promise<unknown> {
            return invokeIpc("connect.controller.load_queue", queueLoadRequestData);
        },
        playNext(): Promise<void> {
            return invokeIpc("connect.controller.play_next");
        },
        playPrevious(): Promise<void> {
            return invokeIpc("connect.controller.play_previous");
        },
        playOrPause(): Promise<void> {
            return invokeIpc("connect.controller.play_or_pause");
        },
        seek(position: number): Promise<void> {
            return invokeIpc("connect.controller.seek", position);
        },
        selectQueueItem(mediaInfo: MediaInfo): Promise<void> {
            return invokeIpc("connect.controller.select_queue_item", mediaInfo);
        },
        refreshQueue(): Promise<void> {
            return invokeIpc("connect.controller.refresh_queue");
        },
        setVolume(level: number): Promise<void> {
            return invokeIpc("connect.controller.set_volume", level);
        },
        setMute(mute: boolean): Promise<void> {
            return invokeIpc("connect.controller.set_mute", mute);
        },
        setRepeatMode(repeatMode: RepeatMode): Promise<void> {
            return invokeIpc("connect.controller.set_repeat", repeatMode);
        },
        setShuffle(shuffle: boolean): Promise<void> {
            return invokeIpc("connect.controller.set_shuffle", shuffle);
        },
        updateQuality(quality: string): Promise<void> {
            return invokeIpc("connect.controller.update_quality", quality);
        },
    };
}
