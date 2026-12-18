import type * as redux from "../../redux";
import { PlayState } from "../PlayState";
import type { MediaFormat } from "./MediaItem";

type Answering = { answersTo(itemId: redux.ItemId | undefined): boolean };
type RustFormat = { sampleRate?: number; bitDepth?: number; codec?: string; bytes?: number };

const waitMs = 5000;

const playing = (): redux.ItemId | undefined => (window as any).__LUNAR_CURRENT_PRODUCT_ID__ ?? PlayState.playbackContext?.actualProductId;

// Rust tells the format of the track it plays once per load: a track just loaded has none yet.
async function told(field: keyof RustFormat): Promise<RustFormat | undefined> {
	const held = (): RustFormat | undefined => (window as any).__LUNAR_MEDIA_FORMAT__;
	if (held()?.[field]) return held();
	const waited = await Promise.race([
		(window as any).__LUNAR_AWAIT_MEDIA_FORMAT__?.() as Promise<RustFormat> | undefined,
		new Promise<undefined>((resolve) => setTimeout(resolve, waitMs)),
	]);
	const format = waited ?? held();
	return format?.[field] ? format : undefined;
}

/** The size of `item`'s stream, known for the playing track only. */
export async function rustBytes(item: Answering): Promise<number | undefined> {
	return item.answersTo(playing()) ? (await told("bytes"))?.bytes : undefined;
}

/** The format of `item` as Rust plays it, for a track TIDAL gives no playback info for. */
export async function rustFormat(item: Answering): Promise<MediaFormat | undefined> {
	const current = playing();
	if (current !== undefined && !item.answersTo(current)) return undefined;
	const format = await told("sampleRate");
	return (
		format && {
			sampleRate: format.sampleRate,
			bitDepth: format.bitDepth || undefined,
			codec: format.codec?.toLowerCase(),
			bytes: format.bytes || undefined,
		}
	);
}

/** True when asking again cannot complete `format`: the size it lacks comes from Rust, for the playing track. */
export const isSettled = (format: MediaFormat, item: Answering): boolean =>
	format.sampleRate !== undefined && format.codec !== undefined && format.bytes === undefined && !item.answersTo(playing());
