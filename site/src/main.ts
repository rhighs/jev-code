import './style.css';
import { initShaders } from './shader';

const reducedMotion = window.matchMedia('(prefers-reduced-motion: reduce)');
initShaders(reducedMotion);

const copyStatus = document.getElementById('copy-status');

for (const button of document.querySelectorAll<HTMLButtonElement>('[data-copy]')) {
  const sourceId = button.dataset.copy ?? '';
  const source = document.getElementById(sourceId);
  const label = button.querySelector<HTMLElement>('.copy-label');
  const defaultLabel = label?.textContent ?? 'Copy';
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
      label.textContent = 'Ctrl+C';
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

const mobileNav = document.getElementById('mobile-nav');
const menuButton = document.querySelector<HTMLButtonElement>('.menu-btn');
const closeButton = document.querySelector<HTMLButtonElement>('.mobile-nav-close');

if (mobileNav) {
  let restoreFocusToTrigger = false;

  if (closeButton) {
    closeButton.addEventListener('click', () => {
      restoreFocusToTrigger = true;
    });
  }

  mobileNav.addEventListener('toggle', (event) => {
    const isOpen = (event as ToggleEvent).newState === 'open';
    if (menuButton) {
      menuButton.setAttribute('aria-expanded', isOpen ? 'true' : 'false');
    }

    if (!isOpen && restoreFocusToTrigger) {
      restoreFocusToTrigger = false;
      menuButton?.focus();
    }
  });

  for (const link of mobileNav.querySelectorAll<HTMLAnchorElement>('a[href^="#"]')) {
    link.addEventListener('click', () => {
      restoreFocusToTrigger = false;
      if (mobileNav.matches(':popover-open')) {
        mobileNav.hidePopover();
      }
    });
  }
}

for (const link of document.querySelectorAll<HTMLAnchorElement>('a[href^="#"]')) {
  link.addEventListener('click', (event) => {
    const hash = link.getAttribute('href');
    if (!hash || hash === '#') {
      return;
    }
    const target = document.querySelector<HTMLElement>(hash);
    if (!target) {
      return;
    }
    const isPointer = (event as PointerEvent).detail > 0;
    if (isPointer && !reducedMotion.matches) {
      event.preventDefault();
      if (target.dataset.reveal === 'hidden') {
        target.dataset.reveal = 'shown';
      }
      target.scrollIntoView({ behavior: 'smooth', block: 'start' });
      window.history.pushState(null, '', hash);
    }
  });
}

const revealTargets = Array.from(document.querySelectorAll<HTMLElement>('[data-reveal]'));

if (revealTargets.length > 0 && !reducedMotion.matches && 'IntersectionObserver' in window) {
  const viewportHeight = window.innerHeight;
  const pending: HTMLElement[] = [];

  for (const el of revealTargets) {
    const rect = el.getBoundingClientRect();
    if (rect.top < viewportHeight * 0.92) {
      el.dataset.reveal = 'shown';
    } else {
      el.dataset.reveal = 'hidden';
      pending.push(el);
    }
  }

  if (pending.length > 0) {
    const observer = new IntersectionObserver(
      (entries) => {
        for (const entry of entries) {
          if (entry.isIntersecting) {
            const target = entry.target as HTMLElement;
            target.dataset.reveal = 'shown';
            observer.unobserve(target);
          }
        }
      },
      { threshold: 0.06, rootMargin: '0px 0px -24px 0px' },
    );

    for (const el of pending) {
      observer.observe(el);
    }

    reducedMotion.addEventListener('change', (event) => {
      if (event.matches) {
        observer.disconnect();
        for (const el of revealTargets) {
          el.dataset.reveal = 'shown';
        }
      }
    });
  }
} else {
  for (const el of revealTargets) {
    el.dataset.reveal = 'shown';
  }
}
