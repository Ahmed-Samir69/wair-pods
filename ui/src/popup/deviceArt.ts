import { createCaseArt } from './caseArt';
import type { Offer } from '../protocol';

export type DeviceArt = {
  el: Element;
  setActive: (active: boolean) => void;
  dispose: () => void;
};

const ANIMATIONS = new Set([
  'airpods-1', 'airpods-2', 'airpods-3', 'airpods-4', 'airpods-4-anc',
  'airpods-pro', 'airpods-pro-2', 'airpods-pro-3', 'airpods-max',
]);

/** Owns one local player. No Bluetooth state, remote requests or per-frame JavaScript processing. */
export const createDeviceArt = (model: Offer['art'], animation?: string | null): DeviceArt => {
  const fallback = createCaseArt(model);
  if (!animation || !ANIMATIONS.has(animation)) {
    return { el: fallback, setActive: () => {}, dispose: () => {} };
  }

  const el = document.createElement('div');
  el.className = 'wp-case-scene wp-render-scene';
  el.setAttribute('aria-hidden', 'true');
  const poster = document.createElement('img');
  poster.className = 'wp-render-poster';
  poster.alt = '';
  const video = document.createElement('video');
  video.className = 'wp-render-video';
  video.muted = true;
  video.loop = true;
  video.playsInline = true;
  video.preload = 'none';
  video.hidden = true;
  video.tabIndex = -1;
  fallback.classList.remove('wp-case-scene');
  fallback.classList.add('wp-render-fallback');
  fallback.setAttribute('hidden', '');
  el.append(fallback, poster, video);

  let active = false;
  let disposed = false;
  let failed = false;
  let posterFailed = false;
  let watchdog: ReturnType<typeof setTimeout> | undefined;
  let playGeneration = 0;
  const motion = matchMedia('(prefers-reduced-motion: reduce)');
  const showPoster = (): void => {
    video.hidden = true;
    poster.hidden = posterFailed;
    fallback.toggleAttribute('hidden', !posterFailed);
  };
  const fail = (): void => {
    if (disposed) {
      return;
    }
    failed = true;
    clearTimeout(watchdog);
    video.pause();
    showPoster();
  };
  poster.addEventListener('error', () => {
    posterFailed = true;
    if (video.hidden) {
      showPoster();
    }
  });
  video.addEventListener('error', fail);
  video.addEventListener('playing', () => {
    clearTimeout(watchdog);
    if (active && !disposed && !motion.matches && !document.hidden) {
      video.hidden = false;
      poster.hidden = true;
      fallback.setAttribute('hidden', '');
    }
  });
  const sync = (): void => {
    const generation = ++playGeneration;
    clearTimeout(watchdog);
    if (disposed || !active || motion.matches || document.hidden || failed) {
      video.pause();
      showPoster();

      return;
    }
    if (!video.paused && video.readyState >= 2) {
      video.hidden = false;
      poster.hidden = true;
      fallback.setAttribute('hidden', '');

      return;
    }
    watchdog = setTimeout(() => {
      if (generation === playGeneration) {
        fail();
      }
    }, 5_000);
    void video.play().catch(() => {
      // A quick hide/pause may abort a pending play. A later visible presentation can still resume it.
      if (generation === playGeneration && active && !disposed && !motion.matches && !document.hidden) {
        fail();
      }
    });
  };
  motion.addEventListener('change', sync);
  document.addEventListener('visibilitychange', sync);
  poster.src = `assets/device-animations/${animation}.png`;
  video.src = `assets/device-animations/${animation}.webm`;

  return {
    el,
    setActive: (next) => {
      if (next !== active) {
        active = next;
        sync();
      }
    },
    dispose: () => {
      disposed = true;
      playGeneration++;
      clearTimeout(watchdog);
      motion.removeEventListener('change', sync);
      document.removeEventListener('visibilitychange', sync);
      video.pause();
      video.removeAttribute('src');
      video.load();
    },
  };
};
