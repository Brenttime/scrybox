// The format options Create Deck (DeckProfileFields) offers — pulled out to
// its own module (rather than exported from that component file) so Deck
// Planning can import the exact same list without a fast-refresh warning on
// a component file exporting a non-component value, and without keeping a
// second hardcoded list that could drift out of sync.
export const MTG_FORMATS = ['Commander / EDH', 'Standard', 'Modern', 'Pioneer', 'Legacy', 'Vintage', 'Pauper'];
