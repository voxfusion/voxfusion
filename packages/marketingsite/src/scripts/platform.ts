/**
 * Points "download" buttons at the build for the visitor's computer.
 *
 * Markup: an <a data-download-auto> whose href (the no-JS fallback) is the
 * download page, with these attributes:
 *   data-href-mac / data-href-mac-intel / data-href-windows: direct file URLs
 *   data-label-mac / data-label-windows: replacement text for [data-download-label]
 * Other systems (Linux, phones) keep the download page.
 *
 * Also sets <html data-platform="mac|windows|other"> so a page can show the
 * matching hint (system requirements, the other Mac chip...).
 */
export type Platform = "mac" | "mac-intel" | "windows" | "other";

type UAData = {
	platform?: string;
	mobile?: boolean;
	getHighEntropyValues?: (hints: string[]) => Promise<{ architecture?: string }>;
};

export function detectPlatform(): Platform {
	const uaData = (navigator as Navigator & { userAgentData?: UAData }).userAgentData;
	const platform = uaData?.platform || navigator.platform || "";
	const ua = navigator.userAgent || "";
	const touch = navigator.maxTouchPoints > 1;
	if (/iphone|ipad|ipod|android/i.test(ua) || uaData?.mobile) return "other";
	if (/win/i.test(platform) || /windows/i.test(ua)) return "windows";
	// iPadOS reports itself as a Mac with a touch screen.
	if ((/mac/i.test(platform) || /macintosh|mac os x/i.test(ua)) && !touch) return "mac";
	return "other";
}

function apply(platform: Platform) {
	document.documentElement.dataset.platform = platform === "mac-intel" ? "mac" : platform;
	for (const el of document.querySelectorAll<HTMLAnchorElement>("[data-download-auto]")) {
		const key =
			platform === "mac-intel"
				? "hrefMacIntel"
				: platform === "mac"
					? "hrefMac"
					: platform === "windows"
						? "hrefWindows"
						: "";
		const href = key ? el.dataset[key] : undefined;
		if (!href) continue;
		el.href = href;
		const labelKey = platform === "windows" ? "labelWindows" : "labelMac";
		const label = el.dataset[labelKey];
		const target = el.querySelector<HTMLElement>("[data-download-label]");
		if (label && target) target.textContent = label;
		el.dataset.umamiEvent = platform === "windows" ? "download_exe" : "download_dmg";
		el.dataset.umamiEventVariant =
			platform === "windows"
				? "windows_x64_installer"
				: platform === "mac-intel"
					? "intel"
					: "apple_silicon";
	}
}

export function wireDownloadButtons() {
	const platform = detectPlatform();
	apply(platform);
	if (platform !== "mac") return;
	const uaData = (navigator as Navigator & { userAgentData?: UAData }).userAgentData;
	uaData
		?.getHighEntropyValues?.(["architecture"])
		.then((values) => {
			if (values?.architecture === "x86") apply("mac-intel");
		})
		.catch(() => {});
}
