import React from "react";
import { createRoot } from "react-dom/client";

import Stack from "@mui/material/Stack";
import TuneIcon from "@mui/icons-material/Tune";

import { wireAudioCache } from "../audioCache/store";
import { UpdateToast } from "../components/UpdateToast";
import { setupDeviceDialogToggles } from "../DeviceDialogToggles";
import { unloads } from "../index.safe";
import { LunaMuiThemeProvider } from "../lunaTheme";
import { SettingsTabs } from "../SettingsPage";
import { LunaAudioCacheSettings } from "../SettingsPage/SettingsTab/LunaAudioCacheSettings";
import { LunaConnectSettings } from "../SettingsPage/SettingsTab/LunaConnectSettings";
import { LunaCrossfadeSettings } from "../SettingsPage/SettingsTab/LunaCrossfadeSettings";
import { LunaLoggingSettings } from "../SettingsPage/SettingsTab/LunaLoggingSettings";
import { LunaUpdateSettings } from "../SettingsPage/SettingsTab/LunaUpdateSettings";
import { LunaVideoCodecSettings } from "../SettingsPage/SettingsTab/LunaVideoCodecSettings";
import { LunaVolumeSyncSettings } from "../SettingsPage/SettingsTab/LunaVolumeSyncSettings";
import { wireUpdater } from "../updater/store";
import { wireVideoCodec } from "../videoCodec/store";

const TidaLunarTab = React.memo(() => (
	<Stack spacing={4}>
		<LunaUpdateSettings />
		<LunaConnectSettings />
		<LunaVolumeSyncSettings />
		<LunaCrossfadeSettings />
		<LunaAudioCacheSettings />
		<LunaVideoCodecSettings />
		<LunaLoggingSettings />
	</Stack>
));
// Right after the original's Settings tab
SettingsTabs.register(unloads, { id: "TidaLunar", label: "TidaLunar", icon: <TuneIcon />, order: 450, content: <TidaLunarTab /> });

// One attachment to the backend's updater events for every surface that shows them: the
// toast here and the settings tab, which mount and unmount independently.
wireUpdater(unloads);
// Wired here too: the settings tab finds the codec's and the cache's state already known.
wireVideoCodec(unloads);
wireAudioCache(unloads);

// Mount update toast (always visible, driven by the shared updater state)
const toastRoot = document.createElement("div");
toastRoot.id = "luna-update-toast";
document.body.appendChild(toastRoot);
unloads.add(() => toastRoot.remove());
const toastReactRoot = createRoot(toastRoot);
unloads.add(() => toastReactRoot.unmount());
toastReactRoot.render(
	<LunaMuiThemeProvider>
		<UpdateToast />
	</LunaMuiThemeProvider>,
);

// Surface the Exclusive/ASIO output toggles in TIDAL's native device dialog.
setupDeviceDialogToggles(unloads);
