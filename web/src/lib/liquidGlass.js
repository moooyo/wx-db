/**
 * Clean-room optical physics & WebGL2 liquid-glass utilities.
 *
 * 1. `ensureLiquidGlassFilter()` computes a mathematical superellipse convex-lens
 *    Snell-refraction displacement map (R = dX, G = dY) on an offscreen canvas and
 *    mounts an inline SVG `<filter id="wx-liquid-glass">` with subtle RGB chromatic
 *    edge dispersion for real backdrop refraction in `.lens` elements.
 * 2. `mountLiquidWebGL(canvas)` runs a lightweight 60fps WebGL2 fragment shader for
 *    ambient monochrome liquid-glass caustics with a subtle jade Fresnel glint.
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

    // Convex squircle lens surface: flat-ish center for readable text,
    // strong refractive curvature near the rim (like Apple Liquid Glass).
    for (let y = 0; y < h; y++) {
      const ny = (y / (h - 1)) * 2 - 1; // -1..1
      for (let x = 0; x < w; x++) {
        const nx = (x / (w - 1)) * 2 - 1; // -1..1
        // Superellipse radius (p = 4 for rounded pill)
        const r = Math.pow(Math.pow(Math.abs(nx), 4) + Math.pow(Math.abs(ny), 4), 0.25);
        // Refraction slope concentrated on the outer bezel [0.55 .. 1.0]
        const edge = Math.max(0, Math.min(1, (r - 0.45) / 0.55));
        const bend = Math.sin(edge * Math.PI * 0.5) * edge;

        const dx = -nx * bend;
        const dy = -ny * bend;

        const idx = (y * w + x) * 4;
        data[idx] = Math.round(128 + dx * 120);     // R = horizontal displacement
        data[idx + 1] = Math.round(128 + dy * 120); // G = vertical displacement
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
          <feDisplacementMap in="SourceGraphic" in2="dispMap" scale="11" xChannelSelector="R" yChannelSelector="G" result="refracted" />
          <feColorMatrix in="refracted" type="matrix"
            values="1 0 0 0 0  0 0 0 0 0  0 0 0 0 0  0 0 0 1 0" result="rChan" />
          <feOffset in="rChan" dx="0.6" dy="0" result="rShift" />
          <feColorMatrix in="refracted" type="matrix"
            values="0 0 0 0 0  0 1 0 0 0  0 0 0 0 0  0 0 0 1 0" result="gChan" />
          <feColorMatrix in="refracted" type="matrix"
            values="0 0 0 0 0  0 0 0 0 0  0 0 1 0 0  0 0 0 1 0" result="bChan" />
          <feOffset in="bChan" dx="-0.6" dy="0" result="bShift" />
          <feBlend in="rShift" in2="gChan" mode="screen" result="rg" />
          <feBlend in="rg" in2="bShift" mode="screen" result="chromatic" />
          <feGaussianBlur in="chromatic" stdDeviation="0.35" />
        </filter>
      </defs>
    `;
    document.body.appendChild(svg);
  } catch {
    // Graceful CSS backdrop-filter fallback when canvas/SVG filter is unavailable
  }
}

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
  vec2 uv = gl_FragCoord.xy / u_res.xy;
  vec2 p = (gl_FragCoord.xy - 0.5 * u_res.xy) / min(u_res.x, u_res.y);
  vec2 mp = (u_mouse - 0.5) * 0.45;

  float t = u_time * 0.18;
  vec2 q = vec2(fbm(p * 1.9 + vec2(t, -t * 0.6)), fbm(p * 1.9 + vec2(-t * 0.7, t * 0.9) + 3.1));
  vec2 r = vec2(fbm(p * 2.4 + 2.2 * q + mp + vec2(1.7, 9.2) + t * 0.4),
                fbm(p * 2.4 + 2.2 * q - mp + vec2(8.3, 2.8) - t * 0.3));
  float f = fbm(p * 2.1 + 1.8 * r);

  // Specular caustic ridges
  float ridge = pow(1.0 - abs(f * 2.0 - 1.0), 3.4);
  float cursorGlow = exp(-length(p - mp * 1.6) * 2.4);

  vec3 base = vec3(0.055, 0.055, 0.051);        // --night #0E0E0D
  vec3 silver = vec3(0.18, 0.18, 0.172);        // liquid ink sheen
  vec3 jade = vec3(0.039, 0.490, 0.310);        // --jade #0A7D4F

  vec3 col = base;
  col += silver * ridge * 0.42;
  col += jade * (ridge * 0.22 + cursorGlow * 0.14);

  // Subtle vignette
  float vig = smoothstep(1.35, 0.2, length(p));
  col *= (0.72 + 0.28 * vig);

  outColor = vec4(col, 1.0);
}`;

/**
 * Mounts a 60fps WebGL2 liquid-glass caustics shader onto `canvas`.
 * Returns a cleanup function.
 */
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
