import type { TranslationKey } from "../i18n/utils";

/** Release files, always the newest release on GitHub. */
export const releaseBaseUrl = "https://github.com/voxfusion/voxfusion/releases/latest/download";
export const githubHref = "https://github.com/voxfusion/voxfusion";

export type BuildId = "macos-arm64" | "macos-x64" | "windows-installer" | "windows-portable";

/** Every published build, in the order the download page lists them for a Mac. */
export function builds(t: (key: TranslationKey) => string) {
	return [
		{
			id: "macos-arm64",
			os: "macos",
			title: t("downloads.macos.latest"),
			spec: t("downloads.macos.latest.description"),
			href: `${releaseBaseUrl}/VoxFusion-latest.dmg`,
			ariaLabel: "Download VoxFusion for macOS Apple Silicon, DMG",
			event: "download_dmg",
			variant: "apple_silicon",
		},
		{
			id: "macos-x64",
			os: "macos",
			title: t("downloads.macos.intel"),
			spec: t("downloads.macos.intel.description"),
			href: `${releaseBaseUrl}/VoxFusion-latest-intel.dmg`,
			ariaLabel: "Download VoxFusion for macOS Intel, DMG",
			event: "download_dmg",
			variant: "intel",
		},
		{
			id: "windows-installer",
			os: "windows",
			title: t("downloads.windows.installer"),
			spec: t("downloads.windows.installer.description"),
			href: `${releaseBaseUrl}/VoxFusion-latest-windows-x64-setup.exe`,
			ariaLabel: "Download VoxFusion installer for Windows x64, EXE",
			event: "download_exe",
			variant: "windows_x64_installer",
		},
		{
			id: "windows-portable",
			os: "windows",
			title: t("downloads.windows.portable"),
			spec: t("downloads.windows.portable.description"),
			href: `${releaseBaseUrl}/VoxFusion-latest-windows-x64.zip`,
			ariaLabel: "Download VoxFusion portable archive for Windows x64, ZIP",
			event: "download_zip",
			variant: "windows_x64_portable",
		},
	] as const satisfies readonly {
		id: BuildId;
		os: "macos" | "windows";
		title: string;
		spec: string;
		href: string;
		ariaLabel: string;
		event: string;
		variant: string;
	}[];
}
