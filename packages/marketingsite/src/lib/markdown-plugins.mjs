function extractText(node) {
	if (!node) return "";
	if (typeof node.value === "string") return node.value;
	if (Array.isArray(node.children)) {
		return node.children.map(extractText).join("");
	}
	return "";
}

function normalizeHeading(value) {
	return value
		.toLowerCase()
		.replace(/[^\p{L}\p{N}]+/gu, " ")
		.trim();
}

/**
 * Drops a leading `# Heading` when it duplicates the frontmatter `title`,
 * so articles written with both do not render two `<h1>` elements.
 */
export function remarkStripLeadingH1() {
	return (tree, file) => {
		const frontmatterTitle = file?.data?.astro?.frontmatter?.title;
		if (typeof frontmatterTitle !== "string" || !Array.isArray(tree?.children)) {
			return;
		}
		const firstIndex = tree.children.findIndex(
			(node) => node && node.type !== "yaml" && node.type !== "toml"
		);
		if (firstIndex === -1) return;
		const first = tree.children[firstIndex];
		if (first.type !== "heading" || first.depth !== 1) return;
		if (normalizeHeading(extractText(first)) === normalizeHeading(frontmatterTitle)) {
			tree.children.splice(firstIndex, 1);
		}
	};
}

/**
 * Wraps rendered Markdown tables in a horizontally scrollable container
 * so wide comparison tables stay readable on narrow viewports.
 */
export function rehypeWrapTables() {
	const visit = (node) => {
		if (!node || !Array.isArray(node.children)) return;
		node.children = node.children.map((child) => {
			visit(child);
			if (child?.type === "element" && child.tagName === "table") {
				return {
					type: "element",
					tagName: "div",
					properties: { className: ["table-wrap"] },
					children: [child],
				};
			}
			return child;
		});
	};
	return (tree) => {
		visit(tree);
	};
}
