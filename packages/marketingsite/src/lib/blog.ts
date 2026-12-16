import { type CollectionEntry, getCollection } from "astro:content";

export interface BlogFaqItem {
	question: string;
	answer: string;
}

export interface BlogPost {
	entry: CollectionEntry<"blog">;
	slug: string;
	url: string;
	title: string;
	description: string;
	pubDate?: Date;
	updatedDate?: Date;
	author: string;
	tags: string[];
	image?: string;
	imageAlt?: string;
	readingTimeMinutes: number;
	faq: BlogFaqItem[];
}

function normalizeSlug(raw: string): string {
	return raw
		.trim()
		.replace(/^\/+|\/+$/g, "")
		.replace(/^blog\//, "")
		.replace(/\/+/g, "-");
}

function extractExcerpt(body: string | undefined): string {
	if (!body) return "";
	const lines = body
		.split(/\r?\n/)
		.map((line) => line.trim())
		.filter(
			(line) =>
				line.length > 0 &&
				!line.startsWith("#") &&
				!line.startsWith("```") &&
				!line.startsWith("![") &&
				!line.startsWith("---") &&
				!line.startsWith(">") &&
				!line.startsWith("|")
		);
	const first = lines[0] ?? "";
	const plain = first
		.replace(/\[([^\]]+)\]\([^)]+\)/g, "$1")
		.replace(/[*_`~]/g, "")
		.replace(/\s+/g, " ")
		.trim();
	if (plain.length <= 160) return plain;
	return `${plain.slice(0, 157).trimEnd()}...`;
}

function estimateReadingTime(body: string | undefined): number {
	if (!body) return 1;
	const words = body
		.replace(/```[\s\S]*?```/g, " ")
		.replace(/[#*_`[\]()>|~-]/g, " ")
		.trim()
		.split(/\s+/)
		.filter(Boolean).length;
	return Math.max(1, Math.round(words / 220));
}

function resolveImage(
	...candidates: Array<string | { src?: string; url?: string; alt?: string } | undefined>
): { src?: string; alt?: string } {
	for (const candidate of candidates) {
		if (!candidate) continue;
		if (typeof candidate === "string") {
			const trimmed = candidate.trim();
			if (trimmed) return { src: trimmed };
			continue;
		}
		const src = (candidate.src ?? candidate.url ?? "").trim();
		if (src) {
			return { src, alt: candidate.alt?.trim() || undefined };
		}
	}
	return {};
}

export function normalizeBlogEntry(entry: CollectionEntry<"blog">): BlogPost {
	const { data } = entry;
	const slug = normalizeSlug(data.slug ?? entry.id);
	const pubDate = data.pubDate ?? data.date ?? data.publishedAt ?? data.publishedDate;
	const updatedDate = data.updatedDate ?? data.updatedAt ?? data.updated ?? data.lastModified;
	const author =
		typeof data.author === "string"
			? data.author.trim() || "VoxFusion"
			: data.author?.name?.trim() || "VoxFusion";
	const rawTags = data.tags ?? data.keywords ?? (data.category ? [data.category] : []);
	const tags = Array.from(new Set(rawTags.map((tag) => tag.trim()).filter(Boolean)));
	const imageInfo = resolveImage(data.image, data.coverImage, data.ogImage, data.heroImage);
	const description =
		(data.description ?? data.summary ?? data.excerpt)?.trim() || extractExcerpt(entry.body);

	return {
		entry,
		slug,
		url: `/blog/${slug}/`,
		title: data.title.trim(),
		description,
		pubDate,
		updatedDate,
		author,
		tags,
		image: imageInfo.src,
		imageAlt: data.imageAlt?.trim() || imageInfo.alt || data.title.trim(),
		readingTimeMinutes: estimateReadingTime(entry.body),
		faq: data.faq ?? [],
	};
}

export async function getPublishedBlogPosts(): Promise<BlogPost[]> {
	const entries = await getCollection("blog", ({ data }) => data.draft !== true);
	return entries.map(normalizeBlogEntry).sort((a, b) => {
		const aTime = a.pubDate?.getTime() ?? Number.NEGATIVE_INFINITY;
		const bTime = b.pubDate?.getTime() ?? Number.NEGATIVE_INFINITY;
		if (aTime !== bTime) return bTime - aTime;
		return a.title.localeCompare(b.title);
	});
}

export function formatBlogDate(date: Date): string {
	return new Intl.DateTimeFormat("en-US", {
		year: "numeric",
		month: "short",
		day: "numeric",
		timeZone: "UTC",
	}).format(date);
}
