import { spawn } from 'node:child_process';
import { mkdir, mkdtemp, readFile } from 'node:fs/promises';
import { resolve } from 'node:path';
import assert from 'node:assert/strict';

const repo = resolve(import.meta.dirname, '..');
await mkdir(resolve(repo, '.build'), { recursive: true });
const fixture = await mkdtemp(resolve(repo, '.build/window-test-'));
const report = resolve(fixture, 'result.json');
const exe = resolve(repo, 'tests/PopupWindow.Tests/bin/Debug/net10.0-windows/win-x64/PopupWindow.Tests.exe');
const child = spawn(exe, [report], { windowsHide: true });
const result = await new Promise((resolve, reject) => {
  const timer = setTimeout(() => { child.kill(); reject(new Error('Native window test timed out')); }, 8_000);
  child.once('error', e => { clearTimeout(timer); reject(e); });
  child.once('exit', (code, signal) => { clearTimeout(timer); resolve({ code, signal }); });
});
const state = JSON.parse(await readFile(report, 'utf8'));
assert.equal(state.MainVisible, true, 'Main window must be natively visible even when process inherited hidden startup');
assert.equal(state.VisibleAgain, true, 'Repeated open must repair an HWND hidden outside managed visibility');
assert.equal(state.Restored, true, 'Explicit opening must restore a minimized window');
assert.equal(result.code, 0);
assert.equal(result.signal, null);
console.log('PASS: actual main window visible after hidden-startup launch, without Bluetooth/service initialization');
