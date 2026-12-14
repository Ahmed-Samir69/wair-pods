import { readdir, readFile } from 'node:fs/promises';
import { resolve } from 'node:path';
import assert from 'node:assert/strict';

const directory = process.argv[2] ? resolve(process.argv[2]) : resolve(import.meta.dirname, '../src/WPods/locales');
const source = JSON.parse(await readFile(resolve(directory, 'en-US.json'), 'utf8')).labels;
const keys = Object.keys(source).filter(key => key.startsWith('popup.') || key.startsWith('windows.casePopup'));
const variables = text => [...text.matchAll(/\{(\w+)\}/gu)].map(match => match[1]).sort();
const locales = (await readdir(directory)).filter(file => file.endsWith('.json'));
for (const file of locales) {
  const { labels } = JSON.parse(await readFile(resolve(directory, file), 'utf8'));
  for (const key of keys) {
    assert.equal(typeof labels[key], 'string', `${file}: missing ${key}`);
    assert.ok(labels[key].trim(), `${file}: empty ${key}`);
    assert.deepEqual(variables(labels[key]), variables(source[key]), `${file}: mismatched variables in ${key}`);
    assert.ok(!labels[key].includes('\uFFFD'), `${file}: invalid Unicode in ${key}`);
  }
  assert.ok(labels['popup.openMainHint'].includes('Ctrl+O'), `${file}: missing keyboard shortcut`);
  assert.ok(!('popup.done' in labels), `${file}: obsolete Done action must not remain`);
}
console.log(`PASS: ${keys.length} popup/settings labels in all ${locales.length} locales, with matching placeholders and Ctrl+O`);
