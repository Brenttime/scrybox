// Small pure helpers without their own test file.
import test from 'node:test';
import assert from 'node:assert/strict';
import './fixtures/viteResolve.mjs';
import { looksLikeSyntax } from './scryfallSyntax.js';
import { shuffleArray } from './shuffle.js';
import { getCardDisplayName } from './langHelper.js';
import { REPO_URL, issueUrl } from './repo.js';
import BACK, { cardBackFor } from './cardBack.js';
import { fileNameFor } from './cardImageShare.js';

const near = (a, b, eps) => assert.ok(Math.abs(a - b) <= eps, `${a} ≈ ${b}`);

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

test('looksLikeSyntax: a split-card full name is a name, not a regex (bug #206)', () => {
  assert.equal(looksLikeSyntax('Fire // Ice'), false);
  assert.equal(looksLikeSyntax('/^fire/'), true);
  assert.equal(looksLikeSyntax('//r:u'), true, 'syntax glued to the separator still routes as a query');
});

test('shuffleArray returns a new permutation and leaves the input alone', () => {
  const input = Array.from({ length: 50 }, (_, i) => i);
  const out = shuffleArray(input);
  assert.notEqual(out, input);
  assert.deepEqual(input, Array.from({ length: 50 }, (_, i) => i));
  assert.deepEqual([...out].sort((a, b) => a - b), input);
  assert.deepEqual(shuffleArray([]), []);
});

test('shuffleArray draws from Math.random: different draws give different permutations', (t) => {
  let draw = 0;
  t.mock.method(Math, 'random', () => draw);
  const input = [1, 2, 3, 4, 5];
  const outs = [0, 0.5, 0.999].map((d) => { draw = d; return shuffleArray(input).join(','); });
  for (const o of outs) assert.deepEqual(o.split(',').map(Number).sort(), input);
  assert.equal(new Set(outs).size, 3, outs.join(' | '));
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
  const empty = new URL(issueUrl({}));
  for (const k of ['labels', 'title', 'body']) assert.equal(empty.searchParams.get(k), '', k);
});

test('cardBack is one shared, offline SVG at the card aspect ratio', () => {
  assert.equal(cardBackFor({ name: 'x' }), BACK);
  assert.equal(cardBackFor(), BACK);
  assert.match(BACK, /^data:image\/svg\+xml/);
  const svg = decodeURIComponent(BACK.slice(BACK.indexOf(',') + 1));
  const viewBox = /viewBox\s*=\s*(["'])(.*?)\1/s.exec(svg)[2];
  const [, , vw, vh] = viewBox.trim().split(/[\s,]+/).map(Number);
  near(vw / vh, 0.718, 0.002);
  assert.doesNotMatch(svg, /(?:href|src)\s*=\s*["']?\s*(?:https?:)?\/\//i, 'no network fetch from the fallback image');
  assert.doesNotMatch(svg, /url\(\s*["']?\s*(?:https?:)?\/\//i, 'no remote CSS url()');
});

test('cardOptions: printing values match the DB CHECK, labels read Nonfoil/Foil', () => {
  assert.deepEqual(PRINTINGS, ['Normal', 'Holofoil']);
  assert.deepEqual(PRINTING_OPTIONS.map(o => o.value), PRINTINGS);
  assert.deepEqual(PRINTING_OPTIONS.map(o => o.label), ['Nonfoil', 'Foil']);
  assert.deepEqual(getPrintings(), PRINTING_OPTIONS);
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

test('fileNameFor makes a safe, lower-case .png name with a fallback', () => {
  assert.equal(fileNameFor('Fire // Ice'), 'fire-ice.png');
  assert.equal(fileNameFor("Urza's  Saga"), 'urzas-saga.png');
  const accented = fileNameFor('Lim-Dûl the Necromancer');
  assert.match(accented, /^lim-du?l-the-necromancer\.png$/, 'accents dropped or folded, never kept raw');
  for (const n of ['Fire // Ice', 'Lim-Dûl the Necromancer', 'a<b>:c?"d*|e', '../../etc/passwd']) {
    assert.match(fileNameFor(n), /^[a-z0-9_-]+\.png$/, n);
  }
  assert.equal(fileNameFor(''), 'card.png');
  assert.equal(fileNameFor('!!!'), 'card.png');
  assert.equal(fileNameFor(undefined), 'card.png');
});
