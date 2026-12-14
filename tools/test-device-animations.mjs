import { readFile, mkdir } from 'node:fs/promises';
import { resolve, extname } from 'node:path';
import assert from 'node:assert/strict';
const { chromium } = await import(new URL('../.build/popup-tests/node_modules/playwright/index.mjs', import.meta.url).href);

const repo = resolve(import.meta.dirname, '..');
const web = resolve(repo, 'src/WPods/web');
const labels = JSON.parse(await readFile(resolve(repo, 'src/WPods/locales/en-US.json'), 'utf8')).labels;
const browser = await chromium.launch({ channel: 'msedge', headless: true });
try {
  const page = await browser.newPage({ viewport: { width: 320, height: 800 } });
  const errors = [];
  const prepare = async target => {
  target.on('pageerror', error => errors.push(error.message));
  await target.route('http://popup.test/**', async route => {
    const name = new URL(route.request().url()).pathname.slice(1);
    if (name.includes('..')) return route.abort();
    try {
      await route.fulfill({ body: await readFile(resolve(web, name)), contentType: ({ '.js': 'text/javascript', '.css': 'text/css', '.html': 'text/html', '.webm': 'video/webm', '.png': 'image/png' })[extname(name)] || 'application/octet-stream' });
    } catch { await route.fulfill({ status: 404, body: 'Not found' }); }
  });
  await target.addInitScript(() => {
    const listeners = [];
    window.ready = false;
    window.chrome = { webview: { postMessage: message => { if (message.type === 'ready') window.ready = true; }, addEventListener: (_, listener) => listeners.push(listener) } };
    window.sendPopup = message => listeners.forEach(listener => listener({ data: message }));
  });
  await target.goto('http://popup.test/popup.html');
  await target.waitForFunction(() => window.ready);
  };
  await prepare(page);
  const offer = { id: '00:00:00:00:00:00', name: 'AirPods Pro', art: 'pro', animation: 'airpods-pro-2', state: 'offer', information: true, preview: false, presentation: 1, batteries: { left: { pct: 85, charging: true }, right: { pct: 90, charging: true }, case: { pct: 65, charging: false }, headphone: null } };
  const send = message => page.evaluate(message => window.sendPopup(message), message);
  await send({ type: 'init', labels, lang: 'en-US', rtl: false, theme: 'light', useAccent: false, accent: null, visible: true, canOpenMain: true, offers: [offer] });
  await page.locator('video').waitFor({ state: 'visible', timeout: 3_000 });
  await page.waitForFunction(() => document.querySelector('video')?.currentTime > 0.1);
  assert.equal(await page.locator('video').evaluate(video => video.muted && video.loop), true);
  assert.equal(await page.locator('video').evaluate(video => video.videoWidth), 896, 'Pro2 must retain its native source resolution');
  const alpha = await page.locator('video').evaluate(video => {
    const canvas = document.createElement('canvas');
    canvas.width = video.videoWidth;
    canvas.height = video.videoHeight;
    const context = canvas.getContext('2d');
    context.drawImage(video, 0, 0);
    const data = context.getImageData(0, 0, canvas.width, canvas.height).data;
    let opaque = 0;
    let magenta = 0;
    for (let i = 0; i < data.length; i += 4) {
      if (data[i + 3] > 128) { opaque++; if (data[i] > 150 && data[i + 1] < 60 && data[i + 2] > 150) magenta++; }
    }
    return { corner: data[3], opaque, magenta };
  });
  assert.equal(alpha.corner, 0, 'Video background must decode as transparent in Chromium');
  assert.ok(alpha.opaque > 1_000, 'Product must remain visible after keying');
  assert.ok(alpha.magenta < alpha.opaque * 0.01, 'No opaque magenta matte must remain');
  await mkdir(resolve(repo, 'dist/popup-preview'), { recursive: true });
  await page.locator('.wp-popup').screenshot({ path: resolve(repo, 'dist/popup-preview/original-animation-light.png') });
  await send({ type: 'prefs', theme: 'dark', useAccent: false });
  await page.locator('.wp-popup').screenshot({ path: resolve(repo, 'dist/popup-preview/original-animation-dark.png') });
  await page.evaluate(() => { window.originalVideo = document.querySelector('video'); });
  await send({ type: 'offers', offers: [{ ...offer, state: 'connected', information: false }] });
  assert.equal(await page.evaluate(() => window.originalVideo === document.querySelector('video')), true, 'Connection must not recreate the video');
  await send({ type: 'visibility', visible: false });
  await page.waitForFunction(() => document.querySelector('video')?.paused);
  await send({ type: 'visibility', visible: true });
  await page.waitForFunction(() => !document.querySelector('video')?.paused);
  await page.emulateMedia({ reducedMotion: 'reduce' });
  await page.waitForFunction(() => document.querySelector('video')?.paused && !document.querySelector('.wp-render-poster')?.hidden);
  await page.emulateMedia({ reducedMotion: 'no-preference' });
  await page.waitForFunction(() => !document.querySelector('video')?.paused);
  const keys = ['airpods-1', 'airpods-2', 'airpods-3', 'airpods-4', 'airpods-4-anc', 'airpods-pro', 'airpods-pro-2', 'airpods-pro-3', 'airpods-max'];
  for (const [index, animation] of keys.entries()) {
    await send({ type: 'offers', offers: [{ ...offer, animation, presentation: index + 10 }] });
    await page.waitForFunction(key => { const video = document.querySelector('video'); return video?.src.endsWith(`/${key}.webm`) && video.readyState >= 2 && !video.paused; }, animation);
  }
  assert.equal(await page.evaluate(() => window.originalVideo.paused), true, 'Replaced video must release playback');
  await page.route('**/airpods-pro-2.webm', route => route.fulfill({ status: 404, body: 'Missing' }));
  await send({ type: 'offers', offers: [{ ...offer, presentation: 50 }] });
  await page.waitForFunction(() => { const video = document.querySelector('video'); const poster = document.querySelector('.wp-render-poster'); return video?.paused && video.hidden && poster?.complete && !poster.hidden; });
  const broken = await browser.newPage({ viewport: { width: 320, height: 800 } });
  await prepare(broken);
  await broken.route('**/airpods-pro-2.webm', route => route.fulfill({ status: 404, body: 'Missing' }));
  await broken.route('**/airpods-pro-2.png', route => route.fulfill({ status: 404, body: 'Missing' }));
  await broken.evaluate(message => window.sendPopup(message), { type: 'init', labels, lang: 'en-US', rtl: false, theme: 'light', useAccent: false, accent: null, visible: true, canOpenMain: true, offers: [offer] });
  await broken.waitForFunction(() => { const fallback = document.querySelector('.wp-render-fallback'); return fallback && !fallback.hidden; });
  await broken.close();
  const rapid = await browser.newPage({ viewport: { width: 320, height: 800 } });
  await prepare(rapid);
  await rapid.evaluate(() => {
    const play = HTMLMediaElement.prototype.play;
    window.playCalls = 0;
    HTMLMediaElement.prototype.play = function () {
      window.playCalls++;
      if (window.playCalls === 1) {
        return new Promise((_, reject) => { window.rejectOldPlay = () => reject(new DOMException('Interrupted', 'AbortError')); });
      }
      return play.call(this);
    };
  });
  await rapid.evaluate(message => window.sendPopup(message), { type: 'init', labels, lang: 'en-US', rtl: false, theme: 'light', useAccent: false, accent: null, visible: true, canOpenMain: true, offers: [offer] });
  await rapid.waitForFunction(() => window.playCalls === 1);
  await rapid.evaluate(async () => { window.sendPopup({ type: 'visibility', visible: false }); await new Promise(requestAnimationFrame); await new Promise(requestAnimationFrame); });
  await rapid.evaluate(() => window.sendPopup({ type: 'visibility', visible: true }));
  await rapid.waitForFunction(() => window.playCalls >= 2);
  await rapid.evaluate(() => window.rejectOldPlay());
  await rapid.waitForFunction(() => { const video = document.querySelector('video'); return video?.currentTime > 0.1 && !video.paused && !video.hidden; });
  await rapid.close();
  await send({ type: 'offers', offers: [] });
  assert.deepEqual(errors, []);
  console.log('PASS: original animations for9models, alpha, themes, silent loop, connection continuity, hide/resume, reduced motion, disposal and missing-media fallbacks');
} finally { await browser.close(); }
