import { createBatteries } from '../components/batteryRing';
import { setAttr, setClass, setHidden, setText } from '../dom';
import { t } from '../i18n';
import { Spinner } from '../icons';
import type { Offer } from '../protocol';
import { createDeviceArt } from './deviceArt';

type OfferView = {
  el: HTMLDivElement;
  connect: HTMLButtonElement;
  render: (offer: Offer, busy: boolean) => void;
  setActive: (active: boolean) => void;
};

export const createOfferView = (o: {
  onConnect: () => void;
  onSecondary: () => void;
}): OfferView => {
  let name!: HTMLParagraphElement;
  let connect!: HTMLButtonElement;
  let connectLabel!: HTMLSpanElement;
  let secondary!: HTMLButtonElement;
  let subtitle!: HTMLParagraphElement;
  let preview!: HTMLParagraphElement;
  let art = createDeviceArt('pro');
  let active = false;
  let artKey = 'pro|0';
  const batteries = createBatteries(true);
  const el = (
    <div class="wp-popup__view">
      {art.el}
      <div class="wp-popup__id">
        <p class="wp-popup__name" ref={name} />
        <p class="wp-popup__sub" ref={subtitle} />
      </div>
      <p class="wp-popup__preview" hidden ref={preview} l:text="popup.preview" />
      {batteries.el}
      <div class="wp-popup__actions">
        <button
          type="button"
          class="wp-btn wp-btn--primary wp-btn--lg wp-btn--block"
          ref={connect}
          onclick={o.onConnect}
        >
          <Spinner class="wp-spinner--sm" />
          <span ref={connectLabel} />
        </button>
        <button
          type="button"
          class="wp-btn wp-btn--subtle wp-btn--block"
          ref={secondary}
          onclick={o.onSecondary}
        />
      </div>
    </div>
  ) as HTMLDivElement;

  return {
    el,
    connect,
    setActive: (next) => {
      active = next;
      art.setActive(next);
    },
    render: (offer, busy) => {
      const nextKey = `${offer.id}|${offer.art}|${offer.animation ?? ''}|${offer.presentation ?? 0}`;
      if (nextKey !== artKey) {
        artKey = nextKey;
        const next = createDeviceArt(offer.art, offer.animation);
        art.dispose();
        art.el.replaceWith(next.el);
        art = next;
        art.setActive(active);
      }
      setText(name, offer.name);
      const informational = !!offer.information || offer.state === 'connected';
      setText(subtitle, t(offer.state === 'connected' ? 'popup.connected' : offer.information ? 'popup.caseOpen' : 'status.elsewhere'));
      setHidden(preview, !offer.preview);
      setHidden(connect, informational);
      setHidden(secondary, informational);
      batteries.update(
        offer.batteries,
        { left: '', right: '' },
        offer.art === 'pro' ? 'case-pro' : 'case',
      );
      setClass(connect, 'is-loading', busy);
      setAttr(connect, 'aria-disabled', busy ? 'true' : null);
      setText(connectLabel, t(busy ? 'popup.connecting' : 'popup.connect'));
      setText(secondary, t(busy ? 'popup.cancel' : 'popup.notNow'));
    },
  };
};
