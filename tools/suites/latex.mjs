// Golden values for LaTeX rendering.
//
// The renderer turns a LaTeX expression into a Unicode approximation, choosing between inline and
// layout form. Its output is a string, so the oracle compares strings directly.

import { renderLatex } from "/home/malachi/pi/packages/tui/src/latex.ts";

/** Expressions grouped by the feature each exercises. */
const EXPRESSIONS = [
	// Symbols
	"\\alpha",
	"\\beta + \\gamma",
	"\\hbar",
	"\\nabla \\cdot \\vec{F}",
	"\\forall x \\in \\mathbb{R}",
	"\\emptyset \\subseteq \\mathbb{N}",
	"\\infty",
	"\\partial",
	"\\sum_{i=1}^{n} i",
	"\\prod_{k=0}^{\\infty} a_k",
	"\\int_0^1 x^2 dx",
	"\\iint",
	"\\oint_C",
	// Operators with limits
	"\\lim_{x \\to 0} \\frac{\\sin x}{x}",
	"\\max_{x} f(x)",
	"\\log_2 n",
	"\\sin^2 \\theta + \\cos^2 \\theta = 1",
	// Fractions, roots
	"\\frac{a}{b}",
	"\\frac{a+b}{c+d}",
	"\\frac{1}{2}",
	"\\dfrac{x}{y}",
	"\\sqrt{2}",
	"\\sqrt{x^2 + y^2}",
	"\\sqrt[3]{8}",
	// Scripts
	"x^2",
	"x_i",
	"x_i^2",
	"a_{ij}",
	"e^{i\\pi}",
	"2^{10}",
	"x^{abc}",
	"x_{abc}",
	// Relations and spacing
	"a = b",
	"a \\leq b",
	"a \\neq b",
	"a \\approx b",
	"a \\not= b",
	"a \\not\\in B",
	"a \\quad b",
	"a \\, b",
	"a\\!b",
	// Functions and wrappers
	"\\mathrm{d}x",
	"\\mathbf{v}",
	"\\mathbb{R}^n",
	"\\mathcal{L}",
	"\\text{hello}",
	"\\operatorname{argmax}",
	"\\left( \\frac{a}{b} \\right)",
	"\\left[ x \\right]",
	"\\left\\{ x \\right\\}",
	// Accents
	"\\hat{x}",
	"\\bar{y}",
	"\\vec{v}",
	"\\dot{x}",
	"\\ddot{x}",
	"\\tilde{n}",
	"\\overline{AB}",
	// Layout constructs
	"a \\atop b",
	"\\begin{matrix} a & b \\\\ c & d \\end{matrix}",
	"\\begin{pmatrix} 1 & 2 \\\\ 3 & 4 \\end{pmatrix}",
	"\\begin{bmatrix} 1 \\\\ 2 \\end{bmatrix}",
	"\\begin{cases} 1 & x > 0 \\\\ 0 & x \\leq 0 \\end{cases}",
	"\\begin{aligned} a &= b \\\\ c &= d \\end{aligned}",
	// Nested and combined
	"\\frac{\\sqrt{a+b}}{2}",
	"\\sum_{n=1}^{\\infty} \\frac{1}{n^2} = \\frac{\\pi^2}{6}",
	"\\int_{-\\infty}^{\\infty} e^{-x^2} dx = \\sqrt{\\pi}",
	"f(x) = \\begin{cases} x^2 & x \\geq 0 \\\\ -x^2 & x < 0 \\end{cases}",
	// Degenerate and edge cases
	"",
	"x",
	"\\",
	"{}",
	"\\frac{}{}",
	"\\unknowncommand",
	"\\alpha\\beta\\gamma",
	"$x$",
	"a\\\\b",
	"\\left(\\right)",
	"\\begin{matrix}\\end{matrix}",
	// Text with special characters
	"\\text{a & b}",
	"a_b_c",
	"x^{y^{z}}",
	"\\frac{\\frac{a}{b}}{c}",
];

export async function generate() {
	const inline = [];
	const display = [];
	for (const source of EXPRESSIONS) {
		// Either form can return undefined when the expression is not renderable; record that too.
		inline.push({ source, result: renderLatex(source, { displayMode: false }) ?? null });
		display.push({ source, result: renderLatex(source, { displayMode: true }) ?? null });
	}
	return { inline, display };
}
