// What the registry's plugins carry beyond the original's class: they are the host's own
// (`src/plugins/luna-plugin.ts`), put there by `src/plugins/loader.ts`.
import type { LunaPackageDependency, LunaPackageMeta } from "../../src/plugins/luna-plugin";

export type { LunaPackageDependency, LunaPackageMeta };

declare module "./LunaPlugin" {
	interface LunaPlugin {
		readonly isLibrary: boolean;
		readonly dependencyRequirements: LunaPackageDependency[];
		dependsOn(pluginName: string): boolean;
	}
}
