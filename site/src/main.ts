import './style.css';

const reduceMotionQuery = window.matchMedia('(prefers-reduced-motion: reduce)');
const copyStatus = document.getElementById('copy-status');

for (const button of document.querySelectorAll<HTMLButtonElement>('[data-copy]')) {
  const sourceId = button.dataset.copy ?? '';
  const source = document.getElementById(sourceId);
  const label = button.querySelector('.copy-label');
  const defaultLabel = label?.textContent ?? 'Copy command';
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
      button.classList.add('is-copied');
      announcement = 'Command copied to clipboard.';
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
      label.textContent = defaultLabel;
      button.classList.remove('is-copied');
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

const sessionEl = document.getElementById('panel-tui');
const controlButton = document.querySelector<HTMLButtonElement>('#session-control');
const replayLabel = controlButton?.querySelector<HTMLElement>('.replay-label') ?? null;

let activeTabKey = 'tui';
let stopPlayback: (() => void) | null = null;
let syncControlVisibility: (() => void) | null = null;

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

    controlButton.hidden = reduceMotionQuery.matches || activeTabKey !== 'tui';
    if (replayLabel) {
      replayLabel.textContent = isPlaying ? 'Stop' : 'Replay';
    } else {
      controlButton.textContent = isPlaying ? 'Stop' : 'Replay';
    }
  };

  syncControlVisibility = () => {
    setControlState(playing);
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

  stopPlayback = showAllStatic;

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
    if (reduceMotionQuery.matches || activeTabKey !== 'tui') {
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
        if (entry?.isIntersecting && !hasTriggered && activeTabKey === 'tui') {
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

const tabs = Array.from(document.querySelectorAll<HTMLButtonElement>('[role="tab"][data-tab]'));
const panels = Array.from(document.querySelectorAll<HTMLElement>('[role="tabpanel"][data-panel]'));

const activateTab = (tabKey: string, focusButton: boolean): void => {
  activeTabKey = tabKey;

  if (tabKey !== 'tui' && stopPlayback) {
    stopPlayback();
  }

  for (const tab of tabs) {
    const selected = tab.dataset.tab === tabKey;
    tab.setAttribute('aria-selected', selected ? 'true' : 'false');
    tab.tabIndex = selected ? 0 : -1;
    if (selected && focusButton) {
      tab.focus();
    }
  }

  for (const panel of panels) {
    panel.hidden = panel.dataset.panel !== tabKey;
  }

  if (syncControlVisibility) {
    syncControlVisibility();
  }
};

for (let i = 0; i < tabs.length; i += 1) {
  const tab = tabs[i];
  if (!tab) {
    continue;
  }

  tab.addEventListener('click', () => {
    const key = tab.dataset.tab;
    if (key) {
      activateTab(key, false);
    }
  });

  tab.addEventListener('keydown', (event) => {
    let nextIndex = -1;
    if (event.key === 'ArrowRight') {
      nextIndex = (i + 1) % tabs.length;
    } else if (event.key === 'ArrowLeft') {
      nextIndex = (i - 1 + tabs.length) % tabs.length;
    } else if (event.key === 'Home') {
      nextIndex = 0;
    } else if (event.key === 'End') {
      nextIndex = tabs.length - 1;
    }

    if (nextIndex >= 0) {
      event.preventDefault();
      const targetKey = tabs[nextIndex]?.dataset.tab;
      if (targetKey) {
        activateTab(targetKey, true);
      }
    }
  });
}
