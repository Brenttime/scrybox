// Small pure helpers without their own test file.
import test from 'node:test';
import assert from 'node:assert/strict';
import './fixtures/viteResolve.mjs';
import { looksLikeSyntax } from './scryfallSyntax.js';
import { shuffleArray } from './shuffle.js';
import { getCardDisplayName } from './langHelper.js';
import { REPO_URL, issueUrl } from './repo.js';
import BACK, { cardBackFor } from './cardBack.js';

const { CONDITIONS, PRINTINGS, PRINTING_OPTIONS, getPrintings, LANGUAGES: OPTION_LANGS, isBinderType, containerTypeKey } = await import('./cardOptions.js');
const langs = await import('./languages.js');

test('looksLikeSyntax: operators, quotes, negation, groups and or/and are syntax; card names are not', () => {
  for (const q of ['set:lea', 'cmc>=3', 'c!=g', 'otag:ramp', '"fire"', '!Fire', '/^gob/', '(a or b)', 'bolt or shock', 'a and b', '-t:land', 'T:Creature']) {
    assert.equal(looksLikeSyntax(q), true, q);
  }
  for (const q of ['Lightning Bolt', 'Borrowing 100,000 Arrows', 'Orcish Bowmasters', 'Ancestral Recall', '', null, 'lea 161']) {
    assert.equal(looksLikeSyntax(q), false, String(q));
  }
});

test.skip('looksLikeSyntax: a split-card full name is a name, not a regex (bug #206)', () => {
  assert.equal(looksLikeSyntax('Fire // Ice'), false);
});

test('shuffleArray returns a new permutation and leaves the input alone', () => {
  const input = Array.from({ length: 50 }, (_, i) => i);
  const out = shuffleArray(input);
  assert.notEqual(out, input);
  assert.deepEqual(input, Array.from({ length: 50 }, (_, i) => i));
  assert.deepEqual([...out].sort((a, b) => a - b), input);
  assert.deepEqual(shuffleArray([]), []);
});

test('shuffleArray is Fisher-Yates driven by Math.random', (t) => {
  t.mock.method(Math, 'random', () => 0);
  assert.deepEqual(shuffleArray([1, 2, 3, 4]), [2, 3, 4, 1]);
});

test('getCardDisplayName prefers the printed name', () => {
  assert.equal(getCardDisplayName('Lightning Bolt', 'Japanese', '稲妻'), '稲妻');
  assert.equal(getCardDisplayName('Lightning Bolt', 'Japanese', ''), 'Lightning Bolt');
});

test('issueUrl prefills (encodes) labels, title and body on the repo new-issue form', () => {
  assert.equal(REPO_URL, 'https://github.com/Brenttime/scrybox');
  const u = new URL(issueUrl({ labels: 'bug,scanner', title: 'A & B', body: 'line1\nline2' }));
  assert.equal(u.origin + u.pathname, `${REPO_URL}/issues/new`);
  assert.equal(u.searchParams.get('labels'), 'bug,scanner');
  assert.equal(u.searchParams.get('title'), 'A & B');
  assert.equal(u.searchParams.get('body'), 'line1\nline2');
  assert.equal(issueUrl({}), `${REPO_URL}/issues/new?labels=&title=&body=`);
});

test('cardBack is one shared SVG data URI', () => {
  assert.equal(cardBackFor({ name: 'x' }), BACK);
  assert.match(BACK, /^data:image\/svg\+xml;charset=utf-8,/);
  const svg = decodeURIComponent(BACK.slice(BACK.indexOf(',') + 1));
  assert.match(svg, /viewBox="0 0 718 1000"/);
  assert.match(svg, /SCRYBOX/);
});

test('cardOptions: printing values match the DB CHECK, labels read Nonfoil/Foil', () => {
  assert.deepEqual(PRINTINGS, ['Normal', 'Holofoil']);
  assert.deepEqual(PRINTING_OPTIONS.map(o => o.value), PRINTINGS);
  assert.deepEqual(PRINTING_OPTIONS.map(o => o.label), ['Nonfoil', 'Foil']);
  assert.equal(getPrintings(), PRINTING_OPTIONS);
  assert.equal(CONDITIONS[0], 'Near Mint');
  assert.equal(CONDITIONS.length, 5);
  assert.deepEqual(OPTION_LANGS, langs.LANGUAGE_NAMES, 'entry forms use the shared language table');
});

test('cardOptions: binder detection and container type keys', () => {
  assert.equal(isBinderType('Binder'), true);
  assert.equal(isBinderType('Toploader Binder'), true);
  assert.equal(isBinderType('Box'), false);
  assert.equal(containerTypeKey('Other'), 'misc');
  assert.equal(containerTypeKey('Deck Box'), 'deckBox');
  assert.equal(containerTypeKey('Shoebox'), null, 'unknown legacy types are not relabelled');
});

test('languages: name<->code bridge with English fallback', () => {
  assert.equal(langs.LANGUAGES[0].code, 'en');
  assert.equal(langs.langCode('Japanese'), 'ja');
  assert.equal(langs.langCode('japanese'), 'ja');
  assert.equal(langs.langCode('Klingon'), 'en');
  assert.equal(langs.langName('JA'), 'Japanese');
  assert.equal(langs.langName(undefined), 'English');
  for (const l of langs.LANGUAGES) assert.equal(langs.langName(langs.langCode(l.name)), l.name, `round trip ${l.name}`);
  assert.equal(langs.isEnglish(''), true);
  assert.equal(langs.isEnglish('EN'), true);
  assert.equal(langs.isEnglish('English'), true);
  assert.equal(langs.isEnglish('ja'), false);
});

test('languages: display/translated names and set references', () => {
  const ja = { name: 'Lightning Bolt', printed_name: '稲妻', set_id: 'mtg-SV8a', number: '12' };
  assert.equal(langs.displayName(ja), '稲妻');
  assert.equal(langs.translatedName(ja), 'Lightning Bolt');
  assert.equal(langs.translatedName({ name: 'Bolt' }), null);
  assert.equal(langs.translatedName({ printed_name: '稲妻' }), null);
  assert.equal(langs.displayName(null), '');
  assert.equal(langs.translatedName(null), null);
  assert.equal(langs.setCode(ja), 'SV8a', 'prefix stripped, casing kept');
  assert.equal(langs.setCode({}), null);
  assert.equal(langs.setReference(ja), 'SV8a #12');
  assert.equal(langs.setReference({ set_id: 'lea' }), 'lea');
  assert.equal(langs.setReference({ number: '1' }), null);
});
