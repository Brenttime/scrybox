import test from 'node:test';
import assert from 'node:assert/strict';
import { normalizeLoose, looseScore, looseFilter, localDayOf, inDayRange } from './looseMatch.js';

test('normalizeLoose folds case, accents and punctuation', () => {
  assert.equal(normalizeLoose('  Duskmourn: House of Horror! '), 'duskmourn house of horror');
  assert.equal(normalizeLoose('Lórien'), 'lorien');
  assert.equal(normalizeLoose(null), '');
});

test('looseScore ranks prefix > substring > all words > subsequence > none', () => {
  assert.equal(looseScore('Modern Horizons 3', 'modern'), 4);
  assert.equal(looseScore('Modern Horizons 3', 'horizons'), 3);
  assert.equal(looseScore('Modern Horizons 3', '3 modern'), 2);
  assert.equal(looseScore('Modern Horizons 3', 'mh3'), 1);
  assert.equal(looseScore('Duskmourn: House of Horror', 'dsk'), 1);
  assert.equal(looseScore('Modern Horizons 3', 'zz'), 0);
  assert.equal(looseScore('anything', '  '), 1, 'blank query matches all');
});

test('looseFilter keeps matches best-first, stable within a score, and passes blank queries through', () => {
  const opts = [{ label: 'Alpha Horizons' }, { label: 'Modern Horizons 3' }, { label: 'Horizons' }, { label: 'Zendikar' }];
  assert.deepEqual(looseFilter(opts, 'horizons').map(o => o.label), ['Horizons', 'Alpha Horizons', 'Modern Horizons 3']);
  assert.equal(looseFilter(opts, ''), opts);
  assert.deepEqual(looseFilter(['ab', 'b'], 'b', s => s), ['b', 'ab'], 'custom label getter');
});

test('localDayOf reads zone-less SQLite timestamps as UTC and shows the local day', () => {
  const d = new Date('2026-09-23T01:30:00Z');
  const p = n => String(n).padStart(2, '0');
  const local = `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())}`;
  assert.equal(localDayOf('2026-09-23 01:30:00'), local);
  assert.equal(localDayOf('2026-09-23T01:30:00Z'), local);
  assert.equal(localDayOf('2026-09-23'), '2026-09-23', 'bare dates pass through');
  assert.equal(localDayOf(''), '');
  assert.equal(localDayOf('garbage'), '');
});

test('inDayRange is inclusive and open-ended on blank bounds', () => {
  assert.equal(inDayRange('2026-09-23', '', ''), true);
  assert.equal(inDayRange('', '2026-01-01', ''), false, 'no date cannot be in a range');
  assert.equal(inDayRange('2026-09-23', '2026-09-23', '2026-09-23'), true);
  assert.equal(inDayRange('2026-09-23', '2026-09-24', ''), false);
  assert.equal(inDayRange('2026-09-23', '', '2026-09-22'), false);
});
