import { Art } from '../icons';
import type { Offer } from '../protocol';

/** Original CSS illustration: the prototype needs no videos, 3D models or external assets. */
export const createCaseArt = (model: Offer['art']): Element => {
  if (model === 'max') {
    const art = Art({ model, class: 'wp-popup__art' });
    art.setAttribute('aria-hidden', 'true');

    return art;
  }

  return (
    <div class="wp-case-scene" aria-hidden="true">
      <div class="wp-case-shadow" />
      <div class="wp-case-lid"><span /></div>
      <div class="wp-case-inside" />
      <div class="wp-case-bud wp-case-bud--left"><span /></div>
      <div class="wp-case-bud wp-case-bud--right"><span /></div>
      <div class="wp-case-base"><span class="wp-case-led" /></div>
    </div>
  ) as HTMLDivElement;
};
