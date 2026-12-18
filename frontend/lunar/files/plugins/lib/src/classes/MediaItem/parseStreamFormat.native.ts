// The original reads the stream itself. The page cannot: the format comes from what TIDAL answers,
// the size from a HEAD request Rust makes.
import type { PlaybackInfo } from "../../helpers";
import { invokeIpc } from "../../../../../src/ipc";

type StreamFormat = { bitsPerSample?: number; sampleRate?: number; duration?: number; codec?: string };

export const parseStreamFormat = async (playbackInfo: PlaybackInfo): Promise<{ format: StreamFormat; bytes?: number }> => {
	const format: StreamFormat = {
		bitsPerSample: playbackInfo.bitDepth || undefined,
		sampleRate: playbackInfo.sampleRate || undefined,
	};
	switch (playbackInfo.manifestMimeType) {
		case "application/vnd.tidal.bts":
			format.codec = playbackInfo.manifest.codecs || (playbackInfo.mimeType?.includes("flac") ? "flac" : undefined);
			break;
		case "application/dash+xml": {
			const audio = playbackInfo.manifest.tracks.audios[0];
			format.codec = audio?.codec;
			format.sampleRate = audio?.sampleRate ?? format.sampleRate;
		}
	}
	return { format, bytes: await getStreamBytes(playbackInfo) };
};

export const getStreamBytes = async (playbackInfo: PlaybackInfo): Promise<number | undefined> => {
	if (playbackInfo.manifestMimeType !== "application/vnd.tidal.bts") return undefined;
	const url = playbackInfo.manifest.urls?.[0];
	if (!url) return undefined;
	try {
		const result = await invokeIpc("proxy.head", url);
		if (result?.status >= 200 && result?.status < 300 && result?.contentLength > 0) return result.contentLength;
	} catch {}
	return undefined;
};
