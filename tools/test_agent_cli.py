#!/usr/bin/env python3
"""Unit and smoke tests for bin/agent-cli. No network, no cargo. Run from the repo root."""
import importlib.machinery
import importlib.util
import json
import subprocess
import sys
import unittest
from pathlib import Path

sys.dont_write_bytecode = True
ROOT = Path(__file__).resolve().parent.parent
TOOL = ROOT / 'bin' / 'agent-cli'
_loader = importlib.machinery.SourceFileLoader('agent_cli', str(TOOL))
_spec = importlib.util.spec_from_loader('agent_cli', _loader)
cli = importlib.util.module_from_spec(_spec)
_loader.exec_module(cli)

RUST = r'''//! fn in_doc() {}
use std::fmt;

/// Doc for BATCH.
pub const BATCH: u64 = 500;
const LOOKUP: [u8; 3] = [1, 2, 3];

pub struct Tuple(u8, [u8; 4]);

pub struct Scanner {
    /// fn field_doc() {}
    pub peers: Vec<u8>,
}

impl<T: fmt::Debug> From<T> for Scanner {
    fn from(_t: T) -> Self {
        Scanner { peers: vec![] }
    }
}

impl Scanner {
    /// Braces in strings must not count.
    pub fn tricky(&self) -> &'static str {
        let _c = '{';
        let _d = '\'';
        let _l: &'static str = "}}}";
        let _r = r#"}"}"#;
        /* } /* nested } */ */
        "done" // }
    }

    pub(crate) async fn later(
        &self,
        a: u8,
    ) -> u8 {
        fn inner() -> u8 { 1 }
        a + inner()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn hidden() {}
}
'''

CPP = r'''#include <x.h>
namespace llmq {
class CThing {
public:
    SERIALIZE_METHODS(CThing, obj)
    {
        READWRITE(obj.a);
    }
    int a;
    int Get() const;
};

    void DoWork(int x)
    {
        if (x) { const char* s = "}"; }
    }
} // namespace llmq
'''

MD = '''# Top

text

## Part A

```
# not a heading
```

## Part B

### Deep

end
'''


class Scan(unittest.TestCase):
    def setUp(self):
        self.items = {i['name']: i for i in cli.rust_items(RUST)}

    def test_finds_items_not_comment_text(self):
        for gone in ('in_doc', 'field_doc', 'inner'):
            self.assertNotIn(gone, self.items)
        for name in ('BATCH', 'LOOKUP', 'Tuple', 'Scanner', 'tricky', 'later'):
            self.assertIn(name, self.items)

    def test_braces_in_literals_do_not_shift_ends(self):
        lines = RUST.split('\n')
        t = self.items['tricky']
        self.assertEqual(lines[t['end'] - 1].strip(), '}')
        self.assertEqual(lines[t['end'] - 2].strip(), '"done" // }')

    def test_signature_with_array_ends_at_semicolon(self):
        for name in ('LOOKUP', 'Tuple'):
            i = self.items[name]
            self.assertEqual(i['start'], i['end'], name)

    def test_impl_names_and_nesting(self):
        names = [i['name'] for i in cli.rust_items(RUST) if i['kind'] == 'impl']
        self.assertEqual(names, ['From<T> for Scanner', 'Scanner'])
        self.assertEqual(self.items['tricky']['parent'], 'Scanner')
        self.assertEqual(self.items['tricky']['depth'], 1)

    def test_test_module_is_marked(self):
        self.assertTrue(self.items['hidden']['test'])
        self.assertFalse(self.items['tricky']['test'])

    def test_owner_lookup(self):
        items = cli.rust_items(RUST)
        hits = cli.find_items(items, 'Scanner::tricky')
        self.assertEqual([h['name'] for h in hits], ['tricky'])

    def test_section_number_is_a_heading_not_an_owner(self):
        items = cli.md_items('# Plan\n\n## 5.8 Wallet discovery\n\ntext\n')
        self.assertEqual([h['name'] for h in cli.find_items(items, '5.8')], ['5.8 Wallet discovery'])

    def test_doc_start_includes_docs(self):
        lines = RUST.split('\n')
        i = self.items['BATCH']
        self.assertEqual(lines[cli.doc_start(lines, i['start']) - 1], '/// Doc for BATCH.')

    def test_signature_keeps_a_use_list(self):
        t = cli.Text('pub use a::{\n    B,\n    C,\n};\n', 'rust')
        self.assertEqual(cli.signature(t, 1, ';'), 'pub use a::{ B, C, }')

    def test_signature_keeps_array_types(self):
        src = 'pub fn sha256(data: &[u8]) -> [u8; 32] {\n}\npub struct Hash256([u8; 32]);\npub fn v(pk: &[u8; 48], m: [u8; 96]) -> bool { true }\n'
        t = cli.Text(src, 'rust')
        self.assertEqual(cli.signature(t, 1), 'pub fn sha256(data: &[u8]) -> [u8; 32]')
        self.assertEqual(cli.signature(t, 3), 'pub struct Hash256([u8; 32])')
        self.assertEqual(cli.signature(t, 4), 'pub fn v(pk: &[u8; 48], m: [u8; 96]) -> bool')

    def test_python_items(self):
        src = 'X = 1\n\n@dec\ndef f():\n    pass\n\nclass C:\n    def m(self):\n        return 1\n'
        names = {i['name']: i for i in cli.py_items(src)}
        self.assertEqual(names['f']['start'], 3)
        self.assertEqual(names['m']['parent'], 'C')
        self.assertEqual(names['X']['kind'], 'const')

    def test_markdown_ignores_fences_and_nests_ranges(self):
        items = {i['name']: i for i in cli.md_items(MD)}
        self.assertNotIn('not a heading', items)
        self.assertEqual(items['Part B']['end'], len(MD.split('\n')))
        self.assertLess(items['Part A']['end'], items['Part B']['start'])

    def test_cpp_items(self):
        items = {i['name']: i for i in cli.cpp_items(CPP)}
        self.assertEqual(items['CThing']['kind'], 'class')
        self.assertIn('SERIALIZE_METHODS', items)
        self.assertEqual(CPP.split('\n')[items['DoWork']['end'] - 1].strip(), '}')
        self.assertNotIn('Get', items)


class Vectors(unittest.TestCase):
    J = {'source': 'x', 'entries': [{'height': 5, 'hash': 'aa' * 80}, {'height': 6, 'hash': 'bb'}], 'meta': {'a': [1, 2]}}

    def test_by_index_field_and_path(self):
        self.assertEqual(cli.pick_vector(self.J, '1')[1]['height'], 6)
        self.assertEqual(cli.pick_vector(self.J, 'bb')[1]['height'], 6)
        self.assertEqual(cli.pick_vector(self.J, 'meta.a.1')[1], 2)

    def test_missing_id_is_an_error(self):
        with self.assertRaises(cli.Fail):
            cli.pick_vector(self.J, 'nope.nope')

    def test_shrink_abbreviates_but_full_does_not(self):
        e = self.J['entries'][0]
        self.assertIn('160 chars', cli.shrink(e)['hash'])
        self.assertEqual(cli.shrink(e, True), e)
        self.assertEqual(len(cli.shrink(list(range(9)))), 5)


class Cargo(unittest.TestCase):
    OUT = '''warning: rl-ghostrider@0.0.0: In file included from foo.c
crates/rl-ghostrider/src/ffi.rs:1:2: warning: noisy
crates/rl-spv/src/a.rs:10:5: error[E0308]: mismatched types
crates/rl-spv/src/a.rs:10:5: error[E0308]: mismatched types
crates/rl-spv/src/b.rs:3:1: warning: unused import
error: could not compile `rl-spv` (lib) due to 1 previous error
error: aborting due to 1 previous error
'''
    TEST = '''running 3 tests
test a ... ok
test b ... FAILED

failures:

---- b stdout ----
some noise

thread 'b' panicked at crates/x.rs:4:9:
assertion failed: x
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace


failures:
    b

test result: FAILED. 2 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.25s
'''

    def test_diagnostics_drop_noise_and_duplicates(self):
        found = cli.diagnostics(self.OUT)
        self.assertEqual([d['level'] for d in found], ['error', 'warning', 'error'])
        self.assertEqual(found[0]['code'], 'E0308')

    def test_parse_tests(self):
        r = cli.parse_tests(self.TEST)
        self.assertEqual((r['passed'], r['failed'], r['ignored']), (2, 1, 1))
        self.assertEqual(r['failures'][0]['name'], 'b')
        self.assertTrue(any('assertion failed' in w for w in r['failures'][0]['why']))
        self.assertFalse(any('BACKTRACE' in w for w in r['failures'][0]['why']))

    def test_no_result_line_means_it_did_not_run(self):
        self.assertFalse(cli.parse_tests('error: could not compile')['ran'])


class Smoke(unittest.TestCase):
    def run_cli(self, *args, code=0):
        p = subprocess.run([sys.executable, '-I', str(TOOL)] + list(args), cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        self.assertEqual(p.returncode, code, p.stderr)
        return p.stdout

    def test_every_command_has_help(self):
        for c in ('outline', 'show', 'where', 'api', 'vector', 'test', 'check', 'state', 'nodelog', 'card', 'core'):
            self.assertIn('usage:', self.run_cli(c, '--help'))

    def test_outline_and_json(self):
        self.assertIn('class Smoke', self.run_cli('outline', 'tools/test_agent_cli.py'))
        data = json.loads(self.run_cli('outline', 'AGENTS.md', '--json'))
        self.assertTrue(data['items'])

    def test_where_finds_a_rust_symbol(self):
        self.assertIn('crates/', self.run_cli('where', 'Hash256'))

    def test_missing_file_is_exit_2(self):
        self.run_cli('outline', 'no_such_file.rs', code=2)

    def test_vector_shape_then_one_entry(self):
        out = self.run_cli('vector', 'bloom_vectors.json')
        self.assertIn('entry keys', out)
        self.assertIn('[0]', self.run_cli('vector', 'bloom_vectors.json', '0'))

    @unittest.skipUnless(cli.CORE.joinpath('src').is_dir(), 'no Core oracle')
    def test_core_grep_finds_a_file_directly_under_src(self):
        self.assertIn('src/net_processing.cpp:', self.run_cli('core', 'grep', r'inv\.type == MSG_CLSIG', 'net_processing.cpp'))
        self.assertIn('src/llmq/', self.run_cli('core', 'grep', 'SelectQuorumForSigning', 'quorums_signing.cpp'))

    def test_vector_output_stays_small(self):
        out = self.run_cli('vector', 'checkpoint_0061900.json', '100')
        self.assertLess(len(out), 1500)


if __name__ == '__main__':
    unittest.main(verbosity=1)
