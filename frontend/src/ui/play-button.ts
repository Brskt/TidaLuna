// TIDAL draws its loading ring over the play button until the pointer has hovered the button, and the
// ring takes the clicks: a wait for the network could not be paused.
const STYLE = `svg:has(+ :is(button[data-test="play"], button[data-test="pause"])) { pointer-events: none; }`;

export function letClicksThroughTheRing(): void {
    const style = document.createElement("style");
    style.dataset.lunaPlayButton = "";
    style.textContent = STYLE;
    document.head.append(style);
}
