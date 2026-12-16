import { readdirSync } from "node:fs";
import { resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { defineCollection, z } from "astro:content";
import { glob } from "astro/loaders";

function hasMarkdownFiles(dir: string): boolean {
	try {
		for (const entry of readdirSync(dir, { withFileTypes: true })) {
			if (entry.isDirectory() && hasMarkdownFiles(resolve(dir, entry.name))) {
				return true;
			}
			if (entry.isFile() && entry.name.endsWith(".md")) {
				return true;
			}
		}
	} catch {
		return false;
	}
	return false;
}

const optionalDate = z.preprocess((value) => {
	if (value === undefined || value === null || value === "") {
		return undefined;
	}
	return value;
}, z.coerce.date().optional());

const optionalStringList = z.preprocess((value) => {
	if (value === undefined || value === null || value === "") {
		return undefined;
	}
	if (typeof value === "string") {
		return value
			.split(",")
			.map((item) => item.trim())
			.filter(Boolean);
	}
	return value;
}, z.array(z.string()).optional());

const optionalImage = z
	.union([
		z.string(),
		z.object({
			src: z.string().optional(),
			url: z.string().optional(),
			alt: z.string().optional(),
		}),
	])
	.optional();

const baseBlogLoader = glob({ pattern: "**/*.md", base: "./src/content/blog" });

const blogLoader: typeof baseBlogLoader = {
	...baseBlogLoader,
	async load(context) {
		const blogDir = resolve(fileURLToPath(context.config.root), "src/content/blog");
		if (!hasMarkdownFiles(blogDir)) {
			context.store.clear();
			return;
		}
		await baseBlogLoader.load(context);
	},
};

const blog = defineCollection({
	loader: blogLoader,
	schema: z
		.object({
			title: z.string(),
			description: z.string().optional(),
			summary: z.string().optional(),
			excerpt: z.string().optional(),
			pubDate: optionalDate,
			date: optionalDate,
			publishedAt: optionalDate,
			publishedDate: optionalDate,
			updatedDate: optionalDate,
			updatedAt: optionalDate,
			updated: optionalDate,
			lastModified: optionalDate,
			author: z
				.union([
					z.string(),
					z.object({
						name: z.string(),
					}),
				])
				.optional(),
			tags: optionalStringList,
			keywords: optionalStringList,
			category: z.string().optional(),
			image: optionalImage,
			coverImage: optionalImage,
			ogImage: optionalImage,
			heroImage: optionalImage,
			imageAlt: z.string().optional(),
			slug: z.string().optional(),
			draft: z.boolean().optional(),
			faq: z
				.array(
					z.object({
						question: z.string(),
						answer: z.string(),
					})
				)
				.optional(),
		})
		.passthrough(),
});

export const collections = { blog };
