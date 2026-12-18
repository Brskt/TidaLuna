import React from "react";

import { LunaPlugin } from "@luna/core";

import Typography from "@mui/material/Typography";

// The registry holds the host's plugins (`src/plugins/luna-plugin.ts`), which tell what a Reload found.
type HostPlugin = LunaPlugin & { onUpdateNote?: (callback: (note: string | undefined) => void) => () => void };

const onPluginsUpdated = (notify: () => void) => {
	window.addEventListener("luna:plugins-updated", notify);
	return () => window.removeEventListener("luna:plugins-updated", notify);
};

/** The Settings a running plugin registers: in Rust it runs apart, and registers them after its card is shown */
export const usePluginSettings = (plugin: LunaPlugin) =>
	React.useSyncExternalStore(
		onPluginsUpdated,
		React.useCallback(() => plugin.exports?.Settings, [plugin]),
	);

/** A move or a reinstall gives the url another object in the registry: the card follows it, or its Install would reinstall over the plugin the user has */
export const useFollowRegistry = (setPlugin: React.Dispatch<React.SetStateAction<LunaPlugin | undefined>>) =>
	React.useEffect(
		() =>
			onPluginsUpdated(() =>
				setPlugin((held) => {
					const live = held && LunaPlugin.plugins[held.url];
					return live && live !== held ? live : held;
				}),
			),
		[],
	);

// A note answers a Reload, or says why the live reload did not take a version: shown for a few
// seconds, then gone.
const useNote = (plugin: LunaPlugin | undefined) => {
	const [note, setNote] = React.useState<string>();
	React.useEffect(() => {
		let timer: ReturnType<typeof setTimeout> | undefined;
		const stop = (plugin as HostPlugin | undefined)?.onUpdateNote?.((next) => {
			clearTimeout(timer);
			setNote(next);
			if (next) timer = setTimeout(() => setNote(undefined), 6000);
		});
		return () => {
			clearTimeout(timer);
			stop?.();
		};
	}, [plugin]);
	return note;
};

/** `desc`, then the note of the last Reload and the libraries the plugin is or needs */
export const useHostDesc = (plugin: LunaPlugin | undefined, desc: React.ReactNode): React.ReactNode => {
	const note = useNote(plugin);
	const needs = plugin?.dependencyRequirements?.map(({ name }) => name) ?? [];
	const lines = [note, plugin?.isLibrary ? "Library" : undefined, needs.length > 0 ? `Depends on: ${needs.join(", ")}` : undefined];
	if (lines.every((line) => line === undefined)) return desc;
	return (
		<>
			{desc}
			{lines.map(
				(line) =>
					line !== undefined && (
						<Typography key={line} component="span" variant="caption" sx={{ display: "block", opacity: 0.7 }}>
							{line}
						</Typography>
					),
			)}
		</>
	);
};
