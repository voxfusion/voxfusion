import sitemap from "@astrojs/sitemap";
import wgslVitePlugin from "@vgpu/wgsl/loader-vite";
import { defineConfig } from "astro/config";
import { rehypeWrapTables, remarkStripLeadingH1 } from "./src/lib/markdown-plugins.mjs";

const baseWgslPlugin = wgslVitePlugin({ minify: true });

// Astro/Vite dev appends `?import` to non-JS module imports like `.wgsl`,
// which causes @vgpu/wgsl's default `id.endsWith(".wgsl")` check to skip dev transforms.
const vgpuWgslPlugin = {
	name: "@vgpu/wgsl-astro",
	enforce: "pre",
	transform(source, id) {
		const normalizedId = id.endsWith(".wgsl?import") ? id.slice(0, -"?import".length) : id;
		return baseWgslPlugin.transform.call(this, source, normalizedId);
	},
};

// https://astro.build/config
export default defineConfig({
	site: "https://voxfusion.io",
	output: "static",
	markdown: {
		shikiConfig: {
			theme: "github-dark-default",
		},
		remarkPlugins: [remarkStripLeadingH1],
		rehypePlugins: [rehypeWrapTables],
	},
	vite: {
		plugins: [vgpuWgslPlugin],
	},
	integrations: [
		sitemap({
			filter: (page) => !page.includes("/404"),
		}),
	],
	i18n: {
		defaultLocale: "en",
		locales: ["en"],
		routing: {
			prefixDefaultLocale: false,
		},
	},
});
