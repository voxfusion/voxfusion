import { clock, effect, frame, frameLoop, init, surface } from "vgpu";
import type { Effect, FrameLoopHandle, Gpu, Surface } from "vgpu";
import heroBgShader from "../shaders/hero-bg.wgsl";

const BASE_BG = 10 / 255;

interface PointerState {
	targetX: number;
	targetY: number;
	x: number;
	y: number;
	targetStrength: number;
	strength: number;
	speed: number;
	clickX: number;
	clickY: number;
	clickAge: number;
	clickX2: number;
	clickY2: number;
	clickAge2: number;
}

function attachPointerTracking(host: HTMLElement, state: PointerState): () => void {
	const isCoarse = window.matchMedia("(pointer: coarse)").matches;

	const onMove = (event: PointerEvent) => {
		if (isCoarse) return;
		const rect = host.getBoundingClientRect();
		if (rect.width <= 0 || rect.height <= 0) return;
		state.targetX = Math.min(1, Math.max(0, (event.clientX - rect.left) / rect.width));
		state.targetY = Math.min(1, Math.max(0, (event.clientY - rect.top) / rect.height));
		state.targetStrength = 1;
	};

	const onLeave = () => {
		if (isCoarse) return;
		state.targetStrength = 0;
	};

	const onPointerDown = (event: PointerEvent) => {
		const target = event.target as HTMLElement | null;
		if (target?.closest("a, button")) return;
		const rect = host.getBoundingClientRect();
		if (rect.width <= 0 || rect.height <= 0) return;
		const nx = Math.min(1, Math.max(0, (event.clientX - rect.left) / rect.width));
		const ny = Math.min(1, Math.max(0, (event.clientY - rect.top) / rect.height));
		state.clickX2 = state.clickX;
		state.clickY2 = state.clickY;
		state.clickAge2 = state.clickAge;
		state.clickX = nx;
		state.clickY = ny;
		state.clickAge = 0;
		state.targetX = nx;
		state.targetY = ny;
		if (!isCoarse) state.targetStrength = 1;
	};

	host.addEventListener("pointermove", onMove, { passive: true });
	host.addEventListener("pointerleave", onLeave, { passive: true });
	host.addEventListener("pointerdown", onPointerDown, { passive: true });

	return () => {
		host.removeEventListener("pointermove", onMove);
		host.removeEventListener("pointerleave", onLeave);
		host.removeEventListener("pointerdown", onPointerDown);
	};
}

function stepPointer(state: PointerState, dt: number): void {
	const prevX = state.x;
	const prevY = state.y;
	const smoothPos = 1 - Math.exp(-dt * 6.5);
	const smoothStr = 1 - Math.exp(-dt * 3.5);
	state.x += (state.targetX - state.x) * smoothPos;
	state.y += (state.targetY - state.y) * smoothPos;
	state.strength += (state.targetStrength - state.strength) * smoothStr;

	const instantSpeed = dt > 0.0001 ? Math.hypot(state.x - prevX, state.y - prevY) / dt : 0;
	const clampedSpeed = Math.min(instantSpeed * 0.75, 2.5);
	const smoothSpeed = 1 - Math.exp(-dt * 8.0);
	state.speed += (clampedSpeed - state.speed) * smoothSpeed;

	state.clickAge = Math.min(state.clickAge + dt, 99);
	state.clickAge2 = Math.min(state.clickAge2 + dt, 99);
}

/**
 * Lightweight Canvas 2D Acoustic Matrix fallback for browsers without WebGPU.
 */
function mountCanvas2dFallback(canvas: HTMLCanvasElement, host: HTMLElement): () => void {
	const ctx = canvas.getContext("2d", { alpha: false });
	if (!ctx) return () => {};

	const reducedMotion = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
	let rafId = 0;
	let visible = true;
	let width = 0;
	let height = 0;
	let dpr = 1;
	let elapsed = 1.6;
	let lastTs = performance.now();

	const pointer: PointerState = {
		targetX: 0.5,
		targetY: 0.5,
		x: 0.5,
		y: 0.5,
		targetStrength: 0,
		strength: 0,
		speed: 0,
		clickX: 0.5,
		clickY: 0.5,
		clickAge: 99,
		clickX2: 0.5,
		clickY2: 0.5,
		clickAge2: 99,
	};

	const resize = () => {
		dpr = Math.min(window.devicePixelRatio || 1, 2);
		const rect = host.getBoundingClientRect();
		width = Math.max(1, Math.round(rect.width || canvas.clientWidth));
		height = Math.max(1, Math.round(rect.height || canvas.clientHeight));
		canvas.width = Math.round(width * dpr);
		canvas.height = Math.round(height * dpr);
	};

	const drawFrame = (t: number) => {
		ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
		ctx.fillStyle = "#0a0a0a";
		ctx.fillRect(0, 0, width, height);

		const pitchX = 22;
		const pitchY = 26;
		const halfW = width * 0.5;
		const halfH = height * 0.5;
		const span = Math.max(width, height);
		const maxR = span * 0.72;
		const band = span * 0.052;

		const u1 = (t + 2.6) / 9.2;
		const p1 = u1 - Math.floor(u1);
		const r1 = 24 + maxR * p1 ** 0.8;
		const o1x = width * 0.28;
		const o1y = height * 0.62;

		const u2 = (t + 0.6) / 11.4;
		const p2 = u2 - Math.floor(u2);
		const r2 = 24 + maxR * 0.94 * p2 ** 0.8;
		const o2x = width * 0.76;
		const o2y = height * 0.34;

		const clickActive = !reducedMotion && pointer.clickAge > 0 && pointer.clickAge < 2.6;
		const clickP = clickActive ? pointer.clickAge / 2.6 : 0;
		const clickR = 24 + span * 1.12 * clickP ** 0.8;
		const clickEnv = clickActive ? (1 - clickP) ** 1.12 * 1.15 : 0;
		const clkX = pointer.clickX * width;
		const clkY = pointer.clickY * height;

		const ptrX = pointer.x * width;
		const ptrY = pointer.y * height;
		const ptrRad = span * (0.14 + 0.03 * pointer.speed);

		for (let y = halfH % pitchY; y < height; y += pitchY) {
			for (let x = halfW % pitchX; x < width; x += pitchX) {
				const ovalX = (x / width - 0.5) / 0.32;
				const ovalY = (y / height - 0.49) / 0.25;
				const ovalDist = Math.hypot(ovalX, ovalY);
				const centerCalm = Math.max(0, Math.min(1, 1 - (ovalDist - 0.46) / 0.86));

				const d1 = Math.hypot(x - o1x, y - o1y) - r1;
				const d2 = Math.hypot(x - o2x, y - o2y) - r2;
				let wave =
					Math.exp(-(d1 * d1) / (band * band)) * 0.9 + Math.exp(-(d2 * d2) / (band * band)) * 0.8;

				if (clickActive) {
					const dc = Math.hypot(x - clkX, y - clkY) - clickR;
					wave += Math.exp(-(dc * dc) / (band * band)) * clickEnv;
				}
				if (!reducedMotion && pointer.strength > 0.01) {
					const dp = Math.hypot(x - ptrX, y - ptrY);
					wave += Math.exp(-(dp * dp) / (ptrRad * ptrRad)) * pointer.strength * 0.58;
				}

				wave = Math.min(1, wave * (1 - centerCalm * 0.46));
				const alpha = (0.28 + wave * 0.66) * (1 - centerCalm * 0.72);
				const barH = 1.8 + wave * 12;

				ctx.fillStyle =
					wave > 0.68
						? `rgba(164, 83, 53, ${alpha.toFixed(3)})`
						: `rgba(195, 190, 182, ${alpha.toFixed(3)})`;
				ctx.fillRect(x - 0.75, y - barH * 0.5, 1.5, barH);
				if (wave > 0.62) {
					ctx.fillRect(x - 4.4, y - 0.65, 8.8, 1.3);
				}
			}
		}
	};

	const unsubPointer = attachPointerTracking(host, pointer);
	resize();
	drawFrame(elapsed);
	canvas.dataset.renderer = "2d";
	canvas.dataset.ready = "true";

	const tick = (now: number) => {
		const dt = Math.min((now - lastTs) / 1000, 0.1);
		lastTs = now;
		if (visible && !document.hidden) {
			elapsed += dt;
			stepPointer(pointer, dt);
			drawFrame(elapsed);
		}
		rafId = requestAnimationFrame(tick);
	};

	const onResize = () => {
		resize();
		drawFrame(elapsed);
	};
	window.addEventListener("resize", onResize, { passive: true });
	const resizeObserver = new ResizeObserver(onResize);
	resizeObserver.observe(host);

	const observer = new IntersectionObserver(
		(entries) => {
			visible = entries.some((entry) => entry.isIntersecting);
		},
		{ threshold: 0.01 }
	);
	observer.observe(host);

	if (!reducedMotion) {
		rafId = requestAnimationFrame(tick);
	}

	return () => {
		cancelAnimationFrame(rafId);
		window.removeEventListener("resize", onResize);
		resizeObserver.disconnect();
		unsubPointer();
		observer.disconnect();
	};
}

async function mountVgpuHero(canvas: HTMLCanvasElement, host: HTMLElement): Promise<() => void> {
	if (!("gpu" in navigator) || !navigator.gpu) {
		return mountCanvas2dFallback(canvas, host);
	}

	let gpu: Gpu;
	let canvasSurface: Surface;
	try {
		gpu = await init({ powerPreference: "low-power" });
		canvasSurface = surface(gpu, canvas, {
			dpr: [1, 2],
			alphaMode: "opaque",
			clearColor: [BASE_BG, BASE_BG, BASE_BG, 1],
			label: "hero-surface",
		});
	} catch {
		return mountCanvas2dFallback(canvas, host);
	}

	const motionQuery = window.matchMedia("(prefers-reduced-motion: reduce)");
	let reducedMotion = motionQuery.matches;

	const pointer: PointerState = {
		targetX: 0.5,
		targetY: 0.5,
		x: 0.5,
		y: 0.5,
		targetStrength: 0,
		strength: 0,
		speed: 0,
		clickX: 0.5,
		clickY: 0.5,
		clickAge: 99,
		clickX2: 0.5,
		clickY2: 0.5,
		clickAge2: 99,
	};

	let width = canvasSurface.size[0];
	let height = canvasSurface.size[1];
	let dpr = canvasSurface.dpr;
	let disposed = false;
	let inViewport = true;
	let loop: FrameLoopHandle | null = null;
	let activeTime = 0;

	const gpuClock = clock(gpu);

	const getUniformParams = () => ({
		resolution: [width, height],
		pointer: [pointer.x, pointer.y],
		time: activeTime,
		dpr,
		pointerStrength: pointer.strength,
		reducedMotion: reducedMotion ? 1 : 0,
		clickPos: [pointer.clickX, pointer.clickY],
		clickAge: pointer.clickAge,
		pointerSpeed: pointer.speed,
		clickPos2: [pointer.clickX2, pointer.clickY2],
		clickAge2: pointer.clickAge2,
		intensity: 1,
	});

	let heroEffect: Effect;
	try {
		heroEffect = effect(gpu, heroBgShader, {
			label: "hero-acoustic-matrix",
			set: { params: getUniformParams() },
		});
		await heroEffect.compile(canvasSurface);
	} catch {
		canvasSurface.dispose();
		gpu.dispose();
		return mountCanvas2dFallback(canvas, host);
	}

	const renderOnce = () => {
		if (disposed) return;
		heroEffect.set({ params: getUniformParams() });
		frame(gpu, (currentFrame) => {
			currentFrame.pass(canvasSurface, heroEffect);
		});
	};

	const stopLoop = () => {
		if (loop) {
			loop.stop();
			loop = null;
		}
	};

	const startLoop = () => {
		if (disposed || reducedMotion || loop || !inViewport || document.hidden) return;
		let lastTickMs = performance.now();
		loop = frameLoop(gpu, (currentFrame) => {
			const nowMs = performance.now();
			const dt = Math.min(Math.max((nowMs - lastTickMs) / 1000, 0), 0.1);
			lastTickMs = nowMs;

			gpuClock.advance(dt);
			activeTime = gpuClock.time;
			stepPointer(pointer, dt);
			heroEffect.set({ params: getUniformParams() });
			currentFrame.pass(canvasSurface, heroEffect);
		});
	};

	const unsubResize = canvasSurface.onResize((event) => {
		width = event.width;
		height = event.height;
		dpr = event.dpr;
		if (reducedMotion || !loop) {
			queueMicrotask(renderOnce);
		}
	});

	const resizeObserver = new ResizeObserver(() => {
		if (disposed) return;
		const rect = host.getBoundingClientRect();
		const nextW = Math.max(1, Math.round((rect.width || canvas.clientWidth) * canvasSurface.dpr));
		const nextH = Math.max(1, Math.round((rect.height || canvas.clientHeight) * canvasSurface.dpr));
		if (nextW !== width || nextH !== height) {
			canvasSurface.resize([nextW, nextH]);
		}
	});
	resizeObserver.observe(host);

	const unsubPointer = attachPointerTracking(host, pointer);

	const onVisibilityChange = () => {
		if (document.hidden) {
			stopLoop();
		} else {
			startLoop();
		}
	};
	document.addEventListener("visibilitychange", onVisibilityChange);

	const onMotionChange = (event: MediaQueryListEvent) => {
		reducedMotion = event.matches;
		if (reducedMotion) {
			stopLoop();
			renderOnce();
		} else {
			startLoop();
		}
	};
	motionQuery.addEventListener("change", onMotionChange);

	const observer = new IntersectionObserver(
		(entries) => {
			inViewport = entries.some((entry) => entry.isIntersecting);
			if (inViewport) {
				startLoop();
			} else {
				stopLoop();
			}
		},
		{ threshold: 0.01 }
	);
	observer.observe(host);

	renderOnce();
	canvas.dataset.renderer = "webgpu";
	canvas.dataset.ready = "true";
	startLoop();

	let fallbackTeardown: (() => void) | null = null;
	gpu.lost.then(() => {
		if (disposed) return;
		stopLoop();
		disposed = true;
		fallbackTeardown = mountCanvas2dFallback(canvas, host);
	});

	return () => {
		disposed = true;
		stopLoop();
		observer.disconnect();
		resizeObserver.disconnect();
		unsubResize();
		unsubPointer();
		document.removeEventListener("visibilitychange", onVisibilityChange);
		motionQuery.removeEventListener("change", onMotionChange);
		fallbackTeardown?.();
		heroEffect.dispose();
		canvasSurface.dispose();
		gpu.dispose();
	};
}

function initHeroBackground(): void {
	const canvas = document.querySelector<HTMLCanvasElement>("[data-hero-bg]");
	if (!canvas) return;
	const host = canvas.closest<HTMLElement>(".hero") ?? canvas.parentElement;
	if (!host) return;

	let teardown: (() => void) | null = null;
	let mountToken = 0;
	let pendingMount: Promise<void> = Promise.resolve();

	const unmount = () => {
		mountToken += 1;
		teardown?.();
		teardown = null;
	};

	const mount = () => {
		unmount();
		const token = mountToken;
		pendingMount = pendingMount
			.then(async () => {
				if (token !== mountToken) return;
				const cleanup = await mountVgpuHero(canvas, host);
				if (token !== mountToken) {
					cleanup();
					return;
				}
				teardown = cleanup;
			})
			.catch(() => {});
	};

	mount();

	window.addEventListener("pagehide", unmount);
	window.addEventListener("pageshow", (event) => {
		if (event.persisted) {
			mount();
		}
	});
}

initHeroBackground();
