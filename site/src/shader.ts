const VERT = `
attribute vec2 aPos;
void main() {
  gl_Position = vec4(aPos, 0.0, 1.0);
}
`;

const FRAG = `
precision highp float;

uniform vec2 uRes;
uniform float uTime;
uniform float uSeed;
uniform float uCell;
uniform int uMode;

const float TAU = 6.28318530718;

float hash1(float n) {
  return fract(sin(n * 127.1 + uSeed * 0.731) * 43758.5453123);
}

vec2 hash2(vec2 p) {
  p = vec2(dot(p, vec2(127.1, 311.7)), dot(p, vec2(269.5, 183.3))) + uSeed * 0.917;
  return fract(sin(p) * 43758.5453123);
}

float noise(vec2 p) {
  vec2 i = floor(p);
  vec2 f = fract(p);
  vec2 u = f * f * (3.0 - 2.0 * f);
  float a = hash2(i).x;
  float b = hash2(i + vec2(1.0, 0.0)).x;
  float c = hash2(i + vec2(0.0, 1.0)).x;
  float d = hash2(i + vec2(1.0, 1.0)).x;
  return mix(mix(a, b, u.x), mix(c, d, u.x), u.y);
}

float fbm(vec2 p) {
  float v = 0.0;
  float a = 0.5;
  mat2 m = mat2(1.6, 1.2, -1.2, 1.6);
  for (int i = 0; i < 4; i++) {
    v += a * noise(p);
    p = m * p;
    a *= 0.5;
  }
  return v / 0.9375;
}

float ridged(vec2 p) {
  float v = 0.0;
  float a = 0.5;
  mat2 m = mat2(1.65, 1.15, -1.15, 1.65);
  for (int i = 0; i < 4; i++) {
    float n = 1.0 - abs(noise(p) * 2.0 - 1.0);
    v += a * n * n;
    p = m * p;
    a *= 0.5;
  }
  return v / 0.9375;
}

vec2 drift(float r) {
  return r * vec2(cos(uTime), sin(uTime));
}

float bayer2(vec2 a) {
  a = floor(a);
  return fract(a.x * 0.5 + a.y * a.y * 0.75);
}

float bayer4(vec2 a) {
  return bayer2(0.5 * a) * 0.25 + bayer2(a);
}

float bayer8(vec2 a) {
  return bayer4(0.5 * a) * 0.25 + bayer2(a);
}

vec3 palette(float idx) {
  if (idx < 0.5) return vec3(0.0235, 0.0275, 0.0392);
  if (idx < 1.5) return vec3(0.0863, 0.0627, 0.1490);
  if (idx < 2.5) return vec3(0.2196, 0.1059, 0.3490);
  if (idx < 3.5) return vec3(0.4863, 0.2275, 0.9294);
  if (idx < 4.5) return vec3(0.7686, 0.1608, 0.5804);
  if (idx < 5.5) return vec3(0.8863, 0.2471, 0.6902);
  return vec3(0.9686, 0.6353, 0.8588);
}

float modeWave(vec2 uv, float ar) {
  vec2 q = vec2((uv.x - 0.5) * ar * 0.62, (uv.y - 0.5) * 2.5);
  float w1 = sin(q.x * 2.0 + uTime + fbm(vec2(q.x * 0.85, q.y * 0.55) + drift(0.3)) * 2.2);
  float w2 = sin(q.x * 3.6 - uTime * 2.0 + 1.4) * 0.32;
  float spine = q.y - (w1 * 0.24 + w2 * 0.11);
  float core = exp(-spine * spine * 12.5);
  float halo = exp(-spine * spine * 2.2) * 0.36;
  float contour = pow(0.5 + 0.5 * cos(spine * 16.0 + fbm(q * 1.3 + drift(0.22)) * 3.6), 4.0) * halo;
  float envY = smoothstep(0.0, 0.32, uv.y) * smoothstep(1.0, 0.68, uv.y);
  float envX = smoothstep(0.0, 0.08, uv.x) * smoothstep(1.0, 0.92, uv.x);
  return clamp((core * 0.64 + contour * 0.44 + halo * 0.24) * envY * envX, 0.0, 1.0);
}

float modeRidge(vec2 uv, float ar) {
  vec2 q = vec2((uv.x - 0.5) * ar * 0.6, (uv.y - 0.5) * 2.3);
  float r = ridged(vec2(q.x * 1.1 + cos(uTime) * 0.2, q.y * 0.8 + sin(uTime) * 0.2));
  float band = exp(-pow(q.y + (r - 0.52) * 0.68, 2.0) * 8.0);
  float strands = pow(r, 2.2) * exp(-q.y * q.y * 2.5);
  float envY = smoothstep(0.0, 0.32, uv.y) * smoothstep(1.0, 0.68, uv.y);
  float envX = smoothstep(0.0, 0.08, uv.x) * smoothstep(1.0, 0.92, uv.x);
  return clamp((band * 0.58 + strands * 0.46) * envY * envX, 0.0, 1.0);
}

float modeLattice(vec2 uv, float ar) {
  vec2 q = vec2((uv.x - 0.5) * ar * 0.78, (uv.y - 0.5) * 2.2);
  vec2 warp = vec2(fbm(q * 0.82 + drift(0.26)), fbm(q * 0.82 + vec2(4.2, 7.1) - drift(0.22)));
  vec2 g = q + (warp - 0.5) * 0.52;
  float d1 = abs(fract(g.x * 1.12 + g.y * 0.62) - 0.5) * 2.0;
  float d2 = abs(fract(g.x * 1.12 - g.y * 0.62) - 0.5) * 2.0;
  float grid = pow(1.0 - min(d1, d2), 4.2);
  float nodes = pow(1.0 - max(d1, d2), 3.2);
  float wave = 0.52 + 0.48 * sin(g.x * 2.2 - uTime);
  float envY = smoothstep(0.0, 0.34, uv.y) * smoothstep(1.0, 0.66, uv.y);
  float envX = smoothstep(0.0, 0.08, uv.x) * smoothstep(1.0, 0.92, uv.x);
  return clamp((grid * 0.56 + nodes * 0.42) * wave * envY * envX, 0.0, 1.0);
}

float modeFooter(vec2 uv, float ar, vec2 cell) {
  vec2 p = vec2((uv.x - 0.5) * ar, (uv.y - 0.5) * 2.0);
  vec2 center = vec2(0.0, -4.15);
  float radius = 3.78;
  vec2 d = (p - center) / radius;
  float dist = length(d);

  float v = 0.0;
  if (dist >= 1.0) {
    float rim = exp(-(dist - 1.0) * radius * 9.0);
    float corona = exp(-(dist - 1.0) * radius * 2.1) * 0.36;
    float mist = fbm(vec2(p.x * 0.8, p.y * 1.15) + drift(0.22)) * corona;
    v = rim * 0.92 + corona * 0.38 + mist * 0.54;
  } else {
    float z = sqrt(max(1.0 - dist * dist, 0.0));
    vec3 n = vec3(d, z);
    float tex = fbm(vec2(n.x * 4.0 + cos(uTime) * 0.16, n.y * 5.2 + sin(uTime) * 0.16));
    float strata = 0.5 + 0.5 * sin(n.y * 44.0 + tex * 6.0 - uTime);
    float rimGlow = pow(1.0 - z, 3.0);
    float crest = smoothstep(0.74, 1.0, dist);
    v = (0.14 + 0.56 * strata * crest) * (0.4 + 0.6 * rimGlow) + pow(crest, 4.2) * 0.5;
  }

  vec2 sc = floor(cell / 9.0);
  vec2 sh = hash2(sc + 19.0);
  vec2 localCell = mod(cell, 9.0);
  vec2 pick = floor(hash2(sc + 43.0) * 9.0);
  if (sh.x > 0.84 && dist > 1.06 && localCell.x == pick.x && localCell.y == pick.y) {
    float twinkle = 0.45 + 0.55 * sin(uTime * 2.0 + sh.y * TAU);
    v = max(v, twinkle * 0.56 * smoothstep(0.0, 0.3, uv.y));
  }

  float envTop = smoothstep(1.0, 0.66, uv.y);
  float envBot = smoothstep(0.0, 0.24, uv.y);
  float envX = smoothstep(0.0, 0.06, uv.x) * smoothstep(1.0, 0.94, uv.x);
  return clamp(v * envTop * envBot * envX, 0.0, 1.0);
}

void main() {
  vec2 frag = vec2(gl_FragCoord.x, uRes.y - gl_FragCoord.y);
  float cellPx = max(2.0, uCell);
  vec2 cell = floor(frag / cellPx);
  vec2 centre = (cell + 0.5) * cellPx;
  vec2 uv = vec2(centre.x / uRes.x, 1.0 - centre.y / uRes.y);
  float ar = uRes.x / max(uRes.y, 1.0);

  float v = 0.0;
  if (uMode == 0) {
    v = modeWave(uv, ar);
  } else if (uMode == 1) {
    v = modeRidge(uv, ar);
  } else if (uMode == 2) {
    v = modeLattice(uv, ar);
  } else {
    v = modeFooter(uv, ar, cell);
  }

  float levels = 7.0;
  float threshold = bayer8(cell) - 0.5;
  float idx = clamp(floor(v * (levels - 1.0) + threshold * 0.88 + 0.5), 0.0, levels - 1.0);
  if (v < 0.015) {
    idx = 0.0;
  }

  gl_FragColor = vec4(palette(idx), 1.0);
}
`;

type ShaderPreset = {
  mode: number;
  seed: number;
  speed: number;
  cellCssPx: number;
  phase: number;
};

const PRESETS: Record<string, ShaderPreset> = {
  wave: { mode: 0, seed: 11.4, speed: 0.34, cellCssPx: 3, phase: 0.9 },
  ridge: { mode: 1, seed: 27.8, speed: 0.28, cellCssPx: 3, phase: 2.1 },
  lattice: { mode: 2, seed: 43.2, speed: 0.3, cellCssPx: 3, phase: 1.5 },
  footer: { mode: 3, seed: 71.6, speed: 0.24, cellCssPx: 3, phase: 0.6 },
};

function compileShader(gl: WebGLRenderingContext, type: number, source: string): WebGLShader | null {
  const shader = gl.createShader(type);
  if (!shader) {
    return null;
  }
  gl.shaderSource(shader, source);
  gl.compileShader(shader);
  if (!gl.getShaderParameter(shader, gl.COMPILE_STATUS)) {
    gl.deleteShader(shader);
    return null;
  }
  return shader;
}

function mountCanvas(canvas: HTMLCanvasElement, preset: ShaderPreset, reducedMotion: MediaQueryList): void {
  const gl = canvas.getContext('webgl', {
    antialias: false,
    alpha: false,
    depth: false,
    stencil: false,
    preserveDrawingBuffer: false,
    powerPreference: 'low-power',
  });

  if (!gl) {
    canvas.dataset.fallback = 'true';
    return;
  }

  const vs = compileShader(gl, gl.VERTEX_SHADER, VERT);
  const fs = compileShader(gl, gl.FRAGMENT_SHADER, FRAG);
  if (!vs || !fs) {
    canvas.dataset.fallback = 'true';
    return;
  }

  const program = gl.createProgram();
  if (!program) {
    canvas.dataset.fallback = 'true';
    return;
  }

  gl.attachShader(program, vs);
  gl.attachShader(program, fs);
  gl.linkProgram(program);

  if (!gl.getProgramParameter(program, gl.LINK_STATUS)) {
    canvas.dataset.fallback = 'true';
    return;
  }

  gl.useProgram(program);

  const buffer = gl.createBuffer();
  gl.bindBuffer(gl.ARRAY_BUFFER, buffer);
  gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([-1, -1, 3, -1, -1, 3]), gl.STATIC_DRAW);

  const aPos = gl.getAttribLocation(program, 'aPos');
  gl.enableVertexAttribArray(aPos);
  gl.vertexAttribPointer(aPos, 2, gl.FLOAT, false, 0, 0);

  const uRes = gl.getUniformLocation(program, 'uRes');
  const uTime = gl.getUniformLocation(program, 'uTime');
  const uSeed = gl.getUniformLocation(program, 'uSeed');
  const uCell = gl.getUniformLocation(program, 'uCell');
  const uMode = gl.getUniformLocation(program, 'uMode');

  gl.uniform1f(uSeed, preset.seed);
  gl.uniform1i(uMode, preset.mode);

  let width = 0;
  let height = 0;
  let dpr = 1;
  let visible = false;
  let raf = 0;
  let lastNow = 0;
  let phase = preset.phase;
  let disposed = false;

  const draw = (): void => {
    if (disposed || width <= 0 || height <= 0) {
      return;
    }
    gl.viewport(0, 0, width, height);
    gl.uniform2f(uRes, width, height);
    gl.uniform1f(uTime, phase);
    gl.uniform1f(uCell, Math.max(2, Math.round(preset.cellCssPx * dpr)));
    gl.drawArrays(gl.TRIANGLES, 0, 3);
  };

  const stop = (): void => {
    if (raf) {
      window.cancelAnimationFrame(raf);
      raf = 0;
    }
    lastNow = 0;
  };

  const tick = (now: number): void => {
    raf = 0;
    if (disposed || !visible || document.hidden || reducedMotion.matches) {
      lastNow = 0;
      return;
    }
    const dt = lastNow ? Math.min(0.1, (now - lastNow) / 1000) : 1 / 60;
    lastNow = now;
    phase = (phase + dt * preset.speed) % (Math.PI * 2);
    draw();
    raf = window.requestAnimationFrame(tick);
  };

  const wake = (): void => {
    if (disposed) {
      return;
    }
    draw();
    if (!raf && visible && !document.hidden && !reducedMotion.matches) {
      raf = window.requestAnimationFrame(tick);
    }
  };

  const syncSize = (): void => {
    const rect = canvas.getBoundingClientRect();
    dpr = Math.min(window.devicePixelRatio || 1, 2);
    const nextW = Math.max(1, Math.round(rect.width * dpr));
    const nextH = Math.max(1, Math.round(rect.height * dpr));
    if (nextW !== width || nextH !== height) {
      width = canvas.width = nextW;
      height = canvas.height = nextH;
      draw();
    }
  };

  const resizeObserver = new ResizeObserver(syncSize);
  resizeObserver.observe(canvas);
  syncSize();

  const intersectionObserver = new IntersectionObserver(
    (entries) => {
      visible = entries[0]?.isIntersecting ?? false;
      if (visible) {
        wake();
      } else {
        stop();
      }
    },
    { rootMargin: '80px 0px' },
  );
  intersectionObserver.observe(canvas);

  const onVisibility = (): void => {
    if (document.hidden) {
      stop();
    } else if (visible) {
      wake();
    }
  };

  const onMotionChange = (): void => {
    if (reducedMotion.matches) {
      stop();
      draw();
    } else if (visible) {
      wake();
    }
  };

  document.addEventListener('visibilitychange', onVisibility);
  reducedMotion.addEventListener('change', onMotionChange);

  window.addEventListener(
    'pagehide',
    () => {
      disposed = true;
      stop();
      resizeObserver.disconnect();
      intersectionObserver.disconnect();
      document.removeEventListener('visibilitychange', onVisibility);
      reducedMotion.removeEventListener('change', onMotionChange);
      const loseContext = gl.getExtension('WEBGL_lose_context');
      if (loseContext) {
        loseContext.loseContext();
      }
    },
    { once: true },
  );
}

export function initShaders(reducedMotion: MediaQueryList): void {
  for (const canvas of document.querySelectorAll<HTMLCanvasElement>('canvas[data-shader]')) {
    const key = canvas.dataset.shader ?? 'wave';
    const preset = PRESETS[key] ?? PRESETS.wave;
    if (preset) {
      mountCanvas(canvas, preset, reducedMotion);
    }
  }
}
