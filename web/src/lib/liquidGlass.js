/**
 * Clean-room optical physics & WebGL2 liquid-glass shaders.
 *
 * 1. `ensureLiquidGlassFilter()` computes a mathematical superellipse convex-lens
 *    Snell-refraction displacement map (R = dX, G = dY) on an offscreen canvas and
 *    mounts an inline SVG `<filter id="wx-liquid-glass">` for real DOM backdrop bending.
 * 2. `createCapsuleWebGLRenderer(canvas)` renders a 60fps WebGL2 Liquid Glass capsule
 *    with calibrated three-channel RGB chromatic dispersion (1.12 / 1.00 / 0.88),
 *    convex SDF bezel normals, and pointer-tracked Fresnel caustics. Draws strictly on
 *    demand (0% idle GPU usage).
 * 3. `mountLiquidWebGL(canvas)` runs a 60fps WebGL2 ambient liquid-glass caustics shader
 *    for the night Login stage.
 */

let filterMounted = false;

export function prefersReducedMotion() {
  return (
    typeof window !== 'undefined' &&
    window.matchMedia &&
    window.matchMedia('(prefers-reduced-motion: reduce)').matches
  );
}

/**
 * Generate a 128x64 convex pill heightfield displacement map and mount
 * SVG filter `#wx-liquid-glass` once into `document.body`.
 */
export function ensureLiquidGlassFilter() {
  if (filterMounted || typeof document === 'undefined') return;
  filterMounted = true;

  try {
    const w = 128;
    const h = 64;
    const canvas = document.createElement('canvas');
    canvas.width = w;
    canvas.height = h;
    const ctx = canvas.getContext('2d');
    if (!ctx) return;

    const img = ctx.createImageData(w, h);
    const data = img.data;

    for (let y = 0; y < h; y++) {
      const ny = (y / (h - 1)) * 2 - 1;
      for (let x = 0; x < w; x++) {
        const nx = (x / (w - 1)) * 2 - 1;
        const r = Math.pow(Math.pow(Math.abs(nx), 4) + Math.pow(Math.abs(ny), 4), 0.25);
        const edge = Math.max(0, Math.min(1, (r - 0.42) / 0.58));
        const bend = Math.sin(edge * Math.PI * 0.5) * edge;

        const dx = -nx * bend;
        const dy = -ny * bend;

        const idx = (y * w + x) * 4;
        data[idx] = Math.round(128 + dx * 124);
        data[idx + 1] = Math.round(128 + dy * 124);
        data[idx + 2] = 128;
        data[idx + 3] = 255;
      }
    }
    ctx.putImageData(img, 0, 0);
    const mapUrl = canvas.toDataURL('image/png');

    const ns = 'http://www.w3.org/2000/svg';
    const svg = document.createElementNS(ns, 'svg');
    svg.setAttribute('aria-hidden', 'true');
    svg.setAttribute('width', '0');
    svg.setAttribute('height', '0');
    svg.style.position = 'fixed';
    svg.style.pointerEvents = 'none';
    svg.style.opacity = '0';

    svg.innerHTML = `
      <defs>
        <filter id="wx-liquid-glass" x="-10%" y="-10%" width="120%" height="120%" color-interpolation-filters="sRGB">
          <feImage href="${mapUrl}" preserveAspectRatio="none" result="dispMap" />
          <feDisplacementMap in="SourceGraphic" in2="dispMap" scale="13" xChannelSelector="R" yChannelSelector="G" result="refracted" />
          <feColorMatrix in="refracted" type="matrix"
            values="1 0 0 0 0  0 0 0 0 0  0 0 0 0 0  0 0 0 1 0" result="rChan" />
          <feOffset in="rChan" dx="0.8" dy="0" result="rShift" />
          <feColorMatrix in="refracted" type="matrix"
            values="0 0 0 0 0  0 1 0 0 0  0 0 0 0 0  0 0 0 1 0" result="gChan" />
          <feColorMatrix in="refracted" type="matrix"
            values="0 0 0 0 0  0 0 0 0 0  0 0 1 0 0  0 0 0 1 0" result="bChan" />
          <feOffset in="bChan" dx="-0.8" dy="0" result="bShift" />
          <feBlend in="rShift" in2="gChan" mode="screen" result="rg" />
          <feBlend in="rg" in2="bShift" mode="screen" result="chromatic" />
          <feGaussianBlur in="chromatic" stdDeviation="0.28" />
        </filter>
      </defs>
    `;
    document.body.appendChild(svg);
  } catch {
    // Graceful fallback
  }
}

// ============================================================================
// WebGL2 Liquid Glass Capsule Overlay (3-channel RGB dispersion 1.12/1.00/0.88)
// ============================================================================

const CAPSULE_VERT = `#version 300 es
in vec2 a_pos;
void main() {
  gl_Position = vec4(a_pos, 0.0, 1.0);
}`;

const CAPSULE_FRAG = `#version 300 es
precision highp float;
out vec4 outColor;

uniform vec2 u_res;        // canvas size in CSS px
uniform vec4 u_pill;       // center_x, center_y, half_w, half_h in CSS px (y from top)
uniform float u_radius;    // corner radius in CSS px
uniform vec2 u_mouse;      // pointer in CSS px relative to track (y from top)
uniform float u_vel;       // normalized velocity [-1..1] for motion prism flare
uniform float u_swell;     // press swell factor [0..1]

float sdRoundBox(vec2 p, vec2 b, float r) {
  vec2 q = abs(p) - b + vec2(r);
  return min(max(q.x, q.y), 0.0) + length(max(q, 0.0)) - r;
}

// Calibrated 3-channel optical Fresnel + specular environment sample at refracted normal
float envSample(vec2 n, vec2 lightDir, float ior) {
  vec2 rn = n * ior;
  float dome = pow(max(0.0, 1.0 - length(rn - lightDir * 0.55)), 2.6);
  float topRim = smoothstep(0.1, 0.95, -rn.y) * 0.85;
  float bottomBounce = smoothstep(0.25, 0.95, rn.y) * 0.35;
  return dome * 0.85 + topRim + bottomBounce;
}

void main() {
  // Convert gl_FragCoord (y-up) to CSS px (y-down)
  vec2 px = vec2(gl_FragCoord.x, u_res.y - gl_FragCoord.y);
  vec2 p = px - u_pill.xy;
  vec2 b = u_pill.zw;
  float r = min(u_radius, min(b.x, b.y));

  float d = sdRoundBox(p, b, r);
  float mask = 1.0 - smoothstep(-0.75, 0.75, d);
  if (mask <= 0.001) {
    outColor = vec4(0.0);
    return;
  }

  // Distance inward from bezel edge [0 at rim .. 1 inside]
  float bevelW = max(5.0, min(b.x, b.y) * 0.58);
  float edgeT = clamp(1.0 + d / bevelW, 0.0, 1.0); // 1.0 at outer edge, 0.0 deep interior

  // Outward unit normal via finite difference of SDF
  vec2 eps = vec2(0.75, 0.0);
  vec2 grad = vec2(
    sdRoundBox(p + eps.xy, b, r) - sdRoundBox(p - eps.xy, b, r),
    sdRoundBox(p + eps.yx, b, r) - sdRoundBox(p - eps.yx, b, r)
  );
  vec2 norm = normalize(grad + vec2(1e-5)) * pow(edgeT, 1.35);

  // Pointer-relative studio light direction
  vec2 mDir = normalize((u_mouse - u_pill.xy) / max(b, vec2(1.0)) + vec2(0.0, -0.65));

  // Calibrated three-channel chromatic dispersion (1.12 / 1.00 / 0.88)
  float dispBoost = 1.0 + abs(u_vel) * 0.85 + u_swell * 0.55;
  float iorR = mix(1.0, 1.12, edgeT * dispBoost);
  float iorG = 1.00;
  float iorB = mix(1.0, 0.88, edgeT * dispBoost);

  float chR = envSample(norm, mDir, iorR);
  float chG = envSample(norm, mDir, iorG);
  float chB = envSample(norm, mDir, iorB);

  // Crisp Fresnel rim caustic band
  float rimBand = smoothstep(0.62, 0.98, edgeT);
  float fresnel = pow(edgeT, 2.2);

  // Spectral dispersion tint concentrated strictly along the curved bezel rim
  vec3 prism = vec3(chR, chG, chB);
  vec3 dispersionEdge = vec3(
    max(0.0, chR - chG) * 1.45,
    0.04 * rimBand,
    max(0.0, chB - chG) * 1.65
  ) * (0.42 + 0.55 * abs(u_vel) + 0.35 * u_swell);

  // Subtle luminous top-arc specular highlight + crisp edge dispersion (strictly bright on white glass)
  float topArc = smoothstep(0.0, -b.y, p.y) * smoothstep(0.28, 0.96, edgeT);
  float rimSheen = rimBand * (0.28 + 0.42 * topArc + 0.25 * fresnel * prism.g);
  vec3 glassCol = vec3(1.0)
                + dispersionEdge * 0.65
                + vec3(0.0, 0.48, 1.0) * (0.03 * u_swell * rimBand);
  glassCol = clamp(glassCol, vec3(0.92), vec3(1.0));

  // Keep resting pill optically crisp (subtle bezel rim only); intensify refraction while gliding/pressing
  float motionBoost = 0.24 * abs(u_vel) + 0.18 * u_swell;
  float restingRim = rimBand * (0.12 + 0.14 * topArc + 0.12 * fresnel * prism.g);
  float alpha = mask * clamp(restingRim + rimSheen * motionBoost + 0.06 * topArc * (0.4 + u_swell), 0.0, 0.34);
  outColor = vec4(glassCol, alpha);
}`;

/**
 * Create an on-demand WebGL2 chromatic-dispersion capsule renderer bound to `canvas`.
 * Returns `{ render(params), destroy() }` or `null` if WebGL2 is unavailable.
 */
export function createCapsuleWebGLRenderer(canvas) {
  if (!canvas || typeof window === 'undefined') return null;
  const gl = canvas.getContext('webgl2', {
    antialias: true,
    alpha: true,
    premultipliedAlpha: false,
    powerPreference: 'low-power',
  });
  if (!gl) return null;

  const compile = (type, src) => {
    const s = gl.createShader(type);
    gl.shaderSource(s, src);
    gl.compileShader(s);
    if (!gl.getShaderParameter(s, gl.COMPILE_STATUS)) {
      gl.deleteShader(s);
      return null;
    }
    return s;
  };

  const vs = compile(gl.VERTEX_SHADER, CAPSULE_VERT);
  const fs = compile(gl.FRAGMENT_SHADER, CAPSULE_FRAG);
  if (!vs || !fs) return null;

  const prog = gl.createProgram();
  gl.attachShader(prog, vs);
  gl.attachShader(prog, fs);
  gl.linkProgram(prog);
  if (!gl.getProgramParameter(prog, gl.LINK_STATUS)) return null;

  const buf = gl.createBuffer();
  gl.bindBuffer(gl.ARRAY_BUFFER, buf);
  gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([-1, -1, 1, -1, -1, 1, 1, 1]), gl.STATIC_DRAW);
  const loc = gl.getAttribLocation(prog, 'a_pos');
  gl.enableVertexAttribArray(loc);
  gl.vertexAttribPointer(loc, 2, gl.FLOAT, false, 0, 0);

  const uRes = gl.getUniformLocation(prog, 'u_res');
  const uPill = gl.getUniformLocation(prog, 'u_pill');
  const uRadius = gl.getUniformLocation(prog, 'u_radius');
  const uMouse = gl.getUniformLocation(prog, 'u_mouse');
  const uVel = gl.getUniformLocation(prog, 'u_vel');
  const uSwell = gl.getUniformLocation(prog, 'u_swell');

  gl.enable(gl.BLEND);
  gl.blendFunc(gl.SRC_ALPHA, gl.ONE_MINUS_SRC_ALPHA);

  return {
    render({ width, height, cx, cy, hw, hh, radius, mx, my, vel, swell }) {
      const dpr = Math.min(window.devicePixelRatio || 1, 2);
      const pw = Math.max(1, Math.round(width * dpr));
      const ph = Math.max(1, Math.round(height * dpr));
      if (canvas.width !== pw || canvas.height !== ph) {
        canvas.width = pw;
        canvas.height = ph;
      }
      gl.viewport(0, 0, pw, ph);
      gl.clearColor(0, 0, 0, 0);
      gl.clear(gl.COLOR_BUFFER_BIT);
      gl.useProgram(prog);
      gl.uniform2f(uRes, pw, ph);
      gl.uniform4f(uPill, cx * dpr, cy * dpr, hw * dpr, hh * dpr);
      gl.uniform1f(uRadius, radius * dpr);
      gl.uniform2f(uMouse, mx * dpr, my * dpr);
      gl.uniform1f(uVel, vel);
      gl.uniform1f(uSwell, swell);
      gl.drawArrays(gl.TRIANGLE_STRIP, 0, 4);
    },
    destroy() {
      gl.deleteBuffer(buf);
      gl.deleteProgram(prog);
      gl.deleteShader(vs);
      gl.deleteShader(fs);
    },
  };
}

// ============================================================================
// WebGL2 Ambient Liquid-Ink Caustics (Login Page)
// ============================================================================

const VERT_SRC = `#version 300 es
in vec2 a_pos;
out vec2 v_uv;
void main() {
  v_uv = a_pos * 0.5 + 0.5;
  gl_Position = vec4(a_pos, 0.0, 1.0);
}`;

const FRAG_SRC = `#version 300 es
precision highp float;
in vec2 v_uv;
out vec4 outColor;
uniform vec2 u_res;
uniform float u_time;
uniform vec2 u_mouse;

float hash(vec2 p) {
  return fract(sin(dot(p, vec2(127.1, 311.7))) * 43758.5453123);
}

float noise(vec2 p) {
  vec2 i = floor(p);
  vec2 f = fract(p);
  vec2 u = f * f * (3.0 - 2.0 * f);
  return mix(
    mix(hash(i + vec2(0.0, 0.0)), hash(i + vec2(1.0, 0.0)), u.x),
    mix(hash(i + vec2(0.0, 1.0)), hash(i + vec2(1.0, 1.0)), u.x),
    u.y
  );
}

float fbm(vec2 p) {
  float v = 0.0;
  float a = 0.5;
  mat2 m = mat2(0.80, -0.60, 0.60, 0.80);
  for (int i = 0; i < 4; i++) {
    v += a * noise(p);
    p = m * p * 2.02;
    a *= 0.5;
  }
  return v;
}

void main() {
  vec2 p = (gl_FragCoord.xy - 0.5 * u_res.xy) / min(u_res.x, u_res.y);
  vec2 mp = (u_mouse - 0.5) * 0.45;

  float t = u_time * 0.18;
  vec2 q = vec2(fbm(p * 1.9 + vec2(t, -t * 0.6)), fbm(p * 1.9 + vec2(-t * 0.7, t * 0.9) + 3.1));
  vec2 r = vec2(fbm(p * 2.4 + 2.2 * q + mp + vec2(1.7, 9.2) + t * 0.4),
                fbm(p * 2.4 + 2.2 * q - mp + vec2(8.3, 2.8) - t * 0.3));
  float f = fbm(p * 2.1 + 1.8 * r);

  float ridge = pow(1.0 - abs(f * 2.0 - 1.0), 3.4);
  float cursorGlow = exp(-length(p - mp * 1.6) * 2.4);

  vec3 base = vec3(0.055, 0.055, 0.051);
  vec3 silver = vec3(0.18, 0.18, 0.172);
  vec3 jade = vec3(0.039, 0.490, 0.310);

  vec3 col = base;
  col += silver * ridge * 0.42;
  col += jade * (ridge * 0.22 + cursorGlow * 0.14);

  float vig = smoothstep(1.35, 0.2, length(p));
  col *= (0.72 + 0.28 * vig);

  outColor = vec4(col, 1.0);
}`;

export function mountLiquidWebGL(canvas) {
  if (!canvas || typeof window === 'undefined') return () => {};
  const gl = canvas.getContext('webgl2', { antialias: false, alpha: false, powerPreference: 'low-power' });
  if (!gl) return () => {};

  const compile = (type, src) => {
    const s = gl.createShader(type);
    gl.shaderSource(s, src);
    gl.compileShader(s);
    if (!gl.getShaderParameter(s, gl.COMPILE_STATUS)) {
      gl.deleteShader(s);
      return null;
    }
    return s;
  };

  const vs = compile(gl.VERTEX_SHADER, VERT_SRC);
  const fs = compile(gl.FRAGMENT_SHADER, FRAG_SRC);
  if (!vs || !fs) return () => {};

  const prog = gl.createProgram();
  gl.attachShader(prog, vs);
  gl.attachShader(prog, fs);
  gl.linkProgram(prog);
  if (!gl.getProgramParameter(prog, gl.LINK_STATUS)) return () => {};

  const buf = gl.createBuffer();
  gl.bindBuffer(gl.ARRAY_BUFFER, buf);
  gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([-1, -1, 1, -1, -1, 1, 1, 1]), gl.STATIC_DRAW);
  const loc = gl.getAttribLocation(prog, 'a_pos');
  gl.enableVertexAttribArray(loc);
  gl.vertexAttribPointer(loc, 2, gl.FLOAT, false, 0, 0);

  const uRes = gl.getUniformLocation(prog, 'u_res');
  const uTime = gl.getUniformLocation(prog, 'u_time');
  const uMouse = gl.getUniformLocation(prog, 'u_mouse');

  let mx = 0.5;
  let my = 0.5;
  let smx = 0.5;
  let smy = 0.5;

  const onMove = (e) => {
    mx = e.clientX / Math.max(1, window.innerWidth);
    my = 1.0 - e.clientY / Math.max(1, window.innerHeight);
  };
  window.addEventListener('pointermove', onMove, { passive: true });

  const resize = () => {
    const dpr = Math.min(window.devicePixelRatio || 1, 1.5);
    const w = Math.max(1, Math.floor(canvas.clientWidth * dpr));
    const h = Math.max(1, Math.floor(canvas.clientHeight * dpr));
    if (canvas.width !== w || canvas.height !== h) {
      canvas.width = w;
      canvas.height = h;
    }
    gl.viewport(0, 0, w, h);
  };
  resize();
  window.addEventListener('resize', resize);

  const reduced = prefersReducedMotion();
  const start = performance.now();
  let rafId = 0;

  const draw = (now) => {
    smx += (mx - smx) * 0.06;
    smy += (my - smy) * 0.06;
    gl.useProgram(prog);
    gl.uniform2f(uRes, canvas.width, canvas.height);
    gl.uniform1f(uTime, reduced ? 2.4 : (now - start) / 1000);
    gl.uniform2f(uMouse, smx, smy);
    gl.drawArrays(gl.TRIANGLE_STRIP, 0, 4);
    if (!reduced) {
      rafId = requestAnimationFrame(draw);
    }
  };
  rafId = requestAnimationFrame(draw);

  return () => {
    cancelAnimationFrame(rafId);
    window.removeEventListener('pointermove', onMove);
    window.removeEventListener('resize', resize);
    gl.deleteBuffer(buf);
    gl.deleteProgram(prog);
    gl.deleteShader(vs);
    gl.deleteShader(fs);
  };
}
