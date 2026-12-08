type UniformValue = number | string;

type Rgb = readonly [number, number, number];

type CachedUniform =
  | { kind: 'rgb'; location: WebGLUniformLocation; value: Rgb }
  | { kind: 'float'; location: WebGLUniformLocation; value: number; scaled: boolean };

export interface ShaderOptions {
  uniforms: Record<string, UniformValue>;
  pixelUniforms?: string[];
  animate?: boolean;
}

const VERTEX = `
attribute vec2 a_pos;
void main() { gl_Position = vec4(a_pos, 0.0, 1.0); }
`;

function hexToRgb(hex: string): Rgb {
  const raw = hex.startsWith('#') ? hex.slice(1) : hex;
  const r = Number.parseInt(raw.slice(0, 2), 16) / 255;
  const g = Number.parseInt(raw.slice(2, 4), 16) / 255;
  const b = Number.parseInt(raw.slice(4, 6), 16) / 255;
  return [r, g, b];
}

function compile(gl: WebGLRenderingContext, type: number, src: string): WebGLShader {
  const shader = gl.createShader(type);
  if (!shader) {
    throw new Error('Unable to create shader');
  }

  gl.shaderSource(shader, src);
  gl.compileShader(shader);
  if (!gl.getShaderParameter(shader, gl.COMPILE_STATUS)) {
    throw new Error(gl.getShaderInfoLog(shader) ?? 'Shader compile failed');
  }

  return shader;
}

function setup(
  canvas: HTMLCanvasElement,
  fragment: string,
  options: ShaderOptions,
  preserveDrawingBuffer: boolean,
): ((cssWidth: number, cssHeight: number) => void) | null {
  const gl = canvas.getContext('webgl', {
    premultipliedAlpha: true,
    preserveDrawingBuffer,
    antialias: false,
  });
  if (!gl) {
    return null;
  }

  const program = gl.createProgram();
  if (!program) {
    return null;
  }

  gl.attachShader(program, compile(gl, gl.VERTEX_SHADER, VERTEX));
  gl.attachShader(program, compile(gl, gl.FRAGMENT_SHADER, fragment));
  gl.linkProgram(program);
  if (!gl.getProgramParameter(program, gl.LINK_STATUS)) {
    throw new Error(gl.getProgramInfoLog(program) ?? 'Shader program link failed');
  }

  gl.useProgram(program);

  const buffer = gl.createBuffer();
  gl.bindBuffer(gl.ARRAY_BUFFER, buffer);
  gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([-1, -1, 1, -1, -1, 1, -1, 1, 1, -1, 1, 1]), gl.STATIC_DRAW);

  const posLocation = gl.getAttribLocation(program, 'a_pos');
  gl.enableVertexAttribArray(posLocation);
  gl.vertexAttribPointer(posLocation, 2, gl.FLOAT, false, 0, 0);

  const scaled = new Set(options.pixelUniforms ?? []);
  const resolution = gl.getUniformLocation(program, 'u_resolution');
  const time = gl.getUniformLocation(program, 'u_time');
  const cachedUniforms: CachedUniform[] = [];

  for (const [name, value] of Object.entries(options.uniforms)) {
    const location = gl.getUniformLocation(program, name);
    if (!location) {
      continue;
    }

    if (typeof value === 'string') {
      cachedUniforms.push({ kind: 'rgb', location, value: hexToRgb(value) });
    } else {
      cachedUniforms.push({ kind: 'float', location, value, scaled: scaled.has(name) });
    }
  }

  const start = performance.now();

  return (cssWidth: number, cssHeight: number): void => {
    const dpr = Math.min(window.devicePixelRatio || 1, 2);
    const width = Math.max(1, Math.round(cssWidth * dpr));
    const height = Math.max(1, Math.round(cssHeight * dpr));

    if (canvas.width !== width || canvas.height !== height) {
      canvas.width = width;
      canvas.height = height;
    }

    gl.viewport(0, 0, width, height);
    if (resolution) {
      gl.uniform2f(resolution, width, height);
    }

    if (time) {
      gl.uniform1f(time, (performance.now() - start) / 1000);
    }

    for (const uniform of cachedUniforms) {
      if (uniform.kind === 'rgb') {
        gl.uniform3f(uniform.location, uniform.value[0], uniform.value[1], uniform.value[2]);
      } else {
        gl.uniform1f(uniform.location, uniform.scaled ? uniform.value * dpr : uniform.value);
      }
    }

    gl.drawArrays(gl.TRIANGLES, 0, 6);
  };
}

export function mountShader(canvas: HTMLCanvasElement, fragment: string, options: ShaderOptions): void {
  const render = setup(canvas, fragment, options, false);
  if (!render) {
    return;
  }

  const draw = (): void => {
    render(canvas.clientWidth, canvas.clientHeight);
  };

  const reduceMotion = window.matchMedia('(prefers-reduced-motion: reduce)');
  let frame = 0;
  let visible = true;

  const loop = (): void => {
    draw();
    if (options.animate && visible && !reduceMotion.matches) {
      frame = requestAnimationFrame(loop);
    }
  };

  if (options.animate) {
    new IntersectionObserver(([entry]) => {
      visible = entry?.isIntersecting ?? false;
      cancelAnimationFrame(frame);
      if (visible) {
        loop();
      }
    }).observe(canvas);

    reduceMotion.addEventListener('change', () => {
      cancelAnimationFrame(frame);
      if (visible && !reduceMotion.matches) {
        loop();
      }
    });
  }

  new ResizeObserver(() => {
    draw();
  }).observe(canvas);

  loop();
}

export function imageRenderer(
  fragment: string,
  options: ShaderOptions,
): (width: number, height: number) => string | null {
  const canvas = document.createElement('canvas');
  const render = setup(canvas, fragment, options, true);

  return (width: number, height: number): string | null => {
    if (!render) {
      return null;
    }

    render(width, height);
    return canvas.toDataURL();
  };
}
