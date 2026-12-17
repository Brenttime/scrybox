import assert from 'node:assert/strict';
import {
  canPairAsCommanders, copyLimit, deckSizeState, entryIssues, groupKeyFor, isBasicLand, isCommanderEligible, isSingletonFormat, toDecklistText,
  totalCopies,
} from './deckPlanningRules.js';

assert.equal(isSingletonFormat('Commander / EDH'), true);
assert.equal(isSingletonFormat('Standard'), false);

assert.equal(copyLimit('Commander / EDH'), 1);
assert.equal(copyLimit('Modern'), 4);

assert.equal(isBasicLand({ subtypes: ['Basic', 'Land'] }), true);
assert.equal(isBasicLand({ subtypes: ['Land'] }), false, 'a nonbasic land is not exempt from copy limits');
assert.equal(isBasicLand({ subtypes: ['Creature'] }), false);

assert.deepEqual(
  entryIssues({ card: { subtypes: ['Instant'] }, qty: 5 }, 'Modern', null),
  [{ level: 'illegal', code: 'tooManyCopies', limit: 4 }],
);
assert.deepEqual(
  entryIssues({ card: { subtypes: ['Basic', 'Land'] }, qty: 20 }, 'Modern', null),
  [],
  'basic lands are exempt from the copy limit',
);
assert.deepEqual(
  entryIssues({ card: { subtypes: ['Instant'] }, qty: 1 }, 'Modern', { modern: 'banned' }),
  [{ level: 'illegal', code: 'banned' }],
);
assert.deepEqual(
  entryIssues({ card: { subtypes: ['Instant'] }, qty: 2 }, 'Vintage', { vintage: 'restricted' }),
  [{ level: 'illegal', code: 'restricted' }],
);
assert.deepEqual(
  entryIssues({ card: { subtypes: ['Instant'] }, qty: 1 }, 'Vintage', { vintage: 'restricted' }),
  [],
  'exactly one copy of a restricted card is fine',
);
assert.deepEqual(
  entryIssues({ card: { subtypes: ['Instant'] }, qty: 1 }, 'Modern', null),
  [],
  'no legalities loaded yet must not falsely flag a card',
);

assert.equal(totalCopies([{ qty: 2 }, { qty: 3 }]), 5, 'copies, not unique rows');

assert.deepEqual(deckSizeState('Modern', 40), { state: 'warning', code: 'belowMinimum', count: 40, missing: 20 });
assert.deepEqual(deckSizeState('Modern', 75), { state: 'valid', code: 'minimumMet', count: 75 });
assert.deepEqual(deckSizeState('Commander / EDH', 100), { state: 'valid', code: 'commanderComplete', count: 100 });
assert.deepEqual(deckSizeState('Commander / EDH', 99), { state: 'warning', code: 'commanderUnder', count: 99, missing: 1 });
assert.deepEqual(deckSizeState('Commander / EDH', 101), { state: 'illegal', code: 'commanderOver', count: 101 });

assert.equal(groupKeyFor({ subtypes: ['Legendary', 'Artifact', 'Creature', 'Golem'] }), 'Creature', 'an artifact creature groups as a Creature');
assert.equal(groupKeyFor({ subtypes: ['Basic', 'Land', 'Forest'] }), 'Land');
assert.equal(groupKeyFor({ subtypes: ['Planeswalker'] }), 'Other');

assert.equal(
  toDecklistText([{ card: { name: 'Lightning Bolt' }, qty: 4 }, { card: { name: 'Forest' }, qty: 10 }]),
  '4 Lightning Bolt\n10 Forest',
);

assert.equal(isCommanderEligible({ subtypes: ['Legendary', 'Creature', 'Dragon'] }), true);
assert.equal(isCommanderEligible({ subtypes: ['Creature', 'Dragon'] }), false, 'not Legendary');
assert.equal(isCommanderEligible({ subtypes: ['Legendary', 'Sorcery'] }), false, 'Legendary but not a Creature');
assert.equal(isCommanderEligible({ subtypes: ['Legendary', 'Enchantment', 'Background'] }), true, 'Backgrounds occupy a command-zone slot too');
assert.equal(
  isCommanderEligible({ subtypes: ['Legendary', 'Planeswalker'], oracle_text: 'This planeswalker can be your commander.' }),
  true,
  'explicit "can be your commander" text',
);
assert.equal(isCommanderEligible({ subtypes: ['Legendary', 'Planeswalker'], oracle_text: 'No commander text here.' }), false);

// canPairAsCommanders — a second commander needs a real rules reason.
const partnerA = { name: 'Lae’zel', oracle_text: 'Partner (You can have two commanders if both have partner.)' };
const partnerB = { name: 'Astarion', oracle_text: 'Partner' };
const plainLegendary = { name: 'Some Legend', oracle_text: '' };
assert.equal(canPairAsCommanders(partnerA, partnerB), true, 'two plain-Partner cards pair with each other');
assert.equal(canPairAsCommanders(partnerA, plainLegendary), false, 'Partner does not pair with a non-Partner card');

const namedA = { name: 'Ikra Shidiqi, the Usurper', oracle_text: 'Partner with Tana, the Bloodsower' };
const namedB = { name: 'Tana, the Bloodsower', oracle_text: 'Partner with Ikra Shidiqi, the Usurper' };
const namedWrong = { name: 'Some Other Legend', oracle_text: '' };
assert.equal(canPairAsCommanders(namedA, namedB), true, '"Partner with" pairs naming each other');
assert.equal(canPairAsCommanders(namedA, namedWrong), false, '"Partner with" must name the other card specifically');

const choosesBg = { name: 'Tiana, Ship’s Caretaker', oracle_text: 'Choose a Background.' };
const background = { name: 'Haunted One', subtypes: ['Legendary', 'Enchantment', 'Background'], oracle_text: '' };
assert.equal(canPairAsCommanders(choosesBg, background), true, 'Choose a Background pairs with a Background card');
assert.equal(canPairAsCommanders(background, choosesBg), true, 'order does not matter');
assert.equal(canPairAsCommanders(choosesBg, plainLegendary), false, 'Choose a Background does not pair with a non-Background');
assert.equal(canPairAsCommanders(plainLegendary, plainLegendary), false, 'a card cannot pair with itself');

const friendsA = { name: 'Rowan Kenrith', oracle_text: 'Friends forever (You can have two commanders if both have friends forever.)' };
const friendsB = { name: 'Will Kenrith', oracle_text: 'Friends forever' };
assert.equal(canPairAsCommanders(friendsA, friendsB), true, 'two Friends-forever cards pair with each other');
assert.equal(canPairAsCommanders(friendsA, partnerA), false, 'Friends forever is a separate keyword from Partner — they do not cross-pair');
