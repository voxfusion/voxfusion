struct Params {
	resolution: vec2f,
	pointer: vec2f,
	time: f32,
	dpr: f32,
	pointerStrength: f32,
	reducedMotion: f32,
	clickPos: vec2f,
	clickAge: f32,
	pointerSpeed: f32,
	clickPos2: vec2f,
	clickAge2: f32,
	intensity: f32,
}
@group(0) @binding(0) var<uniform> params: Params;

// Acoustic Matrix: monospace sound-to-text grid on #0a0a0a.
// Quiet dark-slate dots rest in calm negative space until ambient acoustic
// rings, click-to-ping shockwaves, or the hover listening zone sweep across
// each cell—crisp SDF strokes morph from · -> ╷ -> │ -> ┼ -> │ -> ╷ -> · with
// restrained muted terracotta strictly on peak wavefront crosshairs.

const GROUND: vec3f = vec3f(10.0 / 255.0);
const INK_GRAPHITE: vec3f = vec3f(45.0 / 255.0, 45.0 / 255.0, 50.0 / 255.0);      // #2d2d32 (HSL S=0.05)
const INK_SILVER_ASH: vec3f = vec3f(125.0 / 255.0, 123.0 / 255.0, 120.0 / 255.0); // #7d7b78 (HSL S=0.02)
const INK_BONE_IVORY: vec3f = vec3f(207.0 / 255.0, 200.0 / 255.0, 190.0 / 255.0); // #cfc8be (HSL S=0.15)
const INK_TERRACOTTA: vec3f = vec3f(164.0 / 255.0, 83.0 / 255.0, 53.0 / 255.0);   // #a45335 (HSL S=0.51)

// Monospace cell pitch in CSS pixels (~22 x 26 CSS px).
const CELL_PITCH: vec2f = vec2f(22.0, 26.0);

fn hash12(p: vec2f) -> f32 {
	var p3 = fract(vec3f(p.xyx) * 0.1031);
	p3 = p3 + dot(p3, p3.yzx + 33.33);
	return fract((p3.x + p3.y) * p3.z);
}

// Exact analytical rounded-box SDF (reduces to a circle when radius == halfSize).
fn sdRoundBox(p: vec2f, halfSize: vec2f, radius: f32) -> f32 {
	let r = min(radius, min(halfSize.x, halfSize.y));
	let q = abs(p) - (halfSize - vec2f(r));
	return length(max(q, vec2f(0.0))) + min(max(q.x, q.y), 0.0) - r;
}

// Curated asymmetric acoustic origins for the two staggered ambient rings.
// Cycle 0 is pinned so t = 0 and reduced-motion (t = 1.6) frame the hero cleanly.
fn ambientOrigin(cycleIdx: i32, secondRing: bool) -> vec2f {
	let slot = ((cycleIdx % 3) + 3) % 3;
	if (!secondRing) {
		if (slot == 0) {
			return vec2f(0.28, 0.62);
		}
		if (slot == 1) {
			return vec2f(0.74, 0.58);
		}
		return vec2f(0.34, 0.28);
	}
	if (slot == 0) {
		return vec2f(0.76, 0.34);
	}
	if (slot == 1) {
		return vec2f(0.24, 0.32);
	}
	return vec2f(0.68, 0.72);
}

// Evaluates an expanding acoustic wavefront plus a trailing harmonic echo.
// Returns vec2f(energy, sharpCrest).
fn evalWaveRing(
	cellP: vec2f,
	originUv: vec2f,
	progress: f32,
	aspect: f32,
	maxRadius: f32,
	baseWidth: f32,
	envelope: f32,
	echoGain: f32,
) -> vec2f {
	let originP = (originUv - 0.5) * vec2f(aspect, 1.0);
	let dist = length(cellP - originP);

	let frontRadius = 0.028 + maxRadius * pow(progress, 0.80);
	let bandWidth = baseWidth * (0.74 + 0.62 * progress);
	let delta = dist - frontRadius;

	// Crisp leading edge with a slightly softer trailing wake.
	let sideScale = select(1.16, 0.78, delta > 0.0);
	let normDelta = delta / max(bandWidth * sideScale, 0.001);
	let primary = exp(-normDelta * normDelta);
	let sharpCrest = exp(-normDelta * normDelta * 2.55);

	// Trailing harmonic echo gliding behind the primary wavefront.
	let echoAppear = smoothstep(0.07, 0.22, progress);
	let echoRadius = max(frontRadius * 0.75 - 0.022, 0.0);
	let echoDelta = dist - echoRadius;
	let echoWidth = bandWidth * 0.82;
	let echoPrimary = echoGain * echoAppear * exp(-(echoDelta * echoDelta) / max(echoWidth * echoWidth, 0.0001));

	// Subtle faint second harmonic on stronger click pings.
	let echo2Radius = max(frontRadius * 0.54 - 0.030, 0.0);
	let echo2Delta = dist - echo2Radius;
	let echo2Width = bandWidth * 0.72;
	let echoSecondary = (echoGain * 0.24) * smoothstep(0.18, 0.40, progress)
		* exp(-(echo2Delta * echo2Delta) / max(echo2Width * echo2Width, 0.0001));

	let energy = (primary + echoPrimary + echoSecondary) * envelope;
	let crest = sharpCrest * envelope;
	return vec2f(energy, crest);
}

// Slow, staggered ambient ring; phase offset guarantees mid-flight presence at t = 0 & t = 1.6.
fn evalAmbientRing(
	cellP: vec2f,
	t: f32,
	period: f32,
	phaseOffset: f32,
	secondRing: bool,
	aspect: f32,
	ringSpan: f32,
	gain: f32,
) -> vec2f {
	let u = (t + phaseOffset) / period;
	let progress = fract(u);
	let cycleIdx = i32(floor(u));
	let originUv = ambientOrigin(cycleIdx, secondRing);

	let attack = smoothstep(0.0, 0.08, progress);
	let decay = 1.0 - smoothstep(0.46, 0.98, progress);
	let envelope = attack * decay * gain;
	if (envelope <= 0.001) {
		return vec2f(0.0, 0.0);
	}

	return evalWaveRing(cellP, originUv, progress, aspect, ringSpan, 0.048, envelope, 0.30);
}

// Click-to-ping expanding sound ring (~2.6s travel across the full grid).
fn evalClickRing(
	cellP: vec2f,
	clickUv: vec2f,
	age: f32,
	aspect: f32,
	clickSpan: f32,
	isReduced: bool,
) -> vec2f {
	if (isReduced || age <= 0.0 || age > 2.65) {
		return vec2f(0.0, 0.0);
	}
	let progress = clamp(age / 2.6, 0.0, 1.0);
	let attack = smoothstep(0.0, 0.035, age);
	let decay = pow(max(1.0 - progress, 0.0), 1.12);
	let envelope = attack * decay * 1.18;

	return evalWaveRing(cellP, clickUv, progress, aspect, clickSpan, 0.052, envelope, 0.42);
}

@fragment
fn fs_main(@location(0) uv: vec2f, @builtin(position) fragPos: vec4f) -> @location(0) vec4f {
	let res = max(params.resolution, vec2f(1.0, 1.0));
	let dpr = max(params.dpr, 1.0);
	let cssRes = res / dpr;
	let cssPos = fragPos.xy / dpr;
	let aspect = res.x / res.y;

	let isReduced = params.reducedMotion > 0.5;
	let t = select(params.time, 1.6, isReduced);
	let ps = select(clamp(params.pointerStrength, 0.0, 1.0), 0.0, isReduced);
	let pSpeed = select(clamp(params.pointerSpeed, 0.0, 2.5), 0.0, isReduced);
	let inten = clamp(params.intensity, 0.0, 2.0);

	// Centered monospace character matrix in CSS pixel space.
	let gridPos = (cssPos - cssRes * 0.5) / CELL_PITCH;
	let cellId = floor(gridPos);
	let cellLocal = (fract(gridPos) - 0.5) * CELL_PITCH;

	// Discrete cell center drives waves so every glyph renders razor-sharp without warping.
	let cellCenterCss = (cellId + 0.5) * CELL_PITCH + cssRes * 0.5;
	let cellUv = cellCenterCss / cssRes;
	let cellP = (cellUv - 0.5) * vec2f(aspect, 1.0);
	let ptrP = (params.pointer - 0.5) * vec2f(aspect, 1.0);

	// Subtle magnetic listening zone around the pointer: nearby marks perk up attentively.
	let ptrVec = cellP - ptrP;
	let ptrDist = length(ptrVec);
	let listenRad = 0.165 + 0.042 * pSpeed;
	let ptrZone = exp(-(ptrDist * ptrDist) / (listenRad * listenRad)) * ps;
	let ptrDir = ptrVec / max(ptrDist, 0.015);
	// Micro magnetic lean (<= 1.45 CSS px) keeps grid crisp while feeling responsive.
	let ptrPull = ptrDir * ptrZone * (1.0 - ptrZone * 0.45) * 1.45;
	let glyphLocal = cellLocal + ptrPull;

	// Two staggered ambient acoustic rings (Ring 1 mid-flight at t = 0 and t = 1.6).
	let ringSpan = max(aspect * 0.72, 0.95);
	let amb1 = evalAmbientRing(cellP, t, 9.2, 2.6, false, aspect, ringSpan, 0.94);
	let amb2 = evalAmbientRing(cellP, t, 11.4, 0.6, true, aspect, ringSpan * 0.94, 0.84);

	// Up to two overlapping click-to-ping sound rings sweeping the entire grid.
	let clickSpan = max(aspect, 1.0) * 1.12;
	let clk1 = evalClickRing(cellP, params.clickPos, params.clickAge, aspect, clickSpan, isReduced);
	let clk2 = evalClickRing(cellP, params.clickPos2, params.clickAge2, aspect, clickSpan, isReduced);

	// Clean breathing halo centered over both headline ("Offline dictation / for Mac.") and CTA row.
	let ovalCoord = (cellUv - vec2f(0.50, 0.49)) / vec2f(0.32, 0.25);
	let ovalDist = length(ovalCoord);
	let centerCalm = 1.0 - smoothstep(0.46, 1.32, ovalDist);

	// Combine acoustic wave excitation and soften morph height directly under the hero text.
	let ambEnergy = amb1.x + amb2.x;
	let clkEnergy = clk1.x + clk2.x;
	let hoverEnergy = ptrZone * (0.58 + 0.18 * pSpeed);
	let clickPresent = clamp(clkEnergy * inten, 0.0, 1.0);
	let centerMorphAtten = 1.0 - centerCalm * mix(0.46, 0.28, clickPresent);
	let waveEnergy = clamp((ambEnergy + clkEnergy + hoverEnergy) * inten * centerMorphAtten, 0.0, 1.0);

	let ambCrest = max(amb1.y, amb2.y);
	let clkCrest = clamp(clk1.y + clk2.y, 0.0, 1.2);
	let crestPeak = clamp(max(ambCrest, clkCrest) * inten * centerMorphAtten, 0.0, 1.0);

	// Subtle per-cell spoken cadence variance active only when a wave excites the cell.
	let cellSeed = hash12(cellId + vec2f(13.7, 29.1));
	let cadenceMod = 0.88 + 0.22 * (0.5 + 0.5 * sin(cellSeed * 6.283185 + cellId.x * 0.55 - t * 0.45));

	// Signature Sound -> Text Morph: · -> ╷ -> │ -> ┼ -> │ -> ╷ -> ·
	let tickStage = smoothstep(0.06, 0.38, waveEnergy);
	let barStage = smoothstep(0.32, 0.76, waveEnergy);

	// Vertical stem elongates from a tiny dot (·) into a half-tick (╷) and full cursor bar (│).
	let stemHalfW = mix(0.92, 0.68, tickStage) + 0.10 * crestPeak;
	let targetHalfH = (mix(0.92, 3.65, tickStage) + 4.85 * barStage) * mix(1.0, cadenceMod, barStage);
	let stemHalfH = clamp(targetHalfH, 0.92, 9.10);
	// During the half-tick phase (╷), shift slightly downward before centering into │.
	let stemOffsetY = 1.35 * tickStage * (1.0 - barStage);
	// Round dot at rest tightens into razor-crisp monospace stroke corners when active.
	let stemRadius = mix(0.92, 0.16, smoothstep(0.05, 0.34, waveEnergy));

	let dStem = sdRoundBox(
		glyphLocal - vec2f(0.0, stemOffsetY),
		vec2f(stemHalfW, stemHalfH),
		stemRadius,
	);

	// Horizontal crosshair arm extends strictly on peak wavefront crests (┼).
	let crossDrive = crestPeak * (0.52 + 0.48 * waveEnergy);
	let crossAmt = smoothstep(0.44, 0.86, crossDrive);
	let crossHalfW = crossAmt * 5.20;
	let crossHalfH = mix(0.60, 0.72, crossAmt);
	let dCross = sdRoundBox(glyphLocal, vec2f(crossHalfW, crossHalfH), 0.16);
	let dGlyph = select(dStem, min(dStem, dCross), crossHalfW > 0.30);

	// Sub-pixel crisp anti-aliasing in CSS pixel units.
	let aa = clamp(0.62 / dpr, 0.26, 0.70);
	let glyphCov = 1.0 - smoothstep(-aa, aa, dGlyph);

	// Tactile monochrome ink ramp: graphite -> silver-ash -> bone-ivory,
	// with restrained muted terracotta (#a45335) ONLY on peak wavefront crosshairs (+).
	var ink = mix(INK_GRAPHITE, INK_SILVER_ASH, smoothstep(0.08, 0.48, waveEnergy));
	ink = mix(ink, INK_BONE_IVORY, smoothstep(0.46, 0.88, waveEnergy + crestPeak * 0.22));

	let terraMix = smoothstep(0.30, 0.90, crossAmt) * smoothstep(0.56, 0.94, crestPeak);
	let terraGain = mix(0.82, 1.0, smoothstep(0.15, 0.75, clickPresent));
	ink = mix(ink, INK_TERRACOTTA, terraMix * terraGain);

	// Soft ink dimming inside the headline/CTA calm oval so typography always leads.
	let textDim = mix(1.0, mix(0.22, 0.40, clickPresent), centerCalm);

	// Calm resting dot opacity + gentle perimeter framing stretched cleanly edge to edge.
	let restAlpha = mix(0.78, 1.0, smoothstep(0.04, 0.45, waveEnergy));
	let edgeDist = length((cellUv - vec2f(0.50, 0.50)) * vec2f(0.95, 0.95));
	let edgeVig = mix(0.78, 1.0, 1.0 - smoothstep(0.82, 1.45, edgeDist));
	let presence = glyphCov * restAlpha * textDim * edgeVig;

	var col = mix(GROUND, ink, presence);

	// Hairline bottom-edge feather so the matrix stretches all the way to the bottom pixel.
	let bottomFade = smoothstep(0.992, 1.0, uv.y);
	col = mix(col, GROUND, bottomFade);

	// Minimal dither restricted to active glyph pixels so #0a0a0a ground stays exact.
	let dither = (hash12(fragPos.xy) - 0.5) / 255.0;
	col = clamp(col + vec3f(dither) * glyphCov * (1.0 - bottomFade), vec3f(0.0), vec3f(1.0));

	return vec4f(col, 1.0);
}
