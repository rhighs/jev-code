import './style.css';

const reduceMotionQuery = window.matchMedia('(prefers-reduced-motion: reduce)');
const copyStatus = document.getElementById('copy-status');

for (const button of document.querySelectorAll<HTMLButtonElement>('[data-copy]')) {
  const sourceId = button.dataset.copy ?? '';
  const source = document.getElementById(sourceId);
  const label = button.querySelector('.copy-label');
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

type StepKind = 'prompt' | 'meta' | 'tool' | 'output' | 'permission' | 'done';

const delayByKind: Record<StepKind, number> = {
  prompt: 420,
  meta: 240,
  tool: 280,
  output: 200,
  permission: 520,
  done: 260,
};

const isStepKind = (value: string | undefined): value is StepKind =>
  value !== undefined && Object.hasOwn(delayByKind, value);

const sessionEl = document.getElementById('session');
const controlButton = document.querySelector<HTMLButtonElement>('#session-control');

if (sessionEl) {
  const steps = Array.from(sessionEl.querySelectorAll<HTMLElement>('.tui-step')).map((el) => ({
    kind: isStepKind(el.dataset.kind) ? el.dataset.kind : ('done' as StepKind),
    el,
  }));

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
    controlButton.textContent = isPlaying ? 'Stop' : 'Replay';
  };

  const showAllStatic = (): void => {
    runId += 1;
    window.clearTimeout(stepTimer);
    playing = false;

    for (const step of steps) {
      step.el.classList.remove('is-hidden', 'is-in');
    }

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
    setControlState(true);

    for (const step of steps) {
      step.el.classList.remove('is-in');
      step.el.classList.add('is-hidden');
    }

    for (const step of steps) {
      if (activeRun !== runId) {
        return;
      }

      const keepGoing = await waitStep(delayByKind[step.kind], activeRun);
      if (!keepGoing) {
        return;
      }

      step.el.classList.remove('is-hidden');
      step.el.classList.add('is-in');
    }

    playing = false;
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
      { threshold: 0.25 },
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
