"""Regression checks for a replay log, including the known unsafe case.
Run python check_bfz_macro.py all.json on the audited inputs. Passing means
we reproduced the experiment; it is NOT a release gate or safety claim.
"""
import json, sys, unittest
from collections import Counter

with open(sys.argv.pop(1)) as f:
    rows = json.load(f)
held = [r for r in rows if r['group'] in ('new-color', 'new-art')]


class ReplayContract(unittest.TestCase):
    def test_split_is_paired(self):
        groups = {}
        for r in rows:
            if r['group'] == 'controls':
                continue
            key = int(r['key'].rstrip('a'))
            self.assertEqual(groups.setdefault(key, r['group']), r['group'])
        self.assertEqual(Counter(groups.values()), {'dev': 2, 'new-art': 8, 'new-color': 15})
        self.assertEqual({k for k,v in groups.items() if v == 'dev'}, {250,255})

    def test_reference_and_phone_proofs(self):
        s = [r for r in held if r['kind'] == 'reference' or r['kind'].startswith('phone-w')]
        self.assertEqual(len(s), 598)
        self.assertEqual({r['got'] for r in s}, {None, 'regular', 'full'})
        for r in s:
            if r['got']:
                self.assertEqual(r['got'], r['expected'])
                ev = r['evidence']; self.assertTrue(ev['header'])
                for key in (('crown','low_wings') if r['got']=='full' else ('mana','box')):
                    self.assertTrue(ev[key])

    def test_negative_controls_are_exercised(self):
        for prefix,n in [('mix-',276),('pile-',138),('reboxed-',184)]:
            s = [r for r in held if r['kind'].startswith(prefix)]
            self.assertEqual(len(s),n); self.assertTrue(all(r['got'] is None for r in s))
        s = [r for r in rows if r['kind'].startswith('nonland')]
        self.assertEqual(len(s),44); self.assertTrue(all(r['got'] is None for r in s))

    def test_known_stale_layout_is_not_proof_of_active_card(self):
        s = [r for r in held if r['kind'].startswith('swap-stale')]
        self.assertEqual(len(s),460)
        bad = [r for r in s if r['got']]
        self.assertTrue(bad, 'Counterexample no longer reproduced: audit before interpreting results')
        for r in bad:
            self.assertEqual((r['kind'],r['got'],r['key'].endswith('a')), ('swap-stale-189','regular',True))

if __name__=='__main__': unittest.main()
