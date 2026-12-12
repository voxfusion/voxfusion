/**
 * The hero's spectrogram: synthetic speech drawn the way a speech model sees
 * it (a log-Mel spectrogram, newest sound on the right), with the words of
 * the sentence appearing underneath as each one finishes.
 *
 * Nothing is recorded: the "voice" is made up from harmonics shaped by vowel
 * formants, noise for consonants, and pauses between words.
 *
 * Markup: <canvas data-spectrogram> and an element [data-spectrogram-words];
 * the sentences come as JSON in [data-spectrogram-sentences].
 */
const ROWS = 96;
const COLS_PER_SECOND = 34;
const MAX_HZ = 8000;
// Dark violet to warm cream. Kept below "neon" saturation on purpose.
const PALETTE: [number, number, number][] = [
	[14, 12, 20],
	[34, 22, 48],
	[74, 34, 78],
	[128, 48, 88],
	[184, 78, 82],
	[222, 128, 92],
	[240, 182, 128],
	[248, 226, 186],
];
const VOWELS: [number, number, number][] = [
	[730, 1090, 2440],
	[270, 2290, 3010],
	[530, 1840, 2480],
	[570, 840, 2410],
	[300, 870, 2240],
	[660, 1720, 2410],
	[490, 1350, 1690],
	[440, 1020, 2240],
];

type Column = {
	kind: "voiced" | "noise" | "quiet";
	f0: number;
	formants: [number, number, number];
	gain: number;
};
type Segment = { columns: Column[]; word?: string; sentenceEnd?: boolean };

const mel = (hz: number) => 2595 * Math.log10(1 + hz / 700);
const hzOfMel = (m: number) => 700 * (10 ** (m / 2595) - 1);
const rowHz = Array.from({ length: ROWS }, (_, r) => hzOfMel(((r + 0.5) / ROWS) * mel(MAX_HZ)));
const LUT = (() => {
	const lut = new Uint8ClampedArray(256 * 3);
	for (let i = 0; i < 256; i++) {
		const x = (i / 255) * (PALETTE.length - 1);
		const a = Math.floor(x);
		const b = Math.min(a + 1, PALETTE.length - 1);
		const t = x - a;
		for (let c = 0; c < 3; c++)
			lut[i * 3 + c] = PALETTE[a][c] + (PALETTE[b][c] - PALETTE[a][c]) * t;
	}
	return lut;
})();

// A small deterministic random source, so the first frame is the same on every load.
function rng(seed: number) {
	let s = seed >>> 0;
	return () => {
		s = (s * 1664525 + 1013904223) >>> 0;
		return s / 4294967296;
	};
}

function* speech(sentences: string[], random: () => number): Generator<Segment> {
	for (let n = 0; ; n++) {
		const words = sentences[n % sentences.length].split(" ");
		const base = 105 + random() * 90;
		for (let w = 0; w < words.length; w++) {
			const word = words[w];
			const columns: Column[] = [];
			const letters = word.replace(/[^\p{L}\p{N}]/gu, "").length || 1;
			const syllables = Math.max(1, Math.round(letters / 3));
			if (/^(s|sh|f|th|z|c[eiy]|h|x)/i.test(word)) {
				const len = 3 + Math.floor(random() * 4);
				for (let i = 0; i < len; i++)
					columns.push({ kind: "noise", f0: 0, formants: VOWELS[0], gain: 0.55 + random() * 0.25 });
			}
			for (let s = 0; s < syllables; s++) {
				const from = VOWELS[Math.floor(random() * VOWELS.length)];
				const to = VOWELS[Math.floor(random() * VOWELS.length)];
				const len = 5 + Math.floor(random() * 6);
				// Pitch falls over the sentence and moves a little within each syllable.
				const f0 = base * (1 - (w / words.length) * 0.22) * (0.94 + random() * 0.14);
				for (let i = 0; i < len; i++) {
					const t = i / len;
					const formants = from.map((f, k) => f + (to[k] - f) * t) as [number, number, number];
					const env = Math.sin(Math.PI * Math.min(1, (i + 1) / len)) ** 0.5;
					columns.push({
						kind: "voiced",
						f0: f0 * (1 + 0.06 * Math.sin(t * Math.PI)),
						formants,
						gain: 0.5 + 0.5 * env,
					});
				}
				if (s < syllables - 1 && random() < 0.5)
					columns.push({ kind: "noise", f0: 0, formants: from, gain: 0.25 });
			}
			if (/[td,.?!]$/i.test(word))
				columns.push({ kind: "noise", f0: 0, formants: VOWELS[1], gain: 0.4 });
			yield { columns, word };
			const gap = /[,.?!]$/.test(word) ? 6 : 2 + Math.floor(random() * 2);
			yield {
				columns: Array.from(
					{ length: gap },
					() => ({ kind: "quiet", f0: 0, formants: VOWELS[0], gain: 0 }) as Column
				),
			};
		}
		yield {
			columns: Array.from(
				{ length: 46 },
				() => ({ kind: "quiet", f0: 0, formants: VOWELS[0], gain: 0 }) as Column
			),
			sentenceEnd: true,
		};
	}
}

function energy(col: Column, hz: number, random: () => number) {
	const floor = 0.004 + random() * 0.006;
	if (col.kind === "quiet") return floor;
	if (col.kind === "noise") {
		const hp = 1 / (1 + Math.exp(-(hz - 3200) / 700));
		return floor + col.gain * 0.12 * hp * (0.3 + random() * 0.7);
	}
	const [f1, f2, f3] = col.formants;
	const env =
		Math.exp(-(((hz - f1) / 160) ** 2)) +
		0.75 * Math.exp(-(((hz - f2) / 220) ** 2)) +
		0.4 * Math.exp(-(((hz - f3) / 300) ** 2)) +
		0.18 * Math.exp(-hz / 900);
	const comb = ((1 + Math.cos((2 * Math.PI * hz) / col.f0)) / 2) ** 8;
	const tilt = 1 / (1 + hz / 2500);
	return floor + col.gain * env * tilt * (0.12 + 0.88 * comb) * (0.85 + random() * 0.3);
}

export function startSpectrogram() {
	const canvas = document.querySelector<HTMLCanvasElement>("[data-spectrogram]");
	const wordsEl = document.querySelector<HTMLElement>("[data-spectrogram-words]");
	const source = document.querySelector<HTMLElement>("[data-spectrogram-sentences]");
	if (!canvas || !wordsEl || !source) return;
	const ctx = canvas.getContext("2d");
	if (!ctx) return;

	const sentences: string[] = JSON.parse(source.textContent || "[]");
	const random = rng(7);
	const reduce = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
	const cols = Math.max(120, Math.min(420, Math.round(canvas.getBoundingClientRect().width / 4)));
	canvas.width = cols;
	canvas.height = ROWS;
	const image = ctx.createImageData(cols, ROWS);
	const data = image.data;
	for (let i = 3; i < data.length; i += 4) data[i] = 255;

	const stream = speech(sentences, random);
	let queue: Column[] = [];
	const pending: { word?: string; sentenceEnd?: boolean; at: number }[] = [];
	let emitted = 0;
	const shown: string[] = [];
	// The finished sentence stays up through the pause, until the next one starts.
	let clearNext = false;

	const pushColumn = () => {
		while (queue.length === 0) {
			const seg = stream.next().value as Segment;
			queue = seg.columns.slice();
			pending.push({
				word: seg.word,
				sentenceEnd: seg.sentenceEnd,
				at: emitted + seg.columns.length,
			});
		}
		const col = queue.shift() as Column;
		const rowBytes = cols * 4;
		for (let r = 0; r < ROWS; r++) {
			const y = ROWS - 1 - r;
			const start = y * rowBytes;
			data.copyWithin(start, start + 4, start + rowBytes);
			const e = energy(col, rowHz[r], random);
			const v = Math.max(0, Math.min(1, (Math.log10(e) + 2.3) / 2.3));
			const idx = Math.round(v * 255) * 3;
			const o = start + rowBytes - 4;
			data[o] = LUT[idx];
			data[o + 1] = LUT[idx + 1];
			data[o + 2] = LUT[idx + 2];
		}
		emitted++;
		// A word appears once its last column has been drawn.
		let changed = false;
		while (pending.length && pending[0].at <= emitted) {
			const p = pending.shift();
			if (p?.word) {
				if (clearNext) {
					shown.length = 0;
					clearNext = false;
				}
				shown.push(p.word);
				changed = true;
			}
			if (p?.sentenceEnd) clearNext = true;
		}
		return changed;
	};

	const renderWords = () => {
		wordsEl.replaceChildren(
			...shown.map((w, i) => {
				const span = document.createElement("span");
				span.textContent = `${w} `;
				if (i === shown.length - 1) span.className = "new";
				return span;
			})
		);
	};

	// Fill the canvas so the first frame already shows speech.
	for (let i = 0; i < cols; i++) pushColumn();
	ctx.putImageData(image, 0, 0);
	renderWords();
	canvas.dataset.ready = "true";
	if (reduce) {
		// A still frame with the whole first sentence.
		wordsEl.textContent = sentences[0] ?? "";
		return;
	}

	let visible = true;
	new IntersectionObserver(([entry]) => {
		visible = entry.isIntersecting;
	}).observe(canvas);

	let last = performance.now();
	let carry = 0;
	const frame = (now: number) => {
		const dt = Math.min(0.1, (now - last) / 1000);
		last = now;
		if (visible && !document.hidden) {
			carry += dt * COLS_PER_SECOND;
			let changed = false;
			while (carry >= 1) {
				changed = pushColumn() || changed;
				carry -= 1;
			}
			ctx.putImageData(image, 0, 0);
			if (changed) renderWords();
		}
		requestAnimationFrame(frame);
	};
	requestAnimationFrame(frame);
}
