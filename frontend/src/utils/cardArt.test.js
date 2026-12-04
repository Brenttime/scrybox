import test from 'node:test';
import assert from 'node:assert/strict';
import { artUrl, artVersionParam } from './cardArt.js';

test('artUrl encodes the card id into the contributed-art route', () => {
  assert.equal(artUrl('abc-123'), '/api/card-art/abc-123.png');
  assert.equal(artUrl('a/b c'), '/api/card-art/a%2Fb%20c.png');
});

test('artVersionParam is a time-based cache buster', (t) => {
  t.mock.method(Date, 'now', () => 1234);
  assert.equal(artVersionParam(), '?v=1234');
});
