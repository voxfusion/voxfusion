const SITE_URL = "https://voxfusion.io";

const PUBLISHER = {
	"@type": "Organization",
	name: "VoxFusion",
	url: SITE_URL,
	logo: {
		"@type": "ImageObject",
		url: `${SITE_URL}/og.png`,
	},
};

export function softwareApplicationSchema(description: string) {
	return {
		"@context": "https://schema.org",
		"@type": "SoftwareApplication",
		name: "VoxFusion",
		description,
		url: SITE_URL,
		downloadUrl: `${SITE_URL}/download/`,
		image: `${SITE_URL}/og.png`,
		operatingSystem: "macOS, Windows",
		applicationCategory: "UtilitiesApplication",
		offers: {
			"@type": "Offer",
			price: "0",
			priceCurrency: "USD",
		},
	};
}

export function faqPageSchema(items: { question: string; answer: string }[]) {
	return {
		"@context": "https://schema.org",
		"@type": "FAQPage",
		mainEntity: items.map((item) => ({
			"@type": "Question",
			name: item.question,
			acceptedAnswer: { "@type": "Answer", text: item.answer },
		})),
	};
}

export function blogSchema(description: string) {
	return {
		"@context": "https://schema.org",
		"@type": "Blog",
		name: "VoxFusion Blog",
		description,
		url: `${SITE_URL}/blog/`,
		publisher: PUBLISHER,
	};
}

export function blogPostingSchema(post: {
	title: string;
	description: string;
	url: string;
	image?: string;
	pubDate?: Date;
	updatedDate?: Date;
	author: string;
	tags?: string[];
}) {
	const absoluteUrl = new URL(post.url, SITE_URL).toString();
	const imageUrl = new URL(post.image ?? "/og.png", SITE_URL).toString();
	const datePublished = post.pubDate?.toISOString();
	const dateModified = (post.updatedDate ?? post.pubDate)?.toISOString();

	return {
		"@context": "https://schema.org",
		"@type": "BlogPosting",
		headline: post.title,
		description: post.description,
		url: absoluteUrl,
		mainEntityOfPage: {
			"@type": "WebPage",
			"@id": absoluteUrl,
		},
		image: imageUrl,
		...(datePublished ? { datePublished } : {}),
		...(dateModified ? { dateModified } : {}),
		author: {
			"@type": post.author === "VoxFusion" ? "Organization" : "Person",
			name: post.author,
		},
		publisher: PUBLISHER,
		...(post.tags && post.tags.length > 0 ? { keywords: post.tags.join(", ") } : {}),
	};
}

export function breadcrumbSchema(items: { name: string; path: string }[]) {
	return {
		"@context": "https://schema.org",
		"@type": "BreadcrumbList",
		itemListElement: items.map((item, index) => ({
			"@type": "ListItem",
			position: index + 1,
			name: item.name,
			item: new URL(item.path, SITE_URL).toString(),
		})),
	};
}

/** Combines several schema.org objects into one JSON-LD document. */
export function schemaGraph(...schemas: Record<string, unknown>[]) {
	return {
		"@context": "https://schema.org",
		"@graph": schemas.map(({ "@context": _context, ...schema }) => schema),
	};
}
