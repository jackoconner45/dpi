// Golden values for the wheel-event-to-line-count conversion.
//
// The accelerator's only inputs are the configured line count, the accelerate flag, and the event
// time, and its only output is a line count per event. Every sequence below is fed to the real
// `WheelScrollAccelerator` with explicit times, so the port's timing arithmetic is compared against
// the original's rather than against a reading of it.

import { WheelScrollAccelerator } from "/home/malachi/pi/packages/tui/src/wheel-scroll.ts";

/** Run a sequence of gaps after an initial event at t=0, collecting every line count. */
function run(lines, accelerate, gaps, directions = []) {
	const accelerator = new WheelScrollAccelerator(lines, accelerate);
	let now = 0;
	const counts = [accelerator.next(1, now)];
	for (let index = 0; index < gaps.length; index++) {
		now += gaps[index];
		counts.push(accelerator.next(directions[index] ?? 1, now));
	}
	return counts;
}

export async function generate() {
	/**
	 * Timing curves.
	 *
	 * The gap sets are chosen at the boundaries the implementation names: below the burst floor,
	 * exactly at it, at the reference gap, at the gesture gap, and past it. A slow stream, a fast
	 * stream and a stream that changes rate mid-gesture cover the moving average and the carry.
	 */
	const timing = [];
	const gapSets = [
		{ name: "reference", gaps: [100, 100, 100, 100] },
		{ name: "double", gaps: [50, 50, 50, 50] },
		{ name: "fast", gaps: [20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20] },
		{ name: "burst-floor", gaps: [4, 4, 4, 4, 4] },
		{ name: "burst-edge", gaps: [5, 5, 5, 5] },
		{ name: "sub-millisecond", gaps: [1, 1, 1, 1] },
		{ name: "gesture-edge", gaps: [200, 200] },
		{ name: "past-gesture", gaps: [201, 201] },
		{ name: "pause", gaps: [20, 20, 1000, 20, 20] },
		{ name: "settling", gaps: [100, 80, 80, 80, 80, 80, 80, 80] },
		{ name: "mixed", gaps: [30, 120, 7, 250, 40] },
	];
	for (const set of gapSets) {
		timing.push({ lines: "auto", accelerate: true, name: set.name, gaps: set.gaps, counts: run("auto", true, set.gaps) });
	}

	/** Direction changes: a reversal always starts a new gesture. */
	const directions = [];
	for (const sequence of [[-1], [1, -1], [-1, -1], [-1, 1, -1, 1]]) {
		const gaps = sequence.map(() => 20);
		directions.push({ gaps, directions: sequence, counts: run("auto", true, gaps, sequence) });
	}

	/** Fixed counts, including the clamp at zero and a fractional count. */
	const fixed = [];
	for (const lines of [0, 1, 2, 3, 6, 0.5, 2.7]) {
		fixed.push({ lines, counts: run(lines, true, [20, 20, 20]) });
	}

	/** A terminal whose wheel deltas are already accelerated moves exactly one line. */
	const unaccelerated = [];
	for (const set of gapSets) {
		unaccelerated.push({ name: set.name, gaps: set.gaps, counts: run("auto", false, set.gaps) });
	}

	return { timing, directions, fixed, unaccelerated };
}
