// What this page needs of TIDAL's playback info to load a track into Rust itself. Apart from the lib's
// `getPlaybackInfo`, which is the plugins': its DASH parser names a codec family, and only the exact
// profile says whether Rust can decode the stream.

import { invokeIpc } from "./ipc";

export type DashStream = { initUrl: string; segmentUrls: string[]; codec: string; sampleRate?: number; bandwidth?: number };

/** `undefined` when TIDAL serves nothing. Rejects when Rust refuses the manifest (`player.parse_dash`). */
export async function getStreamInfo(productId: string, audioQuality: string): Promise<any> {
    const { TidalApi } = require("../plugins/lib/src/classes/TidalApi");
    const info = await TidalApi.playbackInfo(productId, audioQuality);
    if (info === undefined) return undefined;
    const manifest = atob(info.manifest);
    switch (info.manifestMimeType) {
        case "application/vnd.tidal.bts": {
            const bts = JSON.parse(manifest);
            return { ...info, manifest: bts, mimeType: bts.mimeType };
        }
        case "application/dash+xml":
            return { ...info, manifest: (await invokeIpc("player.parse_dash", manifest)) as DashStream, mimeType: "audio/mp4" };
        default:
            throw new Error(`Unsupported Stream Info manifest mime type: ${info.manifestMimeType}`);
    }
}
