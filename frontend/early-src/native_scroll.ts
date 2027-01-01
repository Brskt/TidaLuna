// Page side of the OverlayScrollbars rewrite (module_capture/react.rs `native_scroll`): the stub comes
// from upstream's nativeScrollbars.ts, pinned here before any chunk or plugin can take the slot.
import "../render/src/nativeScrollbars";

const slot = "__lunaNativeScroll";
Object.defineProperty(globalThis, slot, {
	value: (<Record<string, unknown>>globalThis)[slot],
	writable: false,
	configurable: false,
	enumerable: false,
});
