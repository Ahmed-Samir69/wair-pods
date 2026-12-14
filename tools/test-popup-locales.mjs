import { readdir, readFile } from 'node:fs/promises';
import { resolve, extname } from 'node:path';
import assert from 'node:assert/strict';
const { chromium } = await import(new URL('../.build/popup-tests/node_modules/playwright/index.mjs', import.meta.url).href);

const repo = resolve(import.meta.dirname, '..');
const web = resolve(repo, 'src/WPods/web');
const directory = resolve(repo, 'src/WPods/locales');
const browser = await chromium.launch({ channel: 'msedge', headless: true });
try {
  const page = await browser.newPage({ viewport: { width: 320, height: 800 } });
  const errors = [];
  page.on('pageerror', error => errors.push(error.message));
  await page.route('http://popup.test/**', async route => {
    const name = new URL(route.request().url()).pathname.slice(1);
    if (name.includes('..')) return route.abort();
    try {
      await route.fulfill({ body: await readFile(resolve(web, name)), contentType: ({ '.js': 'text/javascript', '.css': 'text/css', '.html': 'text/html' })[extname(name)] || 'application/octet-stream' });
    } catch { await route.fulfill({ status: 404, body: 'Not found' }); }
  });
  await page.addInitScript(() => {
    const listeners = [];
    window.ready = false;
    window.chrome = { webview: { postMessage: message => { if (message.type === 'ready') window.ready = true; }, addEventListener: (_, listener) => listeners.push(listener) } };
    window.sendPopup = message => listeners.forEach(listener => listener({ data: message }));
  });
  await page.goto('http://popup.test/popup.html');
  await page.waitForFunction(() => window.ready);
  const offer = { id: '00:00:00:00:00:00', name: 'AirPods Pro', art: 'pro', state: 'offer', information: true, preview: false, batteries: { left: { pct: 85, charging: true }, right: { pct: 90, charging: true }, case: { pct: 65, charging: false }, headphone: null } };
  const files = (await readdir(directory)).filter(file => file.endsWith('.json')).sort();
  let initialized = false;
  const normalize = text => text.replaceAll('\u00ad', '').replaceAll(/\s+/gu, ' ').trim();
  for (const file of files) {
    const { labels } = JSON.parse(await readFile(resolve(directory, file), 'utf8'));
    const lang = file.slice(0, -5);
    const rtl = /^(ar|he|fa|ur)-/u.test(lang);
    await page.evaluate(message => window.sendPopup(message), initialized
      ? { type: 'labels', labels, lang, rtl }
      : { type: 'init', labels, lang, rtl, theme: 'light', useAccent: false, accent: null, visible: true, canOpenMain: true, offers: [offer] });
    initialized = true;
    await page.evaluate(message => window.sendPopup(message), { type: 'offers', offers: [offer] });
    await page.waitForFunction(expected => document.querySelector('.wp-popup')?.getAttribute('aria-label') === expected, labels['popup.caseA11y'].replaceAll('{name}', offer.name));
    const open = page.locator('button[aria-keyshortcuts="Control+O"]');
    assert.equal(normalize(await open.innerText()), normalize(labels['popup.openMain']), `${lang}: open command`);
    assert.equal(normalize(await page.locator('.wp-popup__sub').first().innerText()), normalize(labels['popup.caseOpen']), `${lang}: case subtitle`);
    assert.equal(await open.getAttribute('title'), labels['popup.openMainHint'], `${lang}: shortcut hint`);
    assert.equal(await page.locator('.wp-popup__close').getAttribute('aria-label'), labels['popup.close'], `${lang}: close command`);
    assert.equal(await page.locator('.wp-popup').getAttribute('aria-label'), labels['popup.caseA11y'].replaceAll('{name}', offer.name), `${lang}: informational announcement`);
    assert.equal(await page.locator('html').getAttribute('dir'), rtl ? 'rtl' : 'ltr', `${lang}: direction`);
    const fits = await open.evaluate(element => element.scrollWidth <= element.clientWidth + 1);
    assert.ok(fits, `${lang}: open command must fit without horizontal clipping`);
    await page.evaluate(message => window.sendPopup(message), { type: 'offers', offers: [{ ...offer, preview: true }] });
    await page.waitForFunction(() => { const node = document.querySelector('.wp-popup__preview'); return node && !node.hidden; });
    assert.equal(normalize(await page.locator('.wp-popup__preview').innerText()), normalize(labels['popup.preview']), `${lang}: simulated preview notice`);
    await page.evaluate(message => window.sendPopup(message), { type: 'offers', offers: [{ ...offer, state: 'connected', information: false }] });
    await page.waitForFunction(expected => document.querySelector('.wp-popup')?.getAttribute('aria-label') === expected, labels['popup.connectedA11y'].replaceAll('{name}', offer.name));
    assert.equal(await page.locator('.wp-popup').getAttribute('aria-label'), labels['popup.connectedA11y'].replaceAll('{name}', offer.name), `${lang}: connected announcement`);
  }
  assert.deepEqual(errors, []);
  console.log(`PASS: live popup language switching across all ${files.length} locales, exact translations, shortcut, connected state, RTL and button fit`);
} finally { await browser.close(); }
