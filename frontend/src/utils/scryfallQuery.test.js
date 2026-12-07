import assert from 'node:assert';
// The collection screen's Scryfall-syntax filter (CollectionList.jsx) and the
// shared evaluator (shared/scryfallQuery.js) must stay in step: the import is
// the drift detector, and a few behaviors are pinned here so the frontend test
// run fails if the shared module's contract changes.
import { QuerySyntaxError, compileQuery, matches, classifyQuery, toScryfall } from '../../../shared/scryfallQuery.js';

const rows = [
  { name: 'Foret', supertype: 'land', subtypes: ['Basic', 'Land'], types: [], rarity: 'basic', set_id: 'lea', number: '35', cmc: null, color_identity: [], language: 'English' },
  { name: 'Lightning Bolt', supertype: '', subtypes: ['Instant'], types: ['Red'], rarity: 'common', set_id: 'lea', number: '56', cmc: 1, color_identity: ['Red'], language: 'Japanese', printed_name: '稲妻' },
];

// The query the placeholder suggests must run and match what it reads as.
assert.ok(matches(rows[0], 'is:land color:g set:lea rarity:rare') === false);
assert.ok(matches(rows[0], 'is:land set:lea'), 'placeholder example shape parses');
assert.ok(matches(rows[1], 'lang:ja'), 'language operator resolves by code');
assert.ok(matches(rows[1], '稲妻'), 'bare word hits the printed name');

// Invalid syntax is a named error the UI can show, never a silent no-op.
assert.throws(() => compileQuery('bogus:1'), (e) => e instanceof QuerySyntaxError);

// The collection screen routes queries by this split: data-backed operators
// filter the loaded rows locally; catalog-only operators (otag:, availability:,
// ...) go live to the server, which resolves them on Scryfall and intersects
// with what the user owns. A genuine parse error must NOT read as "catalog" —
// that would route a typo to the API.
assert.strictEqual(classifyQuery('is:land color:g').mode, 'local');
assert.strictEqual(classifyQuery('otag:sneak').mode, 'catalog');
assert.strictEqual(classifyQuery('is:land otag:sneak').mode, 'catalog');
assert.strictEqual(classifyQuery('-(otag:tutor) r:c').mode, 'catalog');
assert.throws(() => classifyQuery('(r:c'), (e) => e instanceof QuerySyntaxError);
assert.throws(() => classifyQuery('name:'), (e) => e instanceof QuerySyntaxError);

// A split-card name's " // " is a separator Scryfall ignores, not an empty
// regex (#206): the full name stays a local name search.
const split = { name: 'Fire // Ice', supertype: '', subtypes: ['Instant'], types: ['Red', 'Blue'], rarity: 'uncommon', set_id: 'mh2', number: '290', cmc: 4, color_identity: ['Red', 'Blue'], language: 'English' };
assert.strictEqual(classifyQuery('Fire // Ice').mode, 'local');
assert.ok(matches(split, 'Fire // Ice'), 'split-card full name matches its card');
assert.ok(!matches(rows[1], 'Fire // Ice'));
assert.strictEqual(toScryfall('Fire // Ice'), 'fire ice');
assert.strictEqual(classifyQuery('fire -//').mode, 'catalog', 'a negated "//" is not dropped');
assert.strictEqual(classifyQuery('/^fire/').mode, 'catalog', 'a real bare regex still parses as one');

console.log('scryfallQuery.test.js: all assertions passed');
