// ImageOverrides wraps prototype members that audio-proxy (and any plugin) hooks as well. Its wrappers must
// sit on top of whatever is there when the first override is added, and removing an override must not
// take another script's hook away.
import { expect, mock, test } from "bun:test";

mock.module("../plugins/lib/src/index.safe", () => ({ libTrace: { withSource: () => ({ trace: () => {} }) }, unloads: new Set() }));

// happy-dom has no Media Session: the prototype needs an accessor, as in the browser
class FakeMediaSession {
	private current: unknown = null;
	get metadata() {
		return this.current;
	}
	set metadata(value: unknown) {
		this.current = value;
	}
}
class FakeMediaMetadata {
	artwork: { src: string }[];
	constructor(init: { artwork?: { src: string }[] }) {
		this.artwork = init.artwork ?? [];
	}
}
(globalThis as any).MediaSession = FakeMediaSession;
(globalThis as any).MediaMetadata = FakeMediaMetadata;
Object.defineProperty(navigator, "mediaSession", { value: new FakeMediaSession(), configurable: true });

const ID = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
const tidal = `https://resources.tidal.com/images/${ID.replaceAll("-", "/")}/640x640.jpg`;
const mine = "https://example.com/x.jpg";
const animated = "https://resources.tidal.com/videos/aaaaaaaa/bbbb/cccc/dddd/eeeeeeeeeeee/640x640.mp4";
const manifest = "https://audio.tidal.com/mediatracks/abc/0.mpd";

type Lib = typeof import("../plugins/lib/src/classes/ImageOverrides");
const members: [object, string][] = [
	[Element.prototype, "setAttribute"],
	[CSSStyleDeclaration.prototype, "setProperty"],
	[FakeMediaSession.prototype, "metadata"],
	[HTMLMediaElement.prototype, "src"],
	[HTMLImageElement.prototype, "src"],
	[HTMLImageElement.prototype, "srcset"],
	[HTMLSourceElement.prototype, "src"],
	[HTMLSourceElement.prototype, "srcset"],
];
const pristine = members.map(([owner, key]) => Object.getOwnPropertyDescriptor(owner, key)!);
// Each scenario evaluates the two modules afresh, in the order it names, on untouched prototypes
const fresh = async (order: "ours first" | "lib first") => {
	members.forEach(([owner, key], i) => Object.defineProperty(owner, key, pristine[i]));
	const tag = `?${order}-${Math.random()}`;
	const load = {
		ours: () => import(`../src/audio-proxy${tag}`),
		lib: () => import(`../plugins/lib/src/classes/ImageOverrides${tag}`) as Promise<Lib>,
	};
	if (order === "ours first") {
		await load.ours();
		return (await load.lib()).ImageOverrides;
	}
	const { ImageOverrides } = await load.lib();
	await load.ours();
	return ImageOverrides;
};

const proxied = () => {
	const audio: any = document.createElement("audio");
	audio.setAttribute("src", manifest);
	return audio._lunarProxy === true;
};
const hijacked = () => {
	const viaAttribute = document.createElement("source");
	viaAttribute.setAttribute("src", animated);
	const viaProperty = document.createElement("source");
	viaProperty.src = animated;
	return [viaAttribute, viaProperty].every((source) => source.getAttribute("src")!.startsWith("luna-cover://"));
};

for (const order of ["ours first", "lib first"] as const) {
	test(`${order}: our media src and cover hooks still run while an override exists and after it is removed`, async () => {
		const ImageOverrides = await fresh(order);
		expect([proxied(), hijacked()]).toEqual([true, true]);
		const remove = ImageOverrides.add(new Set(), ID, mine);
		expect([proxied(), hijacked()]).toEqual([true, true]);
		remove();
		expect([proxied(), hijacked()]).toEqual([true, true]);
	});
}

test("a hook put on a prototype after the first override survives the removal, and the next override cycle", async () => {
	const ImageOverrides = await fresh("ours first");
	const calls = { setAttribute: 0, setProperty: 0, imageSrc: 0, metadata: 0 };
	const remove = ImageOverrides.add(new Set(), ID, mine);

	const setAttribute = Element.prototype.setAttribute;
	Element.prototype.setAttribute = function (this: Element, name: string, value: string) {
		calls.setAttribute++;
		return setAttribute.call(this, name, value);
	};
	const setProperty = CSSStyleDeclaration.prototype.setProperty;
	CSSStyleDeclaration.prototype.setProperty = function (this: CSSStyleDeclaration, name: string, value: string | null, priority?: string) {
		calls.setProperty++;
		return setProperty.call(this, name, value, priority);
	};
	const src = Object.getOwnPropertyDescriptor(HTMLImageElement.prototype, "src")!;
	Object.defineProperty(HTMLImageElement.prototype, "src", {
		...src,
		set(this: HTMLImageElement, value: string) {
			calls.imageSrc++;
			src.set!.call(this, value);
		},
	});
	const metadata = Object.getOwnPropertyDescriptor(FakeMediaSession.prototype, "metadata")!;
	Object.defineProperty(FakeMediaSession.prototype, "metadata", {
		...metadata,
		set(this: FakeMediaSession, value: unknown) {
			calls.metadata++;
			metadata.set!.call(this, value);
		},
	});

	const touch = () => {
		const img = document.createElement("img");
		img.setAttribute("alt", "x");
		img.src = tidal;
		img.style.setProperty("--img", `url(${tidal})`);
		navigator.mediaSession.metadata = new FakeMediaMetadata({ artwork: [{ src: tidal }] }) as any;
		return img;
	};
	const seen = () => Object.values(calls).map((n) => n > 0);

	touch();
	expect(seen()).toEqual([true, true, true, true]);
	remove();
	Object.keys(calls).forEach((key) => ((calls as any)[key] = 0));
	const img = touch();
	expect(seen()).toEqual([true, true, true, true]);
	expect(img.getAttribute("src")).toBe(tidal);

	// A second cycle: the hook is still called, and the url is replaced once and put back
	const again = ImageOverrides.add(new Set(), ID, mine);
	Object.keys(calls).forEach((key) => ((calls as any)[key] = 0));
	const during = touch();
	expect(seen()).toEqual([true, true, true, true]);
	expect(during.getAttribute("src")).toBe(mine);
	expect((navigator.mediaSession.metadata as any).artwork[0].src).toBe(mine);
	const onScreen = document.createElement("img");
	onScreen.setAttribute("src", tidal);
	document.body.append(onScreen);
	again();
	expect(onScreen.getAttribute("src")).toBe(tidal);
	expect((navigator.mediaSession.metadata as any).artwork[0].src).toBe(tidal);
	Object.keys(calls).forEach((key) => ((calls as any)[key] = 0));
	touch();
	expect(seen()).toEqual([true, true, true, true]);
	onScreen.remove();
});
