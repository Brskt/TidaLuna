// Shows the device that casts to this PC, above TIDAL's sound outputs and on the button that opens them.
// TIDAL has no state for it: `remotePlayback/DEVICE_CONNECTED` would make the page that device's remote.
// The page's nodes are found by `data-test`: without these, the list stays as TIDAL draws it.

import type { ShownCast } from "./types";

const OUTPUT_BUTTON = `button[data-test="select-device"]`;
const OUTPUT_ROW = `[data-test="output-device"]`;

const STYLE = `
[data-luna-cast-button] svg:not([data-luna-cast]) { display: none; }
[data-luna-cast-button] svg[data-luna-cast] { color: var(--wave-color-solid-accent-fill, #3fe); }
[data-luna-cast-outputs] svg:has(> use[href="#general__checkmark"]) { display: none; }
[data-luna-cast-section] { padding-bottom: 0; }
[data-luna-cast-row], [data-luna-cast-row]:hover { background: none; cursor: default; }
[data-luna-cast-name] { unicode-bidi: isolate; }
[data-luna-cast-check] { display: flex; width: 24px; height: 24px; color: var(--wave-color-solid-accent-fill, #3fe); }
[data-luna-cast-check] svg { width: 14px; height: 24px; }
`;

let shown: ShownCast | null = null;
let observer: MutationObserver | undefined;
/** TIDAL's open tooltip: the text node rewritten during a cast, and the label to put back. */
let tooltip: { text: Node; label: string } | undefined;

export const shownCast = (): ShownCast | null => shown;

// Whether Rust's latest state was a cast's. A live session alone takes no player.
let playing = false;
export const noteCastState = (cast: boolean): void => {
	playing = cast;
};
/** Whether the cast shown owns the player. A connected phone may never cast. */
export const castOwnsPlayer = (): boolean => playing && shown !== null;

type Store = {
	dispatch: (action: { type: string; payload?: unknown }) => void;
	getState: () => any;
};

let page: Store | undefined;

/** The device's name: its own, else the one in the account's device list, which TIDAL can load after the cast began. */
function nameOf(cast: ShownCast | null): string | undefined {
	if (cast?.name) return cast.name;
	if (!cast?.device) return undefined;
	const listed = page?.getState().user?.clients?.find((client: { uniqueKey?: string; name?: string }) => client.uniqueKey === cast.device);
	return listed?.name || undefined;
}

/** Whether an open list holds the cast's row. */
const rowPlaced = (): boolean => observer !== undefined && document.querySelector("[data-luna-cast-section]") !== null;

export function showCast(store: Store, cast: ShownCast | null): void {
	const before = rowPlaced();
	page = store;
	// A new cast has played nothing, and the latest state can be the end of the one before.
	if (cast?.id !== shown?.id) playing = false;
	shown = cast;
	if (cast === null) clear();
	else watch();
	// TIDAL places the list by its height when it opens, and again only on this action.
	if (rowPlaced() !== before) store.dispatch({ type: "contextMenu/UPDATE_POSITION", payload: { time: Date.now() } });
}

function watch(): void {
	if (observer === undefined) {
		const style = document.createElement("style");
		style.dataset.lunaCast = "";
		style.textContent = STYLE;
		document.head.append(style);
		observer = new MutationObserver(place);
		observer.observe(document.body, { childList: true, subtree: true });
	}
	place();
}

function clear(): void {
	if (observer === undefined) return;
	observer.disconnect();
	observer = undefined;
	if (tooltip) setText(tooltip.text, tooltip.label);
	tooltip = undefined;
	document.querySelectorAll("[data-luna-cast]").forEach((node) => node.remove());
	for (const mark of ["data-luna-cast-button", "data-luna-cast-outputs"]) {
		document.querySelectorAll(`[${mark}]`).forEach((node) => node.removeAttribute(mark));
	}
}

// Runs on every change of the page, its own included: it writes only what differs, or it would
// never stop.
function place(): void {
	const button = document.querySelector<HTMLElement>(OUTPUT_BUTTON);
	if (button) {
		placeIcon(button);
		placeTooltip(button);
	}
	const row = document.querySelector<HTMLElement>(OUTPUT_ROW);
	if (row) placeRow(row);
}

/** An icon of TIDAL's sprite, with the class of `like`, an icon of the page: that class sets the fill. */
const icon = (name: string, like: Element | null): SVGElement => {
	const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
	svg.setAttribute("class", like?.getAttribute("class") ?? "");
	svg.setAttribute("viewBox", "0 0 24 24");
	const use = document.createElementNS("http://www.w3.org/2000/svg", "use");
	use.setAttribute("href", `#${name}`);
	svg.append(use);
	return svg;
};

function setText(node: Node | null | undefined, text: string): void {
	if (node && node.textContent !== text) node.textContent = text;
}

function placeIcon(button: HTMLElement): void {
	if (button.querySelector("svg[data-luna-cast]")) return;
	const own = button.querySelector("svg");
	if (!own) return;
	const connect = icon("player__tidal-connect", own);
	connect.dataset.lunaCast = "";
	own.after(connect);
	button.dataset.lunaCastButton = "";
}

function placeTooltip(button: HTMLElement): void {
	if (!tooltip?.text.isConnected) tooltip = openTooltip(button);
	if (tooltip) setText(tooltip.text, `Controlled by ${nameOf(shown) ?? "another device"}`);
}

// TIDAL's tooltip is open while the button's `aria-describedby` names it, and its text is the button's label.
function openTooltip(button: HTMLElement): typeof tooltip {
	const id = button.getAttribute("aria-describedby");
	const label = button.getAttribute("aria-label");
	const open = id ? document.getElementById(id) : null;
	if (!open || !label) return undefined;
	const texts = document.createTreeWalker(open, NodeFilter.SHOW_TEXT);
	for (let text = texts.nextNode(); text; text = texts.nextNode()) {
		if (text.nodeValue === label) return { text, label };
	}
	return undefined;
}

function placeRow(output: HTMLElement): void {
	const outputs = output.parentElement;
	const menu = outputs?.parentElement;
	if (!outputs || !menu) return;
	const name = nameOf(shown) ?? "Another device";
	const placed = menu.querySelector("[data-luna-cast-section]");
	if (placed) {
		setText(placed.querySelector("[data-luna-cast-name]"), name);
		if (placed.nextElementSibling !== outputs) outputs.before(placed);
		return;
	}

	// Same boxes and classes as TIDAL's own section, a `div` for its row: it is not to be clicked.
	const section = outputs.cloneNode(false) as HTMLElement;
	section.dataset.lunaCast = "";
	section.dataset.lunaCastSection = "";
	const header = output === outputs.firstElementChild ? null : outputs.firstElementChild?.cloneNode(true);
	if (header) {
		setText((header as Element).querySelector("span") ?? header, "TIDAL connect");
		section.append(header);
	}

	const row = document.createElement("div");
	row.className = output.className;
	row.dataset.lunaCastRow = "";
	const left = output.firstElementChild?.cloneNode(false) as HTMLElement | undefined;
	const own = output.querySelector("svg");
	left?.append(icon("player__tidal-connect", own));
	const titleOf = output.querySelector(`[data-test="contextmenu-item-title"]`);
	const inner = titleOf?.parentElement?.cloneNode(false) as HTMLElement | undefined;
	const title = titleOf?.cloneNode(false) as HTMLElement | undefined;
	if (!left || !inner || !title) return;
	title.removeAttribute("data-test");
	title.dataset.lunaCastName = "";
	title.textContent = name;
	inner.append(title);
	const check = document.createElement("span");
	check.dataset.lunaCastCheck = "";
	check.append(icon("general__checkmark", own));
	row.append(left, inner, check);
	section.append(row);

	outputs.dataset.lunaCastOutputs = "";
	outputs.before(section);
}
