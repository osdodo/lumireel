const test = require('node:test');
const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const { join } = require('node:path');
const vm = require('node:vm');

test('a reused preview clip starts playing on its first frame after idle', async () => {
  const el = {
    readyState: 4, duration: 10, currentTime: 0, paused: true,
    play() { this.paused = false; return Promise.resolve(); },
    pause() { this.paused = true; },
    addEventListener(type, callback) { if (type === 'seeked') callback(); },
  };
  let now = 8000, idle;
  const kit = readFileSync(join(__dirname, '../assets/kit.js'), 'utf8');
  const window = new EventTarget();
  window.__fd = { playing: true };
  const video = vm.runInNewContext(kit.replace(/^export /gm, '') + '\nvideo', {
    document: { createElement: () => el }, window,
    location: { search: '' }, URLSearchParams, Date: { now: () => now },
    setTimeout(fn, ms) { if (ms === 300) idle = fn; }, clearTimeout() {},
  });
  const clip = await video('clip.mp4');
  await clip.at(2.3);
  idle();
  assert.ok(el.paused);
  now = 13000;
  await clip.at(0);
  assert.equal(el.paused, false);
  assert.equal(el.playbackRate, 1);
  now += 20;
  await clip.at(0.01);
  assert.equal(el.playbackRate, 0.5);
  window.dispatchEvent(new Event('lumireel-pause'));
  assert.equal(el.paused, true);
});
