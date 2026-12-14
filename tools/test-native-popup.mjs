import { spawn } from 'node:child_process';
import { cp, mkdir, mkdtemp, rename } from 'node:fs/promises';
import { createServer } from 'node:net';
import { resolve } from 'node:path';
import assert from 'node:assert/strict';
const { chromium } = await import(new URL('../.build/popup-tests/node_modules/playwright/index.mjs', import.meta.url).href);
const repo = resolve(import.meta.dirname, '..');
const mode = process.argv.includes('--timeout') ? 'timeout' : process.argv.includes('--broken-page') ? 'broken' : process.argv.includes('--escape') ? 'escape' : 'done';
await mkdir(resolve(repo, '.build'), { recursive: true });
const fixture = await mkdtemp(resolve(repo, '.build/popup-native-test-'));
let app = process.env.WPODS_TEST_APP ? resolve(process.env.WPODS_TEST_APP) : resolve(repo, 'dist/popup-preview/app');
if (mode === 'broken') {
  const copy = resolve(fixture, 'app');
  await cp(app, copy, { recursive: true });
  await rename(resolve(copy, 'web/popup.js'), resolve(copy, 'web/popup.js.disabled'));
  app = copy;
}
const reserve = createServer();
await new Promise((resolve, reject) => { reserve.once('error', reject); reserve.listen(0, '127.0.0.1', resolve); });
const port = reserve.address().port;
await new Promise(resolve => reserve.close(resolve));
const startedAt = performance.now();
const defaultStartup = process.argv.includes('--default-startup');
if (defaultStartup) assert.equal(process.env.WPODS_TEST_APP, undefined, 'No-argument startup test is reserved for the dedicated preview build');
const proc = spawn(resolve(app, 'WPods.exe'), defaultStartup ? [] : ['--popup-preview'], {
  windowsHide: true,
  env: { ...process.env, WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: `--remote-debugging-port=${port}`, WEBVIEW2_USER_DATA_FOLDER: resolve(fixture, 'profile') },
});
let exit = null;
let spawnError;
proc.once('error', e => { spawnError = e; });
proc.once('exit', (code, signal) => { exit = { code, signal, at: performance.now() }; });
const delay = ms => new Promise(resolve => setTimeout(resolve, ms));
async function waitForExit(timeout) {
  const deadline = performance.now() + timeout;
  while (!exit && performance.now() < deadline) { if (spawnError) throw spawnError; await delay(50); }
  assert.ok(exit, 'Preview process must terminate within the test deadline');
}
try {
  if (mode === 'broken') {
    await waitForExit(14_000);
    assert.equal(exit.code, 1, 'Broken page must fail with nonzero status');
    assert.ok(exit.at - startedAt >= 9_000, 'Startup watchdog must wait for the page, not accept a startup crash');
    console.log('PASS: missing popup bundle exits with status 1 through the startup watchdog');
  } else {
    let browser;
    for (let i = 0; i < 100; i++) {
      if (spawnError) throw spawnError;
      assert.equal(exit, null, 'Preview must survive until rendering');
      try { browser = await chromium.connectOverCDP(`http://127.0.0.1:${port}`, { timeout: 400 }); break; } catch { await delay(80); }
    }
    assert.ok(browser, 'This process must expose its isolated WebView2 endpoint');
    let page;
    for (let i = 0; i < 60; i++) {
      page = browser.contexts().flatMap(c => c.pages()).find(p => p.url() === 'https://app.wpods/popup.html');
      if (page) break;
      await delay(50);
    }
    assert.ok(page, 'Native preview must load the production popup page');
    await page.locator('.wp-popup').waitFor({ state: 'visible', timeout: 5_000 });
    const visibleAt = performance.now();
    await page.waitForTimeout(300);
    assert.match(await page.locator('.wp-popup').innerText(), /85%/);
    assert.equal(await page.locator('.wp-popup__preview').isVisible(), true);
    await page.waitForFunction(() => { const video = document.querySelector('video'); return video?.currentTime > 0.1 && video.videoWidth > 0 && !video.paused && !video.hidden; });
    assert.equal(await page.locator('video').evaluate(video => video.videoWidth), 896, 'WebView2 must use the original-resolution Pro2 animation');
    const alpha = await page.locator('video').evaluate(video => {
      const canvas = document.createElement('canvas');
      canvas.width = video.videoWidth;
      canvas.height = video.videoHeight;
      const context = canvas.getContext('2d');
      context.drawImage(video, 0, 0);
      return context.getImageData(0, 0, 1, 1).data[3];
    });
    assert.equal(alpha, 0, 'Actual WebView2 must decode transparent animation background');
    assert.equal(await page.locator('.wp-popup__actions button:visible').count(), 0);
    await mkdir(resolve(repo, 'dist/popup-preview'), { recursive: true });
    await page.locator('.wp-popup').screenshot({ path: resolve(repo, 'dist/popup-preview/popup-native.png') });
    if (mode === 'timeout') {
      await delay(Math.max(0, 10_000 - (performance.now() - visibleAt)));
      assert.equal(exit, null, 'Preview must remain alive until near its 12-second deadline');
      await waitForExit(6_000);
      assert.ok(exit.at - visibleAt >= 10_000, 'Early exit must not pass as automatic expiry');
    } else if (mode === 'escape') {
      assert.equal(await page.evaluate(() => document.activeElement?.tagName), 'BUTTON', 'Standalone preview must focus a usable control');
      await page.keyboard.press('Escape');
      await waitForExit(4_000);
    } else {
      await page.locator('.wp-popup__close').click();
      await waitForExit(4_000);
    }
    assert.equal(exit.code, 0, 'Normal preview completion must exit cleanly, not crash');
    assert.equal(exit.signal, null);
    console.log(`PASS: actual native WebView2 preview, isolated process, ${mode}, exit code 0`);
  }
} finally {
  if (!exit) proc.kill();
}
