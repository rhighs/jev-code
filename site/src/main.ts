import './style.css';
import { imageRenderer, mountShader } from './shader';
import { session, type StepKind } from './session';
import decisionField from './shaders/decision-field.glsl?raw';
import footerFlow from './shaders/footer-flow.glsl?raw';
import ditherFade from './shaders/dither-fade.glsl?raw';

const base = import.meta.env.BASE_URL;
const reduceMotionQuery = window.matchMedia('(prefers-reduced-motion: reduce)');
const narrow = window.matchMedia('(max-width: 760px)').matches;

const heroCanvas = document.querySelector<HTMLCanvasElement>('canvas[data-shader="hero"]');
if (heroCanvas) {
  mountShader(heroCanvas, decisionField, {
    uniforms: narrow
      ? { u_bg: '#140A12', u_ink: '#E23FB0', u_pixel: 3, u_scale: 1.6, u_fx: 0.22, u_fy: 0.86, u_spread: 0.3, u_seed: 3 }
      : { u_bg: '#140A12', u_ink: '#E23FB0', u_pixel: 4, u_scale: 2.2, u_fx: 0.8, u_fy: 0.72, u_spread: 0.44, u_seed: 3 },
    pixelUniforms: ['u_pixel'],
    animate: false,
  });
}

const footerCanvas = document.querySelector<HTMLCanvasElement>('canvas[data-shader="footer"]');
if (footerCanvas) {
  mountShader(footerCanvas, footerFlow, {
    uniforms: {
      u_bg: '#140A12',
      u_ink: '#371030',
      u_pixel: 5,
      u_scale: 2.2,
      u_speed: 0.06,
      u_intensity: 1.25,
    },
    pixelUniforms: ['u_pixel'],
    animate: false,
  });
}

const wordmark = document.querySelector<HTMLElement>('.wordmark');
if (wordmark) {
  const render = imageRenderer(ditherFade, {
    uniforms: { u_ink: '#E23FB0', u_pixel: narrow ? 3 : 6, u_start: -0.05, u_end: 0.8, u_grain: 0.2 },
    pixelUniforms: ['u_pixel'],
  });
  let painted = 0;

  const paint = (): void => {
    const { width, height } = wordmark.getBoundingClientRect();
    const rounded = Math.round(width);
    if (rounded === painted || width === 0) {
      return;
    }

    painted = rounded;
    const image = render(width, height);
    if (!image) {
      return;
    }

    wordmark.style.setProperty('--wordmark-bg', `url("${image}")`);
    wordmark.classList.add('is-dithered');
  };

  void document.fonts.ready.then(paint);

  let resizeTimer = 0;
  window.addEventListener('resize', () => {
    window.clearTimeout(resizeTimer);
    resizeTimer = window.setTimeout(paint, 150);
  });
}

for (const item of document.querySelectorAll<HTMLLIElement>('#languages-list [data-lang]')) {
  const file = item.dataset.lang;
  const logo = item.querySelector<HTMLElement>('.languages-logo');
  if (file && logo) {
    logo.style.setProperty('--logo', `url("${base}logos/${file}.svg")`);
  }
}

const copyStatus = document.getElementById('copy-status');

for (const button of document.querySelectorAll<HTMLButtonElement>('[data-copy]')) {
  const sourceId = button.dataset.copy ?? '';
  const source = document.getElementById(sourceId);
  const label = button.querySelector('.install-label');
  let resetTimer = 0;

  button.addEventListener('click', async () => {
    if (!source || !label) {
      return;
    }

    window.clearTimeout(resetTimer);
    let announcement = '';

    try {
      await navigator.clipboard.writeText(source.textContent?.trim() ?? '');
      label.textContent = 'Copied';
      announcement = 'Install command copied to clipboard.';
    } catch {
      label.textContent = 'Press Ctrl+C';
      announcement = 'Clipboard unavailable. Press Ctrl+C to copy.';
    }

    if (copyStatus) {
      copyStatus.textContent = '';
      window.requestAnimationFrame(() => {
        copyStatus.textContent = announcement;
      });
    }

    resetTimer = window.setTimeout(() => {
      label.textContent = 'Copy';
    }, 1600);
  });
}

const delayByKind: Record<StepKind, number> = {
  prompt: 0,
  meta: 180,
  decision: 85,
  card: 190,
  output: 120,
  summary: 120,
};

const sessionEl = document.getElementById('session');
const controlButton = document.querySelector<HTMLButtonElement>('#session-control');

if (sessionEl) {
  const codeEl = sessionEl.querySelector('code') ?? document.createElement('code');
  const fragment = document.createDocumentFragment();

  const rows = session.map((entry) => {
    const line = document.createElement('span');
    line.className = 'line';

    for (const [text, cls] of entry.segments) {
      const span = document.createElement('span');
      if (cls) {
        span.className = cls;
      }

      span.textContent = text;
      line.append(span);
    }

    fragment.append(line);
    return { kind: entry.kind, el: line };
  });

  const cursorLine = document.createElement('span');
  cursorLine.className = 'line';
  const cursor = document.createElement('span');
  cursor.className = 'cursor';
  cursor.setAttribute('aria-hidden', 'true');
  cursorLine.append(cursor);
  fragment.append(cursorLine);

  codeEl.replaceChildren(fragment);
  if (!codeEl.parentElement) {
    sessionEl.append(codeEl);
  }

  const promptRow = session.find((entry) => entry.kind === 'prompt');
  const promptLength = promptRow?.segments[0]?.[0].length ?? 72;
  sessionEl.style.setProperty('--prompt-steps', String(promptLength));

  let runId = 0;
  let stepTimer = 0;
  let playing = false;
  let hasTriggered = false;
  let observer: IntersectionObserver | null = null;

  const setControlState = (isPlaying: boolean): void => {
    if (!controlButton) {
      return;
    }

    controlButton.hidden = reduceMotionQuery.matches;
    controlButton.textContent = isPlaying ? 'Pause' : 'Replay';
  };

  const showAllStatic = (): void => {
    runId += 1;
    window.clearTimeout(stepTimer);
    playing = false;
    sessionEl.classList.remove('is-playing');

    for (const row of rows) {
      row.el.classList.remove('is-hidden', 'is-typing', 'is-in');
    }

    cursorLine.classList.remove('is-hidden', 'is-in');
    setControlState(false);
  };

  const waitStep = (ms: number, activeRun: number): Promise<boolean> =>
    new Promise((resolve) => {
      if (activeRun !== runId) {
        resolve(false);
        return;
      }

      stepTimer = window.setTimeout(() => {
        resolve(activeRun === runId);
      }, ms);
    });

  const playOnce = async (): Promise<void> => {
    if (reduceMotionQuery.matches) {
      showAllStatic();
      return;
    }

    runId += 1;
    const activeRun = runId;
    window.clearTimeout(stepTimer);
    playing = true;
    sessionEl.classList.add('is-playing');
    setControlState(true);

    for (const row of rows) {
      row.el.classList.remove('is-typing', 'is-in');
      row.el.classList.add('is-hidden');
    }

    cursorLine.classList.remove('is-in');
    cursorLine.classList.add('is-hidden');

    for (const row of rows) {
      if (activeRun !== runId) {
        return;
      }

      if (row.kind === 'prompt') {
        void row.el.offsetWidth;
        row.el.classList.remove('is-hidden');
        row.el.classList.add('is-typing');
        const keepGoing = await waitStep(1400, activeRun);
        if (!keepGoing) {
          return;
        }

        continue;
      }

      const keepGoing = await waitStep(delayByKind[row.kind], activeRun);
      if (!keepGoing) {
        return;
      }

      row.el.classList.remove('is-hidden');
      row.el.classList.add('is-in');
    }

    const keepGoing = await waitStep(140, activeRun);
    if (!keepGoing) {
      return;
    }

    cursorLine.classList.remove('is-hidden');
    cursorLine.classList.add('is-in');
    playing = false;
    sessionEl.classList.remove('is-playing');
    setControlState(false);
  };

  setControlState(false);

  if (controlButton) {
    controlButton.addEventListener('click', () => {
      hasTriggered = true;
      if (observer) {
        observer.disconnect();
        observer = null;
      }

      if (playing) {
        showAllStatic();
      } else {
        void playOnce();
      }
    });
  }

  if (!reduceMotionQuery.matches) {
    observer = new IntersectionObserver(
      ([entry]) => {
        if (entry?.isIntersecting && !hasTriggered) {
          hasTriggered = true;
          if (observer) {
            observer.disconnect();
            observer = null;
          }

          if (!reduceMotionQuery.matches) {
            void playOnce();
          }
        }
      },
      { threshold: 0.2 },
    );
    observer.observe(sessionEl);
  }

  reduceMotionQuery.addEventListener('change', (event) => {
    if (event.matches) {
      if (observer) {
        observer.disconnect();
        observer = null;
      }

      showAllStatic();
    } else {
      setControlState(playing);
    }
  });
}
