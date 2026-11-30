import test from 'node:test';
import assert from 'node:assert/strict';
import { pageCount, listDates, listQuery } from './commanderPool.js';

test('pageCount caps and handles a missing total', () => {
  assert.equal(pageCount(3798), 16);
  assert.equal(pageCount(250), 1);
  assert.equal(pageCount(NaN), 1);
  assert.equal(pageCount(1e9), 24);
});

test('listDates prefers the root set cards over the set index date', () => {
  const rows = [{ set_id: 'mbc', released_at: '2026-10-19' }, { set_id: 'clb', released_at: '2022-06-10' }];
  assert.deepEqual(listDates(rows, ['mbc'], ['2026-11-09']), ['2026-10-19']);
  assert.deepEqual(listDates([], ['mbc'], ['2026-11-09']), ['2026-11-09']);
});

test('listQuery targets The List on those dates', () => {
  assert.equal(listQuery(['2026-10-19']), 'is:commander -is:funny e:plst (date=2026-10-19) unique:prints');
  assert.equal(listQuery([]), '');
});
