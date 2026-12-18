import { unloads } from "../../index.safe";
import * as redux from "../../redux";
import { TidalApi } from "../TidalApi";

/** Resolves exactly the id asked for, from the store if TIDAL has it and the network if not. */
async function load(itemId: redux.ItemId, contentType: redux.ContentType): Promise<redux.MediaItem | undefined> {
	// The dispatch makes TIDAL fetch on our behalf: it spends from the budget of our own requests.
	await TidalApi.rateGate.pass();
	// `failSilently`: TIDAL shows its missing-item toast for a failed load unless told not to.
	redux.actions["content/LOAD_SINGLE_MEDIA_ITEM"]({ id: itemId, itemType: contentType, fetchOptions: { failSilently: true } });
	// The item is read out of the store under its own key: the action that announces a load does not
	// say whose load it was, and waiting on it needs one lock for every caller.
	const mediaItem = await redux.awaitStoreValue((state) => state.content.mediaItems[itemId as keyof redux.Content["mediaItems"]], unloads);
	if (mediaItem !== undefined) return mediaItem;

	// A track unavailable in this account's region ends here on every call. A video has no single-item
	// endpoint to ask.
	if (contentType !== "track") return undefined;
	const track = await TidalApi.track(itemId);
	return track && ({ type: contentType, item: track } as redux.MediaItem);
}

/** The original's `fetchMediaItem`, which waits for the action. */
export async function loadMediaItem(itemId: redux.ItemId, contentType: redux.ContentType): Promise<redux.MediaItem | undefined> {
	// Suppress missing content warning when programmatically loading mediaItems
	const clearWarnCatch = redux.intercept("message/MESSAGE_WARN", unloads, (message) => {
		if (message?.message === "The content is no longer available") return true;
	});
	try {
		// Asked first: a replacement means TIDAL no longer serves this id. One hop, two tracks may name
		// each other.
		const standIn = redux.replacementTrackId(redux.store.getState(), itemId);
		return (standIn && (await load(standIn, contentType))) || (await load(itemId, contentType));
	} finally {
		clearWarnCatch();
	}
}
