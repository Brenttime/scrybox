// Public contract of shared/scryfallQuery.js (parse / analyze / toScryfall /
// evaluator) beyond the drift pins in scryfallQuery.test.js.
import test from 'node:test';
import assert from 'node:assert/strict';
import {
  QuerySyntaxError, parse, analyze, classifyQuery, compileQuery, matches, toScryfall,
  stripDirectives, walkLeaves, parseColorValue, colorTest, COLOR_BIT,
  resolveRarityTarget, resolveLanguageTarget, resolveColorTarget, rarityIndex,
  LOCAL_OPERATORS, DIRECTIVES, PRINTING_OPERATORS,
} from '../../../shared/scryfallQuery.js';

const bolt = { name: 'Lightning Bolt', printed_name: '稲妻', subtypes: ['Instant'], types: ['Red'], color_identity: ['Red'], rarity: 'common', set_id: 'lea', number: '161', cmc: 1, language: 'Japanese' };
const fireIce = { name: 'Fire // Ice', subtypes: ['Instant'], types: ['Red', 'Blue'], color_identity: ['Red', 'Blue'], rarity: 'uncommon', set_id: 'apc', number: '128', cmc: 4, language: 'English' };
const forest = { name: 'Forest', subtypes: ['Basic', 'Land', 'Forest'], types: [], color_identity: ['Green'], rarity: 'common', set_id: 'lea', number: '0294', cmc: 0, language: 'English' };
const atraxa = { name: 'Atraxa, Grand Unifier', subtypes: ['Legendary', 'Creature', 'Phyrexian', 'Angel'], types: ['White', 'Blue', 'Black', 'Green'], color_identity: ['W', 'U', 'B', 'G'], rarity: 'mythic rare', set_id: 'one', number: '196', cmc: 7, language: 'English' };
const sol = { name: 'Sol Ring', subtypes: ['Artifact'], types: [], color_identity: [], rarity: 'special', set_id: 'c21', number: '263', cmc: null, language: 'English' };
const all = [bolt, fireIce, forest, atraxa, sol];
const hits = (q) => all.filter(compileQuery(q)).map(c => c.name);
const syntaxError = (q, re) => assert.throws(() => parse(q), (e) => e instanceof QuerySyntaxError && e.name === 'QuerySyntaxError' && (!re || re.test(e.message)), q);

test('parse: aliases canonicalise and keep the typed spelling; boolean structure', () => {
  assert.deepEqual(parse('t:land'), { kind: 'op', op: 'type', raw: 't', cmp: ':', value: 'land', quoted: false, regex: false });
  const ast = parse('a (b or c) -d');
  assert.equal(ast.op, 'and');
  assert.equal(ast.terms[1].op, 'or');
  assert.deepEqual(ast.terms[2], { op: 'not', term: { kind: 'name', value: 'd', exact: false, quoted: false } });
  assert.equal(parse('a or b or c').terms.length, 3, 'or chains flatten');
  assert.deepEqual(parse('!"Fire // Ice"'), { kind: 'name', value: 'fire // ice', exact: true, quoted: true });
  const cl = parse('colorless');
  assert.equal(cl.op, 'color'); assert.equal(cl.value, 'c');
  assert.equal(toScryfall('colorless'), 'c:c');
  assert.equal(parse('o:"draw a \\"card\\""').value, 'draw a "card"');
  assert.deepEqual(parse('not:land'), { op: 'not', term: { kind: 'op', op: 'is', raw: 'is', cmp: ':', value: 'land', quoted: false, regex: false } });
  assert.equal(parse('is:foil').op, 'isflag');
});

test('parse: malformed queries are named QuerySyntaxErrors', () => {
  syntaxError('', /Empty query/);
  syntaxError('   ');
  syntaxError('"open', /Unterminated quoted/);
  syntaxError('o:/abc', /Unterminated regular/);
  syntaxError('(a or b', /Unbalanced/);
  syntaxError('a)', /Unbalanced/);
  syntaxError('()', /Empty/);
  syntaxError('- a', /must negate/);
  syntaxError('!', /needs a card name/);
  syntaxError('t:', /needs a value/);
  syntaxError('-or a', /Cannot negate/);
  syntaxError('and a', /both sides/);
  syntaxError('a and', /both sides/);
  syntaxError('c:purple', /Unknown color/);
  syntaxError('mv:abc', /Mana value/);
  syntaxError('t>land', /does not support/);
});

test('analyze: routing mode, operator list and printing sensitivity', () => {
  assert.deepEqual(analyze('t:land c:g').operators, ['type', 'color']);
  assert.equal(analyze('t:land c:g').mode, 'local');
  assert.equal(analyze('bolt unique:prints').mode, 'local', 'directives stay local');
  assert.equal(analyze('o:draw').mode, 'catalog');
  assert.equal(analyze('t:/^leg/').mode, 'catalog', 'regex values go upstream');
  assert.ok(analyze('t:/^leg/').operators.includes('regex'));
  assert.equal(analyze('newkeyword:x').mode, 'catalog', 'unknown keywords defer to Scryfall');
  assert.equal(analyze('set:lea').printing, true);
  assert.equal(analyze('t:land').printing, false);
  assert.deepEqual(classifyQuery('usd<1'), { mode: 'catalog' });
  for (const op of ['name', 'type', 'color', 'identity', 'rarity', 'set', 'number', 'lang', 'mv']) assert.ok(LOCAL_OPERATORS.has(op), op);
  assert.ok(DIRECTIVES.has('unique') && DIRECTIVES.has('order'));
  assert.ok(PRINTING_OPERATORS.has('set') && !PRINTING_OPERATORS.has('type'));
});

test('compileQuery refuses catalog-only queries instead of silently matching nothing', () => {
  assert.throws(() => compileQuery('o:draw'), (e) => e instanceof QuerySyntaxError && /oracle/.test(e.message));
});

test('evaluator: names (substring, exact, split faces, printed name)', () => {
  assert.deepEqual(hits('bolt'), ['Lightning Bolt']);
  assert.deepEqual(hits('!lightning'), [], 'exact needs a whole name or face');
  assert.deepEqual(hits('!ice'), ['Fire // Ice'], 'either face of a split card');
  assert.deepEqual(hits('!fire'), ['Fire // Ice']);
  assert.deepEqual(hits('!"fire // ice"'), ['Fire // Ice']);
  assert.deepEqual(hits('稲妻'), ['Lightning Bolt']);
  assert.equal(hits('name!=bolt').includes('Lightning Bolt'), false);
});

test('evaluator: types, is: type words, colors and identity', () => {
  assert.deepEqual(hits('is:basic-land'), ['Forest']);
  assert.deepEqual(hits('is:legendary t:creature'), ['Atraxa, Grand Unifier']);
  assert.deepEqual(hits('-is:land t:instant'), ['Lightning Bolt', 'Fire // Ice']);
  assert.deepEqual(hits('c:r'), ['Lightning Bolt', 'Fire // Ice'], 'c: means includes');
  assert.deepEqual(hits('c=r'), ['Lightning Bolt']);
  assert.deepEqual(hits('c:izzet'), ['Fire // Ice']);
  assert.deepEqual(hits('c:m'), ['Fire // Ice', 'Atraxa, Grand Unifier']);
  assert.deepEqual(hits('c:c'), ['Forest', 'Sol Ring']);
  assert.deepEqual(hits('c>=3'), ['Atraxa, Grand Unifier']);
  assert.deepEqual(hits('id:ur'), ['Lightning Bolt', 'Fire // Ice', 'Sol Ring'], 'id: means fits within');
  assert.deepEqual(hits('id:c'), ['Sol Ring']);
  assert.deepEqual(hits('id:wubg'), ['Forest', 'Atraxa, Grand Unifier', 'Sol Ring']);
});

test('evaluator: rarity, set, number, language and mana value', () => {
  assert.deepEqual(hits('r:m'), ['Atraxa, Grand Unifier'], 'two-word stored rarity');
  assert.deepEqual(hits('r>=rare'), ['Atraxa, Grand Unifier', 'Sol Ring'], 'special ranks above rare');
  assert.deepEqual(hits('r<uncommon'), ['Lightning Bolt', 'Forest']);
  assert.deepEqual(hits('set:LEA'), ['Lightning Bolt', 'Forest']);
  assert.deepEqual(hits('cn:294'), ['Forest'], 'padded numbers compare numerically');
  assert.deepEqual(hits('cn>200 set:lea'), ['Forest']);
  assert.deepEqual(hits('lang:japanese'), ['Lightning Bolt']);
  assert.equal(hits('lang:any').length, all.length);
  assert.equal(hits('lang!=ja').includes('Lightning Bolt'), false);
  assert.deepEqual(hits('mv>=4'), ['Fire // Ice', 'Atraxa, Grand Unifier']);
  assert.deepEqual(hits('cmc:even'), ['Fire // Ice', 'Forest']);
  assert.deepEqual(hits('mv:odd'), ['Lightning Bolt', 'Atraxa, Grand Unifier']);
  assert.equal(matches(sol, 'mv=0'), false, 'unknown mana value never matches');
  assert.equal(matches(bolt, 'bolt order:name'), true, 'directives do not filter');
});

test('evaluator: implicit and binds tighter than or; parentheses and negated groups', () => {
  assert.deepEqual(hits('t:instant c:u or t:land'), ['Fire // Ice', 'Forest']);
  assert.deepEqual(hits('t:instant (c:u or set:lea)'), ['Lightning Bolt', 'Fire // Ice']);
  assert.deepEqual(hits('set:lea and -(t:land or c:u)'), ['Lightning Bolt']);
  assert.deepEqual(hits('-t:instant -t:land'), ['Atraxa, Grand Unifier', 'Sol Ring']);
});

test('toScryfall: re-serialises with typed keywords, quotes and grouping', () => {
  assert.equal(toScryfall('t:land c:g'), 't:land c:g');
  assert.equal(toScryfall('is:basic-land'), 't:"basic land"', 'Scrybox is:<type> becomes t:');
  assert.equal(toScryfall('a (b or c) -(d e)'), 'a (b or c) -(d e)');
  assert.equal(toScryfall('o:"draw a card"'), 'o:"draw a card"');
  assert.equal(toScryfall('!"Fire // Ice"'), '!"fire // ice"');
  assert.equal(toScryfall('o:/^tap/'), 'o:/^tap/');
  assert.equal(toScryfall('-is:land'), '-t:land');
  assert.equal(toScryfall(parse('usd<1 or eur<1')), 'usd<1 or eur<1', 'accepts an AST');
  for (const q of ['t:land c:g', 'a (b or c) -(d e)', 'o:"draw a card" -f:modern', 'id<=esper r>rare']) {
    assert.equal(toScryfall(toScryfall(q)), toScryfall(q), `stable round trip: ${q}`);
  }
});

test('stripDirectives drops display terms and collapses what is left', () => {
  assert.deepEqual(stripDirectives(parse('bolt unique:prints')), parse('bolt'));
  assert.equal(stripDirectives(parse('unique:prints order:name')), null);
  assert.deepEqual(stripDirectives(parse('-(unique:art t:land)')), { op: 'not', term: parse('t:land') });
  assert.equal(stripDirectives(parse('-unique:art')), null);
});

test('walkLeaves visits every leaf in order, through not/and/or', () => {
  const seen = [];
  walkLeaves(parse('a (t:land or -c:g) !x'), (n) => seen.push(n.kind === 'name' ? n.value : n.op));
  assert.deepEqual(seen, ['a', 'type', 'color', 'x']);
});

test('colour and rarity helpers', () => {
  assert.deepEqual(parseColorValue('Esper'), { kind: 'mask', mask: COLOR_BIT.w | COLOR_BIT.u | COLOR_BIT.b });
  assert.deepEqual(parseColorValue('2'), { kind: 'count', n: 2 });
  assert.deepEqual(parseColorValue('multicolor'), { kind: 'multi' });
  assert.deepEqual(parseColorValue('colorless'), { kind: 'mask', mask: 0 });
  const wu = COLOR_BIT.w | COLOR_BIT.u;
  assert.equal(colorTest(wu, { kind: 'mask', mask: COLOR_BIT.w }, ':', '>='), true);
  assert.equal(colorTest(wu, { kind: 'mask', mask: COLOR_BIT.w }, ':', '<='), false);
  assert.equal(colorTest(wu, { kind: 'mask', mask: wu }, '>', '>='), false);
  assert.equal(colorTest(wu, { kind: 'multi' }, '!=', '>='), false);
  assert.equal(colorTest(0, { kind: 'count', n: 0 }, ':', '>='), true);
  assert.equal(resolveRarityTarget(' M '), 'mythic');
  assert.equal(resolveRarityTarget('rare'), 'rare');
  assert.ok(rarityIndex('special') > rarityIndex('rare') && rarityIndex('mythic') > rarityIndex('special'));
  assert.equal(rarityIndex('nope'), -1);
  assert.equal(resolveLanguageTarget('JA'), 'Japanese');
  assert.equal(resolveLanguageTarget('japanese'), 'Japanese');
  assert.equal(resolveLanguageTarget('klingon'), null);
  assert.equal(resolveColorTarget('c'), 'colorless');
  assert.equal(resolveColorTarget('U'), 'blue');
});
