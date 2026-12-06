import test from 'node:test';
import assert from 'node:assert/strict';
import { planVariantFooter, confirmVariantFooter } from '../../../shared/clientScan/variantFooter.mjs';
import { loadIndex } from '../../../shared/clientScan/text.mjs';
import { autocontrast } from '../../../shared/clientScan/imaging.mjs';

const title = 'saruman the white';
function make(twin = false) {
  // Real title/collector relationships from the session index, including
  // the actual owner of LTR #47. A synthetic PLST twin is added separately.
  return loadIndex({names: [title, 'deceive the messenger'], canon: {}, excluded: [], sets: ['ltr', 'plst', 'm21'],
    printings: [['a', 'ltr', '67'], ['b', 'ltr', '518'], ['c', 'ltr', '47'], ['d', 'plst', 'LTR-518']],
    byTitle: {[title]: twin ? [0, 1, 3] : [0, 1], 'deceive the messenger': [2]}, uniqueAlias: {}});
}
const plan = (ix, raws) => planVariantFooter(ix, title, 'Saruman the White', raws);
const confirm = (ix, p, text, all, held, conf = 0.98) => confirmVariantFooter(ix, title, p, {text, conf}, all, held);

test('logged unmatched number does not select a variant, even when repeated', () => {
  const ix = make();
  for (const raws of [['U', '0047'], ['0047', '0047'], ['LEN', '50067', 'UNEN', '=0047', '一', 'LENNM', '0047'], ['U0047', 'URENNO', '4/4'], ['50067'], ['4/4']]) {
    assert.equal(plan(ix, raws), null);
  }
});

test('a complementary literal set or padded collector confirms only the read title', () => {
  const ix = make();
  const p = plan(ix, ['0518']);
  assert.equal(p.field, 'code');
  assert.deepEqual(confirm(ix, p, 'LTR·EN', ['0518']), [1]);
  assert.equal(confirm(ix, p, '518', ['0518']), null);
  for (const raw of ['LTO·EN', 'LTR', 'LTREN', 'M21·EN', 'LT R·EN']) assert.equal(confirm(ix, p, raw, ['0518']), null);
  const q = plan(ix, ['LTR - EN']);
  assert.equal(q.field, 'number');
  assert.deepEqual(confirm(ix, q, 'U 0067', ['LTR - EN']), [0]);
  for (const raw of ['0067/303', '50067', '0047', 'OO67', 'M21', 'x0067', '0067a', '0 067', 'R 0067 ART']) assert.equal(confirm(ix, q, raw, ['LTR - EN']), null);
  assert.equal(confirm(ix, q, 'U 0067', ['LTR - EN'], [], 0.80), null);
  assert.equal(planVariantFooter(ix, title, 'Saruman the White Hand', ['0518']), null);
  assert.equal(planVariantFooter(ix, title, 'Saruman the Whitc', ['0518']), null);
});

test('earlier reads can veto but never supply a missing complementary field; physical twins stay together', () => {
  const ix = make(true), p = plan(ix, ['0518']);
  assert.deepEqual(confirm(ix, p, 'LTR-EN', ['0518']), [1, 3]);
  for (const raws of [['0518', '0067'], ['0518', '50067'], ['0518', 'U.0067'], ['0518', 'M21·EN'], ['0518', '0047']]) {
    assert.equal(confirm(ix, p, 'LTR-EN', raws), null);
  }
  assert.equal(confirm(ix, p, 'LTR-EN', ['0518'], ['67']), null);
  assert.equal(confirm(ix, p, 'LTR-EN', []), null);
});

test('byte contrast LUT equals prior per-pixel stretch for every input byte and byte interval', () => {
  for (let lo = 0; lo < 256; lo++) {
    for (let hi = lo; hi < 256; hi++) {
      const data = new Uint8Array((hi - lo + 1) * 3), expected = new Uint8Array(data.length);
      const scale = hi === lo ? 0 : 255 / (hi - lo);
      for (let i = 0; i <= hi - lo; i++) {
        const j = i * 3;
        data[j] = lo + i; expected[j] = hi === lo ? lo : Math.round(i * scale);
        data[j + 1] = hi - i; expected[j + 1] = hi === lo ? hi : Math.round((hi - lo - i) * scale);
        data[j + 2] = expected[j + 2] = 17;
      }
      assert.deepEqual(autocontrast(data), expected);
    }
  }
});
