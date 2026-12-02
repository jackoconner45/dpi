// Golden renders for the markdown component.
//
// This suite loads the real `Markdown` from packages/tui/src/components/markdown.ts and records the
// exact lines it produces for a corpus that covers every block and inline token type at several
// widths. The theme is a set of deterministic painters; `crates/dpi-tui/tests/markdown_render_oracle.rs`
// builds byte-identical painters, so any difference in styling shows up as a difference in the
// fixture.
//
// Capability caveat: image support and OSC 8 hyperlinks are per-process state in the original. The
// suite pins them explicitly for every group of cases: the documents and the image cases run without
// either (so links use the URL-fallback path and images their text fallback), then one group turns
// hyperlinks on and another each image protocol, because those are different code paths.
//
// `imageId` is always passed where a protocol draws, since the component otherwise allocates a
// random Kitty ID; `crates/dpi-tui/src/components/image.rs` covers the allocation with a cargo test.

import { homedir } from "node:os";

const ROOT = "/home/malachi/pi/packages/tui/src";
const { Markdown } = await import(`${ROOT}/components/markdown.ts`);
const { setCapabilities } = await import(`${ROOT}/terminal-image.ts`);
const { Image } = await import(`${ROOT}/components/image.ts`);

// A terminal without image support and without OSC 8, so the fallback paths are what is recorded.
setCapabilities({ images: null, trueColor: false, hyperlinks: false });

/** `os.homedir()`, for the fallback's path shortening. */
const HOME = homedir();

/** `\x1b[<open>m<text>\x1b[<close>m`; the Rust test builds the same painter. */
const paint = (open, close) => (text) => `\x1b[${open}m${text}\x1b[${close}m`;

/** The theme both sides use. Each painter is one of the shapes named in the task. */
const theme = {
	heading: paint(1, 22),
	link: paint(36, 39),
	linkUrl: paint(90, 39),
	code: paint(33, 39),
	codeBlock: paint(32, 39),
	codeBlockBorder: paint(90, 39),
	quote: paint(35, 39),
	quoteBorder: paint(90, 39),
	hr: paint(90, 39),
	listBullet: paint(36, 39),
	bold: paint(1, 22),
	italic: paint(3, 23),
	strikethrough: paint(9, 29),
	underline: paint(4, 24),
};

/** Documents that each exercise a block type. */
export const DOCUMENTS = {
	headings: `# One\n\n## Two\n\n### Three\n\n#### Four\n\n##### Five\n\n###### Six\n`,
	heading_trailing_hashes: `## Closing hashes ##\n\n# Only hash #\n`,
	setext: `Setext one\n==========\n\nSetext two\n----------\n`,
	paragraph: `A plain paragraph that is long enough to wrap at the narrower widths, because that is the point of it.\n`,
	paragraph_pair: `First paragraph.\n\nSecond paragraph.\n`,
	inline_emphasis: `plain **bold** and *italic* and ***both*** and ~~struck~~ and \`code\` and ~~~no~~~ and **a*b**c**\n`,
	inline_nested: `** bold with *italic* inside ** and *italic with **bold** inside*\n`,
	inline_underscores: `snake_case_word and _italic_ and __bold__ and __init__\n`,
	codespan_backticks: "before `a ` b` after\n",
	links: `[label](https://example.com) and <https://auto.example/x> and https://bare.example/y and [same](https://same.example/)\n`,
	link_mailto: `<mail@example.com> and [mail](mailto:mail@example.com)\n`,
	link_relative: `[relative](./docs/page.md) and [ref][1]\n\n[1]: https://ref.example/target\n`,
	images: `![alt text](https://example.com/i.png)\n`,
	image_with_title: `![alt text](https://example.com/i.png "the title")\n`,
	hard_breaks: `line one\\\nline two\\\nline three\n`,
	soft_breaks: `line one\nline two\nline three\n`,
	codespan_and_escape: "a \\* b \\_ c \\` d\n",
	code_fence: "```\nplain code\n  indented\n```\n",
	code_fence_lang: "```rust\nfn main() {\n    let x = 1;\n}\n```\n",
	code_fence_tilde: "~~~\ntilde fenced\n~~~\n",
	code_indented: `    indented code\n    second line\n`,
	code_streaming: "```py\nprint(1)\n``",
	hr: `before\n\n---\n\nafter\n`,
	hr_star: `before\n\n***\n\nafter\n`,
	blockquote: `> quoted text\n>\n> second paragraph\n`,
	blockquote_nested: `> outer\n>\n> > inner quote\n>\n> back to outer\n`,
	blockquote_emphasis: `> **bold** and *italic* and \`code\` and [link](https://example.com)\n`,
	blockquote_long: `> A quoted paragraph that is long enough to wrap at twenty columns and at forty columns too.\n`,
	list_unordered: `- one\n- two\n- three\n`,
	list_ordered: `1. one\n2. two\n3. three\n`,
	list_ordered_start: `5. five\n6. six\n7. seven\n`,
	list_ordered_paren: `1) one\n2) two\n`,
	list_nested: `- one\n  - one a\n    - one a i\n  - one b\n- two\n`,
	list_nested_ordered: `1. one\n   1. one a\n   2. one b\n2. two\n`,
	list_mixed_nesting: `- outer\n  1. inner one\n  2. inner two\n- outer two\n`,
	list_loose: `- one\n\n- two\n\n- three\n`,
	list_task: `- [ ] open task\n- [x] done task\n- plain\n`,
	list_task_ordered: `1. [x] done\n2. [ ] open\n`,
	list_long_item: `- an item long enough that it has to wrap at the narrow widths, which is what this is for\n`,
	list_empty_item: `-\n- two\n`,
	list_preserved: `* star\n+ plus\n- dash\n`,
	table_all_align: `| left | center | right |\n|:-----|:------:|------:|\n| a | b | c |\n| dd | ee | ff |\n`,
	table_no_align: `| one | two |\n| --- | --- |\n| a | b |\n`,
	table_wide: `| a very long header cell | another long header |\n| --- | --- |\n| a cell with several words in it | and another cell with words |\n`,
	table_cjk: `| 名前 | 説明 |\n| --- | --- |\n| 日本語 | テキスト |\n`,
	table_single_col: `| only |\n| --- |\n| cell |\n`,
	table_inline: `| **bold** | \`code\` |\n| --- | --- |\n| [link](https://example.com) | plain |\n`,
	html_block: `<div>\nraw html\n</div>\n`,
	html_inline: `before <span>inline</span> after\n`,
	html_comment_block: `one\n\n<!-- a comment -->\n\ntwo\n`,
	html_comment_inline: `a <!-- comment --> b\n`,
	latex_inline: `inline $x^2 + y^2$ and $\\alpha$ math\n`,
	latex_display: `$$\n\\frac{a}{b}\n$$\n`,
	latex_display_bracket: `\\[\n\\sum_{i=1}^{n} i\n\\]\n`,
	latex_inline_escape: `\\(a = b\\) here\n`,
	space_between: `one\n\n\n\ntwo\n`,
	tabs: `-\tone\n-\ttwo\n`,
	setext_and_paragraph: `A paragraph.\n\nHeading\n=======\n\nAfter.\n`,
	mixed_document: `# Title\n\nIntro paragraph with **bold**, *italic* and \`code\`.\n\n## Section\n\n- first\n- second\n  - nested\n\n> A quote.\n\n\`\`\`js\nconst x = 1;\n\`\`\`\n\n| a | b |\n| --- | --- |\n| 1 | 2 |\n\n---\n\nFinal paragraph with a [link](https://example.com/path).\n`,
	cjk_text: `これは日本語のテキストです。幅によって折り返します。\n`,
	// LaTeX edge cases: the hand-written scanners behind the `latex`/`latexBlock` extensions, where
	// a translation of the original's regexes could drift. Quoted strings rather than template
	// literals, since a backslash command such as `\\alpha` is an escape sequence in a template.
	latex_pending_dollar: "$$\n\\alpha + \\beta\n",
	latex_pending_bracket: "\\[\na = b\n",
	latex_currency: "costs $5 and $10 today\n",
	latex_identifier: "$FOO bar$ and $x$1\n",
	latex_double_dollar_inline: "before $$a^2$$ after\n",
	latex_single_line_double: "$$\\frac{1}{2}$$\n",
	latex_escaped_closer: "$a \\\\$ b$ tail\n",
	latex_in_list: "- item $x^2$ math\n- plain\n",
	latex_in_table: "| formula | note |\n| --- | --- |\n| $x^2$ | plain |\n",
	latex_wide_display: "$$\n\\sum_{n=1}^{\\infty} \\frac{1}{n^2} = \\frac{\\pi^2}{6}\n$$\n",
	latex_backslash_star: "\\*a* and \\\\[not math\\\\]\n",
	latex_in_heading: "### heading with $x^2$\n",
	latex_in_quote: "> quoted $x^2$ math\n",
	wide_cjk_paragraph: `日本語のテキストと **強調** と \`コード\` を含む長い段落です。折り返しの確認用。\n`,
};

/**
 * Widths every document is rendered at. The narrow ones are what reach the table's raw fallback and
 * the blockquote's "no room for another border" path; 120 is wider than the 80-cell rule cap.
 */
export const WIDTHS = [1, 2, 3, 5, 10, 20, 40, 60, 80, 120];

export async function generate() {
	const documents = [];
	for (const [name, text] of Object.entries(DOCUMENTS)) {
		const markdown = new Markdown(text, 0, 0, theme);
		const renders = WIDTHS.map((width) => markdown.render(width));
		documents.push({ name, source: text, widths: WIDTHS, renders });
	}

	// Padding and background variants of one document, so the padding and bg paths are recorded.
	const padded = new Markdown(DOCUMENTS.mixed_document, 2, 1, theme);
	const paddedRenders = WIDTHS.map((width) => padded.render(width));
	const background = { bgColor: paint(48, 49) };
	const backgrounded = new Markdown(DOCUMENTS.inline_emphasis, 1, 1, theme, background);
	const backgroundedRenders = WIDTHS.map((width) => backgrounded.render(width));
	const defaultStyled = new Markdown(DOCUMENTS.paragraph, 0, 0, theme, {
		color: paint(37, 39),
		bold: true,
		italic: true,
		strikethrough: true,
		underline: true,
	});
	const defaultStyledRenders = WIDTHS.map((width) => defaultStyled.render(width));

	// A streaming sequence on one component: each render must equal a fresh component's render of
	// the same text, which is what the block reuse has to guarantee.
	const streamed = new Markdown("", 0, 0, theme);
	const streamText = DOCUMENTS.mixed_document;
	const streaming = [];
	for (let end = 0; end <= streamText.length; end += 7) {
		const text = streamText.slice(0, end);
		streamed.setText(text);
		const actual = streamed.render(40);
		const fresh = new Markdown(text, 0, 0, theme).render(40);
		streaming.push({ text, actual, fresh });
	}

	// A valid 4x3 PNG, so the image component has a payload whose header it can read.
	const PNG_4X3 =
		"iVBORw0KGgoAAAANSUhEUgAAAAQAAAADCAIAAAA7ljmRAAAADElEQVR4nGNgIAoAAAAnAAHKRxGqAAAAAElFTkSuQmCC";

	// The image component's fallback line, at several widths.
	const images = [];
	const imageTheme = { fallbackColor: paint(90, 39) };
	const cases = [
		{ mimeType: "image/png", options: {}, dimensions: { widthPx: 320, heightPx: 200 } },
		{
			mimeType: "image/jpeg",
			options: { filename: "/tmp/photo.jpg" },
			dimensions: { widthPx: 1920, heightPx: 1080 },
		},
		{ mimeType: "image/gif", options: { filename: "relative/anim.gif" }, dimensions: undefined },
		// A home-prefixed path, which the fallback shortens to `~/...`.
		{ mimeType: "image/webp", options: { filename: `${HOME}/pictures/pic.webp` }, dimensions: { widthPx: 16, heightPx: 9 } },
	];
	for (const entry of cases) {
		const image = new Image("AAAA", entry.mimeType, imageTheme, entry.options, entry.dimensions);
		images.push({
			mimeType: entry.mimeType,
			options: entry.options,
			dimensions: entry.dimensions ?? null,
			widths: WIDTHS,
			renders: WIDTHS.map((width) => image.render(width)),
		});
	}

	// Option variants. Each is one document rendered with the option set, so the port's handling of
	// the same switch is compared rather than assumed.
	const variants = [];
	const variantCases = [
		{ name: "preserveOrderedListMarkers", source: DOCUMENTS.list_preserved + "\n" + DOCUMENTS.list_ordered_paren, options: { preserveOrderedListMarkers: true } },
		{ name: "preserveBackslashEscapes", source: DOCUMENTS.codespan_and_escape, options: { preserveBackslashEscapes: true } },
		{ name: "renderLatexOff", source: "inline $x^2$ and\n\n$$\n\\frac{a}{b}\n$$\n", options: { renderLatex: false } },
		{
			name: "transform",
			source: "replace me\n",
			options: { transform: (markdown, availableWidth) => `[${availableWidth}] ${markdown.replace("replace", "transformed")}` },
		},
	];
	for (const entry of variantCases) {
		const markdown = new Markdown(entry.source, 0, 0, theme, undefined, entry.options);
		variants.push({
			name: entry.name,
			source: entry.source,
			widths: WIDTHS,
			renders: WIDTHS.map((width) => markdown.render(width)),
		});
	}

	// A theme that indents code blocks and highlights them, which replaces the plain per-line path.
	const highlightTheme = {
		...theme,
		codeBlockIndent: "	",
		highlightCode: (code, lang) => code.split("\n").map((line, index) => `\x1b[7m${lang ?? ""}:${index}:${line}\x1b[27m`),
	};
	const highlighted = new Markdown(DOCUMENTS.code_fence_lang, 0, 0, highlightTheme);
	const highlightedRenders = WIDTHS.map((width) => highlighted.render(width));

	// OSC 8 links: with hyperlinks on, the URL is not printed and the text is wrapped in a link.
	setCapabilities({ images: null, trueColor: false, hyperlinks: true });
	const hyperlinked = new Markdown(DOCUMENTS.links + "\n" + DOCUMENTS.link_mailto, 0, 0, theme);
	const hyperlinkedRenders = WIDTHS.map((width) => hyperlinked.render(width));
	setCapabilities({ images: null, trueColor: false, hyperlinks: false });

	// The protocol paths: a terminal that speaks Kitty or iTerm2 draws its encoded sequence instead of
	// the fallback. `imageId` is given so the sequence is deterministic (the component otherwise
	// allocates a random one).
	const protocolImages = [];
	for (const protocol of ["kitty", "iterm2"]) {
		setCapabilities({ images: protocol, trueColor: false, hyperlinks: false });
		// Kitty embeds the image ID, so only an explicit one is deterministic; a component that
		// allocates its own gets one from `allocateImageId`, which the Rust test checks by shape.
		for (const options of [{ imageId: 7 }, { imageId: 7, maxWidthCells: 1 }, { imageId: 7, maxHeightCells: 1 }]) {
			const image = new Image(PNG_4X3, "image/png", imageTheme, options);
			protocolImages.push({
				protocol,
				options,
				widths: WIDTHS,
				renders: WIDTHS.map((width) => image.render(width)),
			});
		}
	}
	setCapabilities({ images: null, trueColor: false, hyperlinks: false });

	return {
		theme: Object.keys(theme),
		widths: WIDTHS,
		documents,
		padded: { source: DOCUMENTS.mixed_document, paddingX: 2, paddingY: 1, widths: WIDTHS, renders: paddedRenders },
		backgrounded: { source: DOCUMENTS.inline_emphasis, bgColor: background.bgColor("x"), widths: WIDTHS, renders: backgroundedRenders },
		defaultStyled: { source: DOCUMENTS.paragraph, widths: WIDTHS, renders: defaultStyledRenders },
		streaming,
		images,
		variants,
		highlighted: { source: DOCUMENTS.code_fence_lang, widths: WIDTHS, renders: highlightedRenders },
		hyperlinked: { source: DOCUMENTS.links + "\n" + DOCUMENTS.link_mailto, widths: WIDTHS, renders: hyperlinkedRenders },
		protocolImages,
	};
}
