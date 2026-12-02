// Golden values for the image pipeline (`utils/photon.ts`, `utils/exif-orientation.ts`,
// `utils/image-resize*.ts`, `utils/image-convert.ts`, `utils/image-process.ts`,
// `utils/tool-result-images.ts`).
//
// These modules load `@silvia-odwyer/photon-node`, a WASM image library (photon-rs over the `image`
// crate) that the Rust port replaces with the same decisions expressed directly against `image`. The
// port therefore cannot agree on *pixels*, so this suite records decisions and nothing that depends
// on an encoder:
//
//   1. **EXIF orientation.** `getExifOrientation` is module-private and only `applyExifOrientation`
//      is exported, so the decision is recorded through it. That function takes the photon module as
//      a parameter, and this suite passes a *stub* whose `fliph`/`flipv`/`PhotonImage` are ordinary
//      JS. Everything the original decides - which operation runs, in which order, with which
//      `rotate90` index map - then shows up as recorded pixels, and those pixels are pure arithmetic
//      on RGBA bytes, so the port must match them byte for byte. The image and the file are separate
//      arguments, so one fixed 3x2 grid carries every crafted JPEG and WebP.
//   2. **The resize decision.** `resizeImageInProcess` answers with the dimensions, the format and
//      whether anything was resized. An image already inside every limit comes back as the *input
//      bytes*, so that answer is compared byte for byte too. No compared value depends on how many
//      bytes an encoder produced: the cases are the unchanged path, the aspect-ratio arithmetic, a
//      photo where JPEG must beat a much larger PNG, and `maxBytes: 1`, which runs the whole 0.75
//      shrink loop to 1x1 and must answer `null`.
//   3. **The PNG/JPEG/WebP/GIF choice and the data-URL builders**: `convertToPng` (which returns a
//      PNG payload untouched and re-encodes anything else), `loadPngTranscoder`, `processImage`'s
//      MIME normalisation and its two omission messages, and `formatDimensionNote`'s text.
//   4. **The block selection rules**, `normalizeToolResultImages`: which blocks change, when the
//      array is handed back untouched, where the replacement image and its note go, and the note's
//      exact text. This module is pure decision code and is compared in full.
//
// What is deliberately *not* recorded: any base64 payload produced by a resize or a conversion.
// Those are resampled pixels and the port's encoder, not photon's, and no oracle may compare them.
//
// Usage (the suite is not registered in `tools/gen-golden.mjs`, which this port may not edit):
//   node tools/suites/coding_agent_images.mjs crates/dpi-coding-agent/tests/fixtures/coding_agent_images.json

import { existsSync } from "node:fs";
import { registerHooks } from "node:module";
import zlib from "node:zlib";

const REPOSITORY_ROOT = "/home/malachi/pi";
const SOURCE = `${REPOSITORY_ROOT}/packages/coding-agent/src`;

const PACKAGES = {
	"@earendil-works/pi-ai": `${REPOSITORY_ROOT}/packages/ai/src`,
	"@earendil-works/pi-agent-core": `${REPOSITORY_ROOT}/packages/agent/src`,
	"@earendil-works/pi-schema": `${REPOSITORY_ROOT}/packages/schema/src`,
	"@earendil-works/pi-mcp": `${REPOSITORY_ROOT}/packages/mcp/src`,
	"@earendil-works/pi-telemetry": `${REPOSITORY_ROOT}/packages/telemetry/src`,
	"@earendil-works/pi-tui": `${REPOSITORY_ROOT}/packages/tui/src`,
	"@earendil-works/pi-codemode": `${REPOSITORY_ROOT}/packages/codemode/src`,
};

function resolveSource(specifier) {
	for (const [name, dir] of Object.entries(PACKAGES)) {
		if (specifier === name) {
			for (const candidate of [`${dir}/index.ts`, `${dir}/index.tsx`]) {
				if (existsSync(candidate)) return candidate;
			}
			continue;
		}
		if (specifier.startsWith(`${name}/`)) {
			const sub = specifier.slice(name.length + 1).replace(/^dist\//, "").replace(/\.js$/, "");
			for (const candidate of [`${dir}/${sub}.ts`, `${dir}/${sub}/index.ts`, `${dir}/${sub}.tsx`]) {
				if (existsSync(candidate)) return candidate;
			}
		}
	}
	return undefined;
}

registerHooks({
	resolve(specifier, context, nextResolve) {
		const found = resolveSource(specifier);
		if (found) return { url: `file://${found}`, shortCircuit: true };
		return nextResolve(specifier, context);
	},
});

/** photon itself, for the fixture images only: the original's own tests build theirs the same way. */
const PHOTON = `${REPOSITORY_ROOT}/node_modules/@silvia-odwyer/photon-node/photon_rs.js`;

const toBase64 = (data) => Buffer.from(data).toString("base64");
const toBytes = (data) => new Uint8Array(Buffer.from(data, "base64"));
const toHex = (pixels) => Buffer.from(pixels).toString("hex");

// Images the original's own tests carry.
const TINY_PNG_2X2 =
	"iVBORw0KGgoAAAANSUhEUgAAAAIAAAACAQMAAABIeJ9nAAAAIGNIUk0AAHomAACAhAAA+gAAAIDoAAB1MAAA6mAAADqYAAAXcJy6UTwAAAAGUExURf8AAP///0EdNBEAAAABYktHRAH/Ai3eAAAAB3RJTUUH6gEOADM5Ddoh/wAAAAxJREFUCNdjYGBgAAAABAABJzQnCgAAACV0RVh0ZGF0ZTpjcmVhdGUAMjAyNi0wMS0xNFQwMDo1MTo1NyswMDowMOnKzHgAAAAldEVYdGRhdGU6bW9kaWZ5ADIwMjYtMDEtMTRUMDA6NTE6NTcrMDA6MDCYl3TEAAAAKHRFWHRkYXRlOnRpbWVzdGFtcAAyMDI2LTAxLTE0VDAwOjUxOjU3KzAwOjAwz4JVGwAAAABJRU5ErkJggg==";
const TINY_JPEG_2X2 =
	"/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAAMCAgMCAgMDAwMEAwMEBQgFBQQEBQoHBwYIDAoMDAsKCwsNDhIQDQ4RDgsLEBYQERMUFRUVDA8XGBYUGBIUFRT/2wBDAQMEBAUEBQkFBQkUDQsNFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBT/wAARCAACAAIDAREAAhEBAxEB/8QAFAABAAAAAAAAAAAAAAAAAAAACf/EABQQAQAAAAAAAAAAAAAAAAAAAAD/xAAVAQEBAAAAAAAAAAAAAAAAAAAGCf/EABQRAQAAAAAAAAAAAAAAAAAAAAD/2gAMAwEAAhEDEQA/AD3VTB3/2Q==";
// 100x100 gray PNG.
const GRAY_PNG_100X100 =
	"iVBORw0KGgoAAAANSUhEUgAAAGQAAABkCAAAAABVicqIAAAAAmJLR0QA/4ePzL8AAAAHdElNRQfqAQ4AMzkN2iH/AAAAP0lEQVRo3u3NQQEAAAQEMASXXYrz2gqst/Lm4ZBIJBKJRCKRSCQSiUQikUgkEolEIpFIJBKJRCKRSCQSiSTsAP1cAUZeKtreAAAAJXRFWHRkYXRlOmNyZWF0ZQAyMDI2LTAxLTE0VDAwOjUxOjU3KzAwOjAw6crMeAAAACV0RVh0ZGF0ZTptb2RpZnkAMjAyNi0wMS0xNFQwMDo1MTo1NyswMDowMJiXdMQAAAAodEVYdGRhdGU6dGltZXN0YW1wADIwMjYtMDEtMTRUMDA6NTE6NTcrMDA6MDDPglUbAAAAAElFTkSuQmCC";
// 200x200 coloured PNG.
const COLORED_PNG_200X200 =
	"iVBORw0KGgoAAAANSUhEUgAAAMgAAADIEAIAAAByquWKAAAAIGNIUk0AAHomAACAhAAA+gAAAIDoAAB1MAAA6mAAADqYAAAXcJy6UTwAAAAGYktHRP///////wlY99wAAAAHdElNRQfqAQ4AMzqU03BFAAAEEElEQVR42u3dvWqUURSF4XXMRAyIhSAWQvwnWtjaWusFx9bW1kKD/wELESxEiBjDjJdwysOC57mCXW32+zGcGbtdACpsdi+T8Xz1GABzm91xMl6sHgNgblzcT/Y+rh4DYG6cv0/2H64eA2BOEgI1fHQHaoyzbXIwVo8BMCcJgRqSEKgxft9Lrn5aPQbA3Ph1klw7Wj0GwJwkBGpYWECN8fMiub63egyAORcWUMPCAmqMH3eTG59XjwEwN76/S24+Wj0GwJwkBGpYWECN8e1fcmuzegyAORcWUMPCAmqM09vJ4dfVYwDMjS9vkzuPV48BMCcJgRqeSAZqjA/nyYP91WMAzElCoIYkBGqMk8Pk6HT1GABzm+3L5JIkBApIQqCGj+5AjfHmb/Lk8uoxAOYkIVBDEgI1LCygxmZ7nFyShEABFxZQw8ICaozXf5KnV1aPATDnwgJqWFhADQsLqOFnDUANFxZQw8ICaoxXZ8mzg9VjAMy5sIAaFhZQw3tYQA1/QgHUkIRADUkI1JCEQA1JCNSQhEANFxZQwzcsoIYkBGpIQqCGJARqSEKghiQEalhYQA1/QgHUcGEBNSwsoIYkBGq4sIAaFhZQw8ICaviGBdRwYQE1LCyghiQEariwgBoWFlDDe1hADS+OAjUkIVBDEgI1JCFQQxICNSQhUMOFBdTwDQuoIQmBGpIQqCEJgRqSEKghCYEaFhZQw4ujQA0XFlDDwgJqSEKghgsLqGFhATUsLKCGb1hADRcWUMPCAmpIQqCGCwuoYWEBNbyHBdTw4ihQQxICNSQhUEMSAjUkIVBDEgI1XFhADd+wgBqSEKghCYEakhCoIQmBGpIQqGFhATW8OArUcGEBNSwsoIYkBGq4sIAaFhZQw8ICaviGBdRwYQE1LCyghiQEariwgBoWFlDDe1hADS+OAjUkIVBDEgI1JCFQQxICNSQhUMOFBdTwDQuoIQmBGpIQqCEJgRqSEKghCYEa49lB8ups9RgAc14cBWpIQqCGhQXUkIRADRcWUMPCAmqMp1eS139WjwEw5xsWUEMSAjUsLKCGJARquLCAGhYWUGM8uZy8+bt6DIA5L44CNSQhUMMTyUCNcXSanByuHgNgThICNSQhUGM82E8+nK8eA2DOzxqAGpIQqDHuPE6+vF09BsDcOPyanN5ePQbAnCQEavgdFlBj3Nok3/6tHgNgzoujQA1JCNQYNx8l39+tHgNgbtz4nPy4u3oMgDlJCNSwsIAa4/pe8vNi9RgAc37WANSQhECNce0o+XWyegyAuXH1U/L73uoxAOYkIVDDwgJqjIORnG1XjwEw508ogBqSEKgx9h8m5+9XjwEwN/Y+Jhf3V48BMCcJgRpjPE+2x6vHAJgbSbLbrR4DYO4/GqiSgXN+ksgAAAAldEVYdGRhdGU6Y3JlYXRlADIwMjYtMDEtMTRUMDA6NTE6NTcrMDA6MDDpysx4AAAAJXRFWHRkYXRlOm1vZGlmeQAyMDI2LTAxLTE0VDAwOjUxOjU3KzAwOjAwmJd0xAAAACh0RVh0ZGF0ZTp0aW1lc3RhbXAAMjAyNi0wMS0xNFQwMDo1MTo1NyswMDowMM+CVRsAAAAASUVORK5CYII=";

/** A 1x1 24bpp red BMP, exactly as the original's `image-process.test.ts` builds it. */
function tinyBmp1x1() {
	const buffer = Buffer.alloc(58);
	buffer.write("BM", 0, "ascii");
	buffer.writeUInt32LE(buffer.length, 2);
	buffer.writeUInt32LE(54, 10);
	buffer.writeUInt32LE(40, 14);
	buffer.writeInt32LE(1, 18);
	buffer.writeInt32LE(1, 22);
	buffer.writeUInt16LE(1, 26);
	buffer.writeUInt16LE(24, 28);
	buffer.writeUInt32LE(0, 30);
	buffer.writeUInt32LE(4, 34);
	buffer[56] = 0xff;
	return buffer;
}

/** A PNG of raw RGBA `pixels`, encoded by photon so both sides decode the same grid. */
function pngOf(photon, pixels, width, height) {
	const image = new photon.PhotonImage(pixels, width, height);
	try {
		return image.get_bytes();
	} finally {
		image.free();
	}
}

/** A PNG of a solid grey rectangle. */
function solidPng(photon, width, height, level) {
	const pixels = new Uint8Array(width * height * 4);
	for (let index = 0; index < pixels.length; index += 4) {
		pixels[index] = level;
		pixels[index + 1] = level;
		pixels[index + 2] = level;
		pixels[index + 3] = 255;
	}
	return pngOf(photon, pixels, width, height);
}

/**
 * A photo-like JPEG: smooth gradients with deterministic noise, so PNG compresses it poorly. This is
 * the original's own `photoLikeJpeg`, the input to its #11551 regression case.
 */
function photoLikeJpeg(photon, width, height) {
	const pixels = new Uint8Array(width * height * 4);
	let seed = 1;
	for (let y = 0; y < height; y++) {
		for (let x = 0; x < width; x++) {
			seed = (seed * 1103515245 + 12345) & 0x7fffffff;
			const noise = seed % 6;
			const index = (y * width + x) * 4;
			pixels[index] = ((x / width) * 200 + noise) | 0;
			pixels[index + 1] = ((y / height) * 200 + noise) | 0;
			pixels[index + 2] = (128 + Math.sin(x / 30) * 60 + noise) | 0;
			pixels[index + 3] = 255;
		}
	}
	const image = new photon.PhotonImage(pixels, width, height);
	try {
		return image.get_bytes_jpeg(85);
	} finally {
		image.free();
	}
}

/** An 8-bit grayscale PNG of any size, without an encoder: the original's own test helper. */
function grayscalePng(width, height) {
	const chunk = (type, body) => {
		const header = Buffer.alloc(8);
		header.writeUInt32BE(body.length, 0);
		header.write(type, 4, "ascii");
		const checksum = Buffer.alloc(4);
		checksum.writeUInt32BE(zlib.crc32(Buffer.concat([header.subarray(4), body])), 0);
		return Buffer.concat([header, body, checksum]);
	};
	const ihdr = Buffer.alloc(13);
	ihdr.writeUInt32BE(width, 0);
	ihdr.writeUInt32BE(height, 4);
	ihdr[8] = 8;
	ihdr[9] = 0;
	const raw = Buffer.alloc((width + 1) * height);
	for (let row = 0; row < height; row++) {
		raw.fill(row % 256, row * (width + 1) + 1, (row + 1) * (width + 1));
	}
	return Buffer.concat([
		Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
		chunk("IHDR", ihdr),
		chunk("IDAT", zlib.deflateSync(raw)),
		chunk("IEND", Buffer.alloc(0)),
	]);
}

// ---------------------------------------------------------------------------------------------
// EXIF crafting. `applyExifOrientation` reads the tag out of the file's own bytes, so these build
// JPEG and WebP containers by hand around a TIFF header that declares one orientation.
// ---------------------------------------------------------------------------------------------

/** A TIFF header with one IFD holding only tag 0x0112 (orientation), in either byte order. */
function tiffWithOrientation(littleEndian, value, { entries = 1, ifdOffset = 8 } = {}) {
	const buffer = Buffer.alloc(8 + 2 + entries * 12 + 4);
	if (littleEndian) {
		buffer.write("II", 0, "ascii");
		buffer.writeUInt16LE(42, 2);
		buffer.writeUInt32LE(ifdOffset, 4);
		buffer.writeUInt16LE(entries, 8);
		if (entries > 0) {
			buffer.writeUInt16LE(0x0112, 10);
			buffer.writeUInt16LE(3, 12);
			buffer.writeUInt32LE(1, 14);
			buffer.writeUInt16LE(value, 18);
		}
	} else {
		buffer.write("MM", 0, "ascii");
		buffer.writeUInt16BE(42, 2);
		buffer.writeUInt32BE(ifdOffset, 4);
		buffer.writeUInt16BE(entries, 8);
		if (entries > 0) {
			buffer.writeUInt16BE(0x0112, 10);
			buffer.writeUInt16BE(3, 12);
			buffer.writeUInt32BE(1, 14);
			buffer.writeUInt16BE(value, 18);
		}
	}
	return buffer;
}

const XMP_PAYLOAD = Buffer.from("http://ns.adobe.com/xap/1.0/\0<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"/>");

/** A JPEG APP1 segment: `0xFFE1`, a big-endian length, then the payload. */
function app1(payload) {
	const segment = Buffer.alloc(payload.length + 4);
	segment[0] = 0xff;
	segment[1] = 0xe1;
	segment.writeUInt16BE(payload.length + 2, 2);
	segment.set(payload, 4);
	return segment;
}

/** A minimal JPEG: SOI, an XMP APP1, the given segments, EOI. */
function jpegWith(...segments) {
	return Buffer.concat([Buffer.from([0xff, 0xd8]), app1(XMP_PAYLOAD), ...segments, Buffer.from([0xff, 0xd9])]);
}

const exifPayload = (tiff) => Buffer.concat([Buffer.from("Exif\0\0", "latin1"), tiff]);

/** A RIFF chunk of any kind, padded to an even size. */
function riffChunk(id, payload) {
	const chunk = Buffer.alloc(8 + payload.length + (payload.length % 2));
	chunk.write(id, 0, "ascii");
	chunk.writeUInt32LE(payload.length, 4);
	chunk.set(payload, 8);
	return chunk;
}

/**
 * A RIFF/WebP container with one `EXIF` chunk, after any `leading` chunks.
 *
 * `declaredSize` writes a size the buffer does not hold, which is what a truncated file claims.
 */
function webpWithExif(chunkPayload, { declaredSize, leading = [] } = {}) {
	const chunk = Buffer.alloc(8 + chunkPayload.length + (chunkPayload.length % 2));
	chunk.write("EXIF", 0, "ascii");
	chunk.writeUInt32LE(declaredSize ?? chunkPayload.length, 4);
	chunk.set(chunkPayload, 8);
	return Buffer.concat([
		Buffer.from("RIFF", "ascii"),
		Buffer.from([0, 0, 0, 0]),
		Buffer.from("WEBP", "ascii"),
		...leading,
		chunk,
	]);
}

/** A bare RIFF/WebP header, with `leading` chunks and nothing else. */
function webpWith(...leading) {
	return Buffer.concat([
		Buffer.from("RIFF", "ascii"),
		Buffer.from([0, 0, 0, 0]),
		Buffer.from("WEBP", "ascii"),
		...leading,
	]);
}

// ---------------------------------------------------------------------------------------------
// The EXIF stub: photon's three calls in ordinary JS, so the recorded pixels are the original's
// decision rather than WASM's.
// ---------------------------------------------------------------------------------------------

function flipHorizontal(pixels, width) {
	const out = new Uint8Array(pixels.length);
	const rows = pixels.length / (width * 4);
	for (let y = 0; y < rows; y++) {
		for (let x = 0; x < width; x++) {
			const from = (y * width + x) * 4;
			const to = (y * width + (width - 1 - x)) * 4;
			out.set(pixels.subarray(from, from + 4), to);
		}
	}
	return out;
}

function flipVertical(pixels, width) {
	const out = new Uint8Array(pixels.length);
	const rows = pixels.length / (width * 4);
	for (let y = 0; y < rows; y++) {
		const from = y * width * 4;
		const to = (rows - 1 - y) * width * 4;
		out.set(pixels.subarray(from, from + width * 4), to);
	}
	return out;
}

/** A stand-in for `PhotonImage` that holds its pixels in JS. */
class StubImage {
	constructor(rawPixels, width, height) {
		this.pixels = rawPixels;
		this.width = width;
		this.height = height;
	}
	get_width() {
		return this.width;
	}
	get_height() {
		return this.height;
	}
	get_raw_pixels() {
		return this.pixels;
	}
	free() {}
}

export async function generate() {
	const photon = await import(PHOTON);
	const exif = await import(`${SOURCE}/utils/exif-orientation.ts`);
	const core = await import(`${SOURCE}/utils/image-resize-core.ts`);
	const resize = await import(`${SOURCE}/utils/image-resize.ts`);
	const convert = await import(`${SOURCE}/utils/image-convert.ts`);
	const process = await import(`${SOURCE}/utils/image-process.ts`);
	const toolResultImages = await import(`${SOURCE}/utils/tool-result-images.ts`);

	// The 3x2 grid every orientation case is applied to: distinct pixels, so each of the eight
	// transforms produces a distinct result and no two cases can be confused.
	const gridWidth = 3;
	const gridHeight = 2;
	const grid = new Uint8Array([
		1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255, 13, 14, 15, 255, 16, 17, 18, 255,
	]);
	const gridPng = pngOf(photon, grid, gridWidth, gridHeight);

	const images = {
		tinyPng2x2: TINY_PNG_2X2,
		tinyJpeg2x2: TINY_JPEG_2X2,
		grayPng100x100: GRAY_PNG_100X100,
		coloredPng200x200: COLORED_PNG_200X200,
		widePng100x50: toBase64(solidPng(photon, 100, 50, 90)),
		tallPng50x100: toBase64(solidPng(photon, 50, 100, 160)),
		photoJpeg1200x800: toBase64(photoLikeJpeg(photon, 1200, 800)),
		tinyBmp1x1: toBase64(tinyBmp1x1()),
		gridPng3x2: toBase64(gridPng),
		tallPng2400x4800: toBase64(grayscalePng(2400, 4800)),
		widePng2400x100: toBase64(grayscalePng(2400, 100)),
		notAnImage: "bm90LWFuLWltYWdl",
		// A PNG header (signature, the 13-byte IHDR length, `IHDR`) and no decodable body: the detector
		// accepts it as `image/png`, so the read tool takes the image path and the pipeline reports the
		// omission.
		brokenPng: toBase64(
			Buffer.concat([
				Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
				Buffer.from([0, 0, 0, 13]),
				Buffer.from("IHDR", "ascii"),
				Buffer.alloc(16),
			]),
		),
	};

	const orientation = recordOrientation(exif, gridPng, grid, gridWidth, gridHeight);

	// -- resize decisions ---------------------------------------------------------------------

	const resizeCases = [];
	const resizeCase = async (name, image, mimeType, options) => {
		const result = await core.resizeImageInProcess(toBytes(images[image]), mimeType, options);
		resizeCases.push({
			name,
			image,
			mimeType,
			options: options ?? null,
			result:
				result === null
					? null
					: {
							wasResized: result.wasResized,
							width: result.width,
							height: result.height,
							originalWidth: result.originalWidth,
							originalHeight: result.originalHeight,
							mimeType: result.mimeType,
							// An unchanged image comes back as the input's own base64; a resized one is
							// resampled pixels, which are not compared.
							dataEqualsInput: result.data === images[image],
						},
		});
	};

	await resizeCase("within-every-limit-png", "tinyPng2x2", "image/png", {
		maxWidth: 100,
		maxHeight: 100,
		maxBytes: 1024 * 1024,
	});
	await resizeCase("within-every-limit-jpeg", "tinyJpeg2x2", "image/jpeg", {
		maxWidth: 100,
		maxHeight: 100,
		maxBytes: 1024 * 1024,
	});
	await resizeCase("within-every-limit-with-an-empty-mime-type", "tinyPng2x2", "", {
		maxWidth: 100,
		maxHeight: 100,
		maxBytes: 1024 * 1024,
	});
	await resizeCase("square-limit-on-a-square-image", "grayPng100x100", "image/png", {
		maxWidth: 50,
		maxHeight: 50,
		maxBytes: 1024 * 1024,
	});
	await resizeCase("width-limit-on-a-wide-image", "widePng100x50", "image/png", {
		maxWidth: 40,
		maxHeight: 40,
		maxBytes: 1024 * 1024,
	});
	await resizeCase("height-limit-on-a-tall-image", "tallPng50x100", "image/png", {
		maxWidth: 40,
		maxHeight: 40,
		maxBytes: 1024 * 1024,
	});
	await resizeCase("both-limits-on-a-tall-image", "tallPng50x100", "image/png", {
		maxWidth: 40,
		maxHeight: 30,
		maxBytes: 1024 * 1024,
	});
	await resizeCase("a-photo-shrinks-to-jpeg", "photoJpeg1200x800", "image/jpeg", {
		maxWidth: 1000,
		maxHeight: 1000,
	});
	await resizeCase("one-byte-limit-runs-the-shrink-loop-to-nothing", "coloredPng200x200", "image/png", {
		maxWidth: 2000,
		maxHeight: 2000,
		maxBytes: 1,
	});
	await resizeCase("zero-byte-limit", "coloredPng200x200", "image/png", {
		maxWidth: 2000,
		maxHeight: 2000,
		maxBytes: 0,
	});
	await resizeCase("undecodable-bytes", "notAnImage", "image/png", null);
	await resizeCase("empty-bytes", "notAnImage", "image/jpeg", { maxBytes: 0 });

	// -- PNG conversion -----------------------------------------------------------------------

	const conversionCases = [];
	const conversionCase = async (name, image, mimeType) => {
		const input = images[image];
		const result = await convert.convertToPng(input, mimeType);
		conversionCases.push({
			name,
			image,
			mimeType,
			result:
				result === null
					? null
					: {
							mimeType: result.mimeType,
							dataEqualsInput: result.data === input,
							// PNG's eight-byte signature: what the format decision has to produce.
							pngMagic: Buffer.from(result.data, "base64").subarray(0, 8).toString("hex"),
						},
		});
	};

	await conversionCase("png-is-returned-untouched", "tinyPng2x2", "image/png");
	await conversionCase("jpeg-is-reencoded", "tinyJpeg2x2", "image/jpeg");
	await conversionCase("bmp-is-reencoded", "tinyBmp1x1", "image/bmp");
	await conversionCase("undecodable-bytes", "notAnImage", "image/jpeg");

	const transcoder = await convert.loadPngTranscoder();
	const transcoderCases = [];
	for (const [name, image, mimeType] of [
		["png", "tinyPng2x2", "image/png"],
		["jpeg", "tinyJpeg2x2", "image/jpeg"],
		["undecodable", "notAnImage", "image/jpeg"],
	]) {
		const output = transcoder === undefined ? null : transcoder(images[image], mimeType);
		transcoderCases.push({
			name,
			image,
			mimeType,
			transcoderAvailable: transcoder !== undefined,
			output:
				output === null
					? null
					: {
							pngMagic: Buffer.from(output, "base64").subarray(0, 8).toString("hex"),
							dataEqualsInput: output === images[image],
						},
		});
	}

	// -- the inline pipeline ------------------------------------------------------------------

	const processCases = [];
	const processCase = async (name, image, mimeType, options) => {
		const result = await process.processImage(toBytes(images[image]), mimeType, options);
		processCases.push({
			name,
			image,
			mimeType,
			options: options ?? null,
			result: result.ok
				? {
						ok: true,
						mimeType: result.mimeType,
						hints: result.hints,
						dataEqualsInput: result.data === images[image],
						// The payload's signature: PNG for a converted image, the input's own format when
						// nothing was resized.
						magic: Buffer.from(result.data, "base64").subarray(0, 8).toString("hex"),
					}
				: { ok: false, message: result.message },
		});
	};

	await processCase("bmp-converted-without-resizing", "tinyBmp1x1", "image/bmp", { autoResizeImages: false });
	await processCase("bmp-converted-then-resized", "tinyBmp1x1", "image/bmp", null);
	await processCase("png-without-resizing", "tinyPng2x2", "image/png", { autoResizeImages: false });
	await processCase("png-with-resizing", "tinyPng2x2", "image/png", null);
	await processCase("jpg-alias-is-normalized", "tinyJpeg2x2", "image/jpg", { autoResizeImages: false });
	await processCase("mime-parameters-are-normalized", "tinyJpeg2x2", "IMAGE/JPEG; charset=binary", {
		autoResizeImages: false,
	});
	await processCase("empty-mime-type-is-converted", "tinyPng2x2", "", { autoResizeImages: false });
	await processCase("unconvertible-type", "notAnImage", "application/pdf", { autoResizeImages: false });
	await processCase("undecodable-png", "notAnImage", "image/png", null);
	await processCase("oversized-image-keeps-its-note", "coloredPng200x200", "image/png", {
		autoResizeImages: true,
		resizeOptions: { maxWidth: 100, maxHeight: 100, maxBytes: 1024 * 1024 },
	});

	// -- the dimension note -------------------------------------------------------------------

	const dimensionNoteCases = [];
	for (const [name, value] of [
		["not-resized", { originalWidth: 100, originalHeight: 100, width: 100, height: 100, wasResized: false }],
		["halved", { originalWidth: 2000, originalHeight: 1000, width: 1000, height: 500, wasResized: true }],
		["2400x4800", { originalWidth: 2400, originalHeight: 4800, width: 1000, height: 2000, wasResized: true }],
		["one-and-a-half", { originalWidth: 3, originalHeight: 2, width: 2, height: 2, wasResized: true }],
		["one-third", { originalWidth: 1, originalHeight: 3, width: 3, height: 1, wasResized: true }],
		["two-and-a-third", { originalWidth: 7, originalHeight: 5, width: 3, height: 2, wasResized: true }],
		["just-over-one", { originalWidth: 201, originalHeight: 200, width: 200, height: 200, wasResized: true }],
		["fractional-target", { originalWidth: 100, originalHeight: 100, width: 99.5, height: 100, wasResized: true }],
	]) {
		dimensionNoteCases.push({
			name,
			...value,
			mimeType: "image/png",
			data: "",
			note: resize.formatDimensionNote({ ...value, mimeType: "image/png", data: "" }) ?? null,
		});
	}

	// -- tool result block selection ----------------------------------------------------------

	// A block that was left alone may not be a PNG at all, so its dimensions are read only when the
	// signature says there is an IHDR to read.
	const pngDimensions = (data) => {
		const buffer = Buffer.from(data, "base64");
		const isPng = buffer.subarray(0, 8).toString("hex") === "89504e470d0a1a0a";
		return isPng ? { width: buffer.readUInt32BE(16), height: buffer.readUInt32BE(20) } : null;
	};

	const toolResultCases = [];
	const toolResultCase = async (name, entries, options) => {
		const content = entries.map((entry) =>
			entry.text !== undefined
				? { type: "text", text: entry.text }
				: { type: "image", data: images[entry.image], mimeType: entry.mimeType },
		);
		const normalized = await toolResultImages.normalizeToolResultImages(content, options);
		toolResultCases.push({
			name,
			content: entries,
			options: options ?? null,
			sameArray: normalized === content,
			blocks: normalized.map((block) =>
				block.type === "image"
					? {
							type: "image",
							mimeType: block.mimeType,
							// A block that kept the caller's bytes is one of the recorded inputs; a converted
							// or resized one is this suite's own pixels and only its format is compared.
							dataIsOneOfTheInputs: Object.values(images).includes(block.data),
							pngMagic: Buffer.from(block.data, "base64").subarray(0, 8).toString("hex"),
							dimensions: pngDimensions(block.data),
						}
					: { type: "text", text: block.text },
			),
		});
	};

	await toolResultCase("no-image-blocks", [{ text: "no images here" }], null);
	await toolResultCase(
		"already-within-limits",
		[
			{ text: "screenshot" },
			{ image: "tinyPng2x2", mimeType: "image/png" },
		],
		null,
	);
	await toolResultCase("oversized-image", [{ image: "tallPng2400x4800", mimeType: "image/png" }], null);
	await toolResultCase(
		"oversized-image-with-autoresize-off",
		[{ image: "tallPng2400x4800", mimeType: "image/png" }],
		{ autoResizeImages: false },
	);
	await toolResultCase(
		"bmp-converted-with-autoresize-off",
		[{ image: "tinyBmp1x1", mimeType: "image/bmp" }],
		{ autoResizeImages: false },
	);
	await toolResultCase("undecodable-image", [{ image: "notAnImage", mimeType: "image/png" }], null);
	await toolResultCase(
		"surrounding-text-is-preserved",
		[
			{ text: "before" },
			{ image: "widePng2400x100", mimeType: "image/png" },
			{ text: "after" },
		],
		null,
	);

	// -- the read tool's image branch -------------------------------------------------------------
	//
	// `read.ts` is run for real, against files written to a temporary directory, with the `ctx` a
	// session supplies. What is recorded is what the tool replies: the blocks in order, whether an
	// image block kept the caller's bytes, and the details. The note's text is the model-facing part
	// (the resize hints and the omission messages), so it is compared in full.

	const fs = await import("node:fs");
	const os = await import("node:os");
	const path = await import("node:path");
	const read = await import(`${SOURCE}/core/tools/read.ts`);

	const readDirectory = fs.mkdtempSync(path.join(os.tmpdir(), "pi-read-images-"));
	const readFileOf = (image) => {
		const file = path.join(readDirectory, `${image}.bin`);
		fs.writeFileSync(file, Buffer.from(images[image], "base64"));
		return file;
	};

	// The profile every image-capable catalog entry carries, which is also the pipeline's default.
	const CATALOG_PROFILE = { maxWidth: 2000, maxHeight: 2000, maxBytes: 4718592, jpegQuality: 80 };
	const imageModel = (id, profile) => ({
		id,
		provider: "openai",
		input: ["text", "image"],
		inputLimits: { images: { resize: profile } },
	});

	const readToolCases = [];
	const readCase = async (name, image, { model, options, withContext = true } = {}) => {
		const tool = read.createReadToolDefinition(readDirectory, options);
		const ctx = withContext ? { cwd: readDirectory, ...(model ? { model } : {}) } : undefined;
		const result = await tool.execute("read-1", { path: readFileOf(image) }, undefined, undefined, ctx);
		readToolCases.push({
			name,
			image,
			model: model ?? null,
			options: options ?? null,
			withContext,
			blocks: result.content.map((block) =>
				block.type === "image"
					? {
							type: "image",
							mimeType: block.mimeType,
							// `true` says the block carries the file's own bytes: the unchanged path is
							// compared byte for byte. A resized or converted block is resampled pixels.
							dataEqualsInput: Object.values(images).includes(block.data),
							pngMagic: Buffer.from(block.data, "base64").subarray(0, 8).toString("hex"),
							dimensions: pngDimensions(block.data),
						}
					: { type: "text", text: block.text },
			),
			details: result.details ?? null,
			structured: result.structuredContent,
		});
	};

	await readCase("plain-png", "tinyPng2x2", { model: imageModel("gpt-4o", CATALOG_PROFILE) });
	await readCase("plain-jpeg", "tinyJpeg2x2", { model: imageModel("gpt-4o", CATALOG_PROFILE) });
	await readCase("oversized-png-resized", "widePng100x50", {
		model: imageModel("small-image-model", { maxWidth: 50, maxHeight: 50, maxBytes: 1024 * 1024, jpegQuality: 80 }),
	});
	await readCase("text-only-model", "tinyPng2x2", {
		model: { id: "gpt-3.5-turbo", provider: "openai", input: ["text"] },
	});
	await readCase("no-context", "tinyPng2x2", { withContext: false });
	await readCase("no-model-in-context", "widePng100x50", {
		options: { resizeOptions: { maxWidth: 50, maxHeight: 50, maxBytes: 1024 * 1024, jpegQuality: 80 } },
	});
	await readCase("bmp-converted-to-png", "tinyBmp1x1", {
		model: imageModel("gpt-4o", CATALOG_PROFILE),
	});
	await readCase("undecodable-png", "brokenPng", { model: imageModel("gpt-4o", CATALOG_PROFILE) });
	await readCase("no-autoresize", "widePng100x50", {
		model: imageModel("small-image-model", { maxWidth: 50, maxHeight: 50, maxBytes: 1024 * 1024, jpegQuality: 80 }),
		options: { autoResizeImages: false },
	});

	return {
		images,
		orientation,
		resizeCases,
		conversionCases,
		transcoderCases,
		processCases,
		dimensionNoteCases,
		toolResultCases,
		readToolCases,
	};
}

/**
 * The EXIF group: every crafted file applied to the one 3x2 grid, plus the eight canonical buffers
 * that define what each orientation number does.
 *
 * `getExifOrientation` is module-private, so the number is not read directly. The eight canonical
 * little-endian JPEGs are recorded first, their results are required to be pairwise distinct, and
 * every other case's number is then the canonical case it matches. That is a derivation from the
 * implementation's own outputs, not a table written down by hand.
 */
function recordOrientation(exif, gridPng, grid, width, height) {
	const record = (name, fileBytes) => {
		const operations = [];
		const stub = {
			// `applyExifOrientation` builds a rotated image with `new photon.PhotonImage(...)`, so the
			// stub class has to be reachable under that name.
			PhotonImage: StubImage,
			fliph(image) {
				operations.push("fliph");
				image.pixels = flipHorizontal(image.pixels, image.width);
			},
			flipv(image) {
				operations.push("flipv");
				image.pixels = flipVertical(image.pixels, image.width);
			},
		};
		const image = new StubImage(new Uint8Array(grid), width, height);
		const result = exif.applyExifOrientation(stub, image, new Uint8Array(fileBytes));
		return {
			name,
			file: toBase64(fileBytes),
			operations,
			sameImage: result === image,
			width: result.get_width(),
			height: result.get_height(),
			pixels: toHex(result.get_raw_pixels()),
		};
	};

	const canonical = [];
	for (let value = 1; value <= 8; value++) {
		canonical.push(record(`orientation-${value}`, jpegWith(app1(exifPayload(tiffWithOrientation(true, value))))));
	}
	const signatureOf = (entry) => `${entry.sameImage}:${entry.width}x${entry.height}:${entry.pixels}`;
	const bySignature = new Map();
	for (const entry of canonical) {
		entry.orientation = Number(entry.name.slice("orientation-".length));
		if (bySignature.has(signatureOf(entry))) {
			throw new Error(`${entry.name} and ${bySignature.get(signatureOf(entry)).name} are indistinguishable`);
		}
		bySignature.set(signatureOf(entry), entry);
	}

	const cases = [...canonical];
	const addCase = (entry) => {
		const match = bySignature.get(signatureOf(entry));
		if (match === undefined) {
			throw new Error(`${entry.name} applies a transform no orientation number produces`);
		}
		entry.orientation = match.orientation;
		cases.push(entry);
	};

	// Not a JPEG or a WebP at all: nothing to read.
	addCase(record("png-bytes", gridPng));
	addCase(record("empty", new Uint8Array()));
	addCase(record("one-byte", new Uint8Array([0xff])));
	addCase(record("text", new Uint8Array(Buffer.from("hello, world"))));
	addCase(record("gif-bytes", new Uint8Array(Buffer.from("GIF89a................", "ascii"))));
	addCase(record("webp-header-only", webpWith()));

	// JPEG marker walking.
	addCase(record("jpeg-soi-only", Buffer.from([0xff, 0xd8])));
	addCase(record("jpeg-without-app1", Buffer.concat([Buffer.from([0xff, 0xd8]), Buffer.from([0xff, 0xd9])])));
	addCase(record("jpeg-app1-is-xmp", jpegWith()));
	addCase(
		record(
			"jpeg-xmp-before-exif",
			Buffer.concat([
				Buffer.from([0xff, 0xd8]),
				app1(XMP_PAYLOAD),
				app1(exifPayload(tiffWithOrientation(true, 6))),
				Buffer.from([0xff, 0xd9]),
			]),
		),
	);
	addCase(
		record(
			"jpeg-fill-bytes-before-marker",
			Buffer.concat([
				Buffer.from([0xff, 0xd8, 0xff, 0xff]),
				app1(exifPayload(tiffWithOrientation(true, 8))),
				Buffer.from([0xff, 0xd9]),
			]),
		),
	);
	addCase(
		record(
			"jpeg-app1-length-past-the-end",
			Buffer.concat([
				Buffer.from([0xff, 0xd8, 0xff, 0xe1, 0x00, 0x40]),
				Buffer.from("Exif\0\0", "latin1"),
				Buffer.from([0x49, 0x49]),
			]),
		),
	);
	addCase(record("jpeg-byte-that-is-not-a-marker", Buffer.from([0xff, 0xd8, 0x00, 0x00, 0x11, 0x22])));
	addCase(record("jpeg-app1-at-the-end", Buffer.from([0xff, 0xd8, 0xff, 0xe1])));

	// TIFF headers: byte order, value range, entry counts and offsets that leave the buffer.
	addCase(record("exif-big-endian-orientation-3", jpegWith(app1(exifPayload(tiffWithOrientation(false, 3))))));
	addCase(record("exif-big-endian-orientation-8", jpegWith(app1(exifPayload(tiffWithOrientation(false, 8))))));
	addCase(record("exif-orientation-0", jpegWith(app1(exifPayload(tiffWithOrientation(true, 0))))));
	addCase(record("exif-orientation-9", jpegWith(app1(exifPayload(tiffWithOrientation(true, 9))))));
	addCase(record("exif-with-no-entries", jpegWith(app1(exifPayload(tiffWithOrientation(true, 6, { entries: 0 }))))));
	addCase(
		record(
			"exif-ifd-offset-past-the-end",
			jpegWith(app1(exifPayload(tiffWithOrientation(true, 6, { ifdOffset: 0x1000 })))),
		),
	);
	addCase(
		record(
			"exif-ifd-offset-with-the-top-bit-set",
			jpegWith(app1(exifPayload(tiffWithOrientation(true, 6, { ifdOffset: 0x80000000 })))),
		),
	);
	addCase(
		record(
			"exif-tiff-header-truncated",
			jpegWith(app1(Buffer.concat([Buffer.from("Exif\0\0", "latin1"), Buffer.from([0x49, 0x49, 0x2a])]))),
		),
	);
	addCase(
		record(
			"exif-entry-truncated",
			jpegWith(
				app1(
					exifPayload(
						Buffer.concat([
							Buffer.from([0x49, 0x49, 0x2a, 0x00, 0x08, 0x00, 0x00, 0x00]),
							Buffer.from([0x01, 0x00]),
							Buffer.from([0x12, 0x01, 0x03, 0x00]),
						]),
					),
				),
			),
		),
	);
	addCase(
		record(
			"exif-another-tag-first",
			jpegWith(
				app1(
					exifPayload(
						Buffer.concat([
							Buffer.from([0x49, 0x49, 0x2a, 0x00, 0x08, 0x00, 0x00, 0x00]),
							Buffer.from([0x02, 0x00]),
							// 0x010F Make, then 0x0112 orientation.
							Buffer.from([0x0f, 0x01, 0x02, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]),
							Buffer.from([0x12, 0x01, 0x03, 0x00, 0x01, 0x00, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00]),
							Buffer.from([0x00, 0x00, 0x00, 0x00]),
						]),
					),
				),
			),
		),
	);

	// WebP chunk walking.
	addCase(record("webp-plain-exif", webpWithExif(tiffWithOrientation(true, 3))));
	addCase(record("webp-exif-with-payload-marker", webpWithExif(exifPayload(tiffWithOrientation(true, 5)))));
	addCase(
		record(
			"webp-chunk-before-exif",
			webpWithExif(tiffWithOrientation(true, 7), { leading: [riffChunk("VP8X", Buffer.alloc(10, 1))] }),
		),
	);
	addCase(
		record(
			"webp-odd-sized-chunk-before-exif",
			webpWithExif(tiffWithOrientation(true, 4), { leading: [riffChunk("ICCP", Buffer.alloc(3, 2))] }),
		),
	);
	addCase(
		record(
			"webp-exif-chunk-past-the-end",
			webpWithExif(tiffWithOrientation(true, 6), { declaredSize: 400 }),
		),
	);
	addCase(record("webp-without-exif", webpWith(riffChunk("VP8X", Buffer.alloc(10, 3)))));

	return cases;
}

if (import.meta.main) {
	const { writeFileSync } = await import("node:fs");
	const fixture = await generate();
	writeFileSync(process.argv[2], JSON.stringify(fixture, null, "\t"));
	console.error(`coding_agent_images: ${JSON.stringify(fixture).length} bytes`);
}
