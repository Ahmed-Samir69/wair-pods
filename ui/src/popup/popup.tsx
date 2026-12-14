/* Nearby popup entry. It never focuses itself; the host focuses the window on Win+Shift+A and sends `focus`. */
import { applyCommon } from '../common';
import {
  createAnnouncer,
  createFrame,
  setAttr,
  setHidden,
} from '../dom';
import { listen, post } from '../host';
import { t } from '../i18n';
import { Icon } from '../icons';
import type { HostToPopup, Offer } from '../protocol';
import { createOfferView } from './offer';
import { createOfferList } from './offerList';

type View = 'none' | 'offer' | 'connecting' | 'connected' | 'failed' | 'multi' | 'information';
// This is a presentation lifetime, not an animation duration. CSS minifiers may convert ms to seconds.
const CONNECTED_DISPLAY_MS = 12_000;

let ready = false;
let visible = false;
let offers: Offer[] = [];
let view: View = 'none';
let dev: Offer | null = null;
let seen = new Set<string>();
let announceText = '';
let confirmFor: string | null = null;
let confirmTimer: ReturnType<typeof setTimeout> | undefined;
let lastHeight = 0;

const dismiss = (): void => {
  if (view === 'connecting') {
    post({ type: 'popupCancel' });
  }
  const ids = view === 'multi' ? offers.map((o) => o.id) : dev ? [dev.id] : [];
  if (ids.length > 0) {
    post({ type: 'popupDismiss', ids });
  }
};

const offerView = createOfferView({
  onConnect: () => {
    if (view === 'offer' && dev) {
      post({ type: 'popupConnect', id: dev.id });
    }
  },
  onSecondary: () => {
    if (view === 'connecting') {
      post({ type: 'popupCancel' });
    } else {
      dismiss();
    }
  },
});
const list = createOfferList({
  onPick: (id) => {
    post({ type: 'popupConnect', id });
  },
  onNotNow: dismiss,
});

let card!: HTMLDivElement;
let failed!: HTMLDivElement;
let retry!: HTMLButtonElement;
let close!: HTMLButtonElement;
let announce!: HTMLDivElement;
let openMain!: HTMLButtonElement;
let mainAvailable = false;
const canOpenMain = (): boolean => mainAvailable && offers.length > 0;
const root = (
  <div class="wp-popup" role="dialog" hidden ref={card}>
    {offerView.el}
    {list.el}
    <div class="wp-popup__view" hidden ref={failed}>
      <span class="wp-popup__fail wp-popup__mark">
        <Icon name="warning" class="wp-icon--lg" />
      </span>
      <div role="alert">
        <p class="wp-popup__name" l:text="popup.failedTitle" />
        <p class="wp-popup__sub" l:text="popup.failedBody" />
      </div>
      <div class="wp-popup__actions">
        <button
          type="button"
          class="wp-btn wp-btn--primary wp-btn--lg wp-btn--block"
          l:text="popup.tryAgain"
          ref={retry}
          onclick={() => {
            if (dev) {
              post({ type: 'popupConnect', id: dev.id });
            }
          }}
        />
        <button
          type="button"
          class="wp-btn wp-btn--subtle wp-btn--block"
          l:text="popup.notNow"
          onclick={dismiss}
        />
      </div>
    </div>
    <button
      type="button"
      class="wp-btn wp-btn--subtle wp-btn--block"
      aria-keyshortcuts="Control+O"
      l:text="popup.openMain"
      hidden
      ref={openMain}
      onclick={() => {
        post({ type: 'popupOpenMain' });
      }}
    />
    <button
      type="button"
      class="wp-iconbtn wp-popup__close"
      l:aria-label="popup.close"
      ref={close}
      onclick={dismiss}
    >
      <Icon name="close" />
    </button>
    <div class="wp-sr" role="status" ref={announce} />
  </div>
);
document.body.append(root);
const announcer = createAnnouncer(announce);

const describeOffer = (offer: Offer): string => {
  const description = t(offer.state === 'connected' ? 'popup.connectedA11y' : offer.information ? 'popup.caseA11y' : 'popup.nearbyA11y', { name: offer.name });

  return offer.preview ? `${description} ${t('popup.preview')}` : description;
};

const setOffers = (next: Offer[]): void => {
  offers = next;
  let active: Offer | null = null;
  const now = new Set<string>();
  for (const o of next) {
    if (!active && o.state !== 'offer') {
      active = o;
    }
    now.add(o.id);
    if (!seen.has(o.id)) {
      announceText = describeOffer(o);
    }
  }
  seen = now;
  dev = active ?? (next.length === 1 ? next[0] : null);
  view = dev?.information ? 'information' : active
    ? active.state
    : next.length === 1
      ? 'offer'
      : next.length > 1
        ? 'multi'
        : 'none';
  if (view !== 'connected') {
    clearTimeout(confirmTimer);
    confirmFor = null;
  }
};

const render = (): void => {
  if (!ready) {
    return;
  }
  setHidden(card, view === 'none');
  offerView.setActive(visible && (view === 'offer' || view === 'connecting' || view === 'information' || view === 'connected'));
  setHidden(offerView.el, view !== 'offer' && view !== 'connecting' && view !== 'information' && view !== 'connected');
  setHidden(openMain, !canOpenMain());
  setAttr(openMain, 'title', t('popup.openMainHint'));
  setHidden(list.el, view !== 'multi');
  setHidden(failed, view !== 'failed');
  if (announceText) {
    const text = announceText;
    announceText = '';
    announcer(text);
  }
  if (view === 'multi') {
    list.render(offers);
    setAttr(card, 'aria-label', t('popup.multiTitle'));

    return;
  }
  if (!dev) {
    return;
  }
  setAttr(card, 'aria-label', describeOffer(dev));
  if (view === 'offer' || view === 'connecting' || view === 'information' || view === 'connected') {
    offerView.render(dev, view === 'connecting');
  }
  if (view === 'connected' && confirmFor !== dev.id) {
      confirmFor = dev.id;
      const id = dev.id;
      clearTimeout(confirmTimer);
      confirmTimer = setTimeout(() => {
        post({ type: 'popupDismiss', ids: [id] });
      }, CONNECTED_DISPLAY_MS);
  }
};
const schedule = createFrame(render);

const onMessage = (msg: HostToPopup): void => {
  applyCommon(msg, onMessage);
  switch (msg.type) {
    case 'init':
      visible = msg.visible;
      mainAvailable = msg.canOpenMain;
      setOffers(msg.offers);
      ready = true;
      break;
    case 'offers':
      setOffers(msg.offers);
      break;
    case 'visibility':
      visible = msg.visible;
      break;
    case 'focus':
      requestAnimationFrame(() => {
        const target =
          view === 'multi'
            ? list.first()
            : view === 'failed'
              ? retry
              : view === 'connected' || view === 'information'
                ? close
                : offerView.connect;
        target?.focus();
      });
      break;
    default:
      break;
  }
  schedule();
};
listen<HostToPopup>(onMessage);

document.addEventListener('keydown', (e) => {
  if (e.key === 'Escape') {
    dismiss();
  } else if (e.ctrlKey && !e.altKey && !e.shiftKey && e.key.toLowerCase() === 'o' && canOpenMain()) {
    e.preventDefault();
    post({ type: 'popupOpenMain' });
  }
});

new ResizeObserver((entries) => {
  const height = Math.ceil(entries[0].borderBoxSize[0].blockSize);
  if (height !== lastHeight) {
    lastHeight = height;
    post({ type: 'popupSize', height });
  }
}).observe(card);

post({ type: 'ready', page: 'popup' });
