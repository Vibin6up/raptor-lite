#!/usr/bin/env python3
"""Unit and smoke tests for bin/agent-cli. No network, no cargo. Run from the repo root."""
import importlib.machinery
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile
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


class Slint(unittest.TestCase):
    """The pinned Slint reference, on a temp fixture tree. No network."""
    V = '9.9.9'

    @staticmethod
    def git(d, *args):
        subprocess.run(['git', '-C', str(d)] + list(args), stdout=subprocess.PIPE, stderr=subprocess.STDOUT, check=True)

    def git_commit(self, d, msg):
        self.git(d, 'add', '-A')
        self.git(d, '-c', 'user.name=fixture', '-c', 'user.email=fixture@example.test', 'commit', '-qm', msg)

    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix='agent-cli-slint-'))
        self.docs = self.tmp / 'slint-src'
        content = self.docs / 'docs' / 'astro' / 'src' / 'content' / 'docs' / 'reference' / 'elements'
        content.mkdir(parents=True)
        (self.docs / 'AGENTS.md').write_text('# For Slint contributors\n\nrootagent marker\n')
        (self.docs / 'CLAUDE.md').write_text('rootclaude marker\n')
        (content / 'text.mdx').write_text('---\ntitle: Text\n---\n\n# Text element\n\n## Attributes\n\npinmarker docs\n')
        reg = self.tmp / 'registry' / 'index.crates.io-fixture'
        (reg / f'slint-{self.V}').mkdir(parents=True)
        (reg / f'slint-{self.V}' / 'lib.rs').write_text('pinmarker api\n')
        (reg / f'slint-{self.V}' / 'Cargo.lock').write_text('pinmarker must-not-match\n')
        (reg / f'i-slint-compiler-{self.V}' / 'widgets').mkdir(parents=True)
        (reg / f'i-slint-compiler-{self.V}' / 'widgets' / 'button.slint').write_text('export component Button {\n    pinmarker widgets\n}\n')
        (reg / f'i-slint-backend-testing-{self.V}').mkdir(parents=True)
        (reg / f'i-slint-backend-testing-{self.V}' / 'lib.rs').write_text('pinmarker testing\n')
        self.repo = self.tmp / 'repo'
        self.repo.mkdir()
        (self.repo / 'Cargo.toml').write_text(f'slint = "={self.V}"\n')
        self.git(self.docs, 'init', '-q')
        self.git_commit(self.docs, 'fixture')
        self.git(self.docs, 'tag', f'v{self.V}')
        self.git(self.repo, 'init', '-q')
        self.git_commit(self.repo, 'fixture')

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def run_cli(self, *args, code=0, slint_src=None):
        env = dict(os.environ, RL_SLINT_REGISTRY=str(self.tmp / 'registry'),
                   RL_SLINT_SRC=str(slint_src if slint_src is not None else self.docs))
        p = subprocess.run([sys.executable, '-I', str(TOOL)] + list(args), cwd=self.repo, env=env,
                           stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        self.assertEqual(p.returncode, code, p.stderr)
        return p.stdout, p.stderr

    def test_grep_hits_every_source(self):
        out, _ = self.run_cli('slint', 'grep', 'pinmarker')
        for label in ('docs:', 'api:', 'widgets:', 'testing:'):
            self.assertEqual(out.count(label + ' '), 1, (label, out))
        self.assertNotIn('must-not-match', out)

    def test_grep_source_and_suffix_filters(self):
        out, _ = self.run_cli('slint', 'grep', 'pinmarker', 'widgets')
        self.assertIn('widgets:', out)
        self.assertNotIn('docs:', out)
        self.assertNotIn('api:', out)
        out, _ = self.run_cli('slint', 'grep', 'pinmarker', '.mdx')
        self.assertIn('docs:', out)
        self.assertNotIn('api:', out)
        self.assertNotIn('widgets:', out)

    def test_show_by_heading_item_and_outline(self):
        out, _ = self.run_cli('slint', 'show', 'reference/elements/text.mdx', 'Attributes')
        self.assertIn('## Attributes', out)
        self.assertIn('pinmarker docs', out)
        out, _ = self.run_cli('slint', 'outline', 'reference/elements/text.mdx')
        self.assertIn('h2 Attributes', out)
        out, _ = self.run_cli('slint', 'show', 'button.slint', 'Button')
        self.assertIn('export component Button', out)
        self.run_cli('slint', 'show', 'no_such_file.mdx', 'x', code=2)

    def test_version_refusal(self):
        (self.docs / 'extra.txt').write_text('x\n')
        self.git_commit(self.docs, 'drift')
        self.git(self.docs, 'tag', 'v8.8.8')
        _, err = self.run_cli('slint', 'grep', 'pinmarker', code=2)
        self.assertIn(f'pinned v{self.V}', err)
        self.assertIn('Claude fetches it', err)

    def test_missing_reference_is_one_fail_line(self):
        _, err = self.run_cli('slint', 'grep', 'pinmarker', code=2, slint_src=self.tmp / 'absent')
        self.assertIn('absent', err)
        self.assertIn('Claude fetches it', err)

    def test_root_agents_md_is_never_searched(self):
        out, _ = self.run_cli('slint', 'grep', 'rootagent', code=1)
        self.assertEqual(out.strip(), 'no match')
        out, _ = self.run_cli('slint', 'grep', 'rootclaude', code=1)
        self.assertEqual(out.strip(), 'no match')

    def test_slint_items_are_top_level_declarations(self):
        src = 'import std-widgets::*;\nexport component Main inherits Window {\n    callback pressed;\n}\nexport struct Palette {\n    color primary;\n}\n'
        items = cli.slint_items(src)
        self.assertEqual([(i['kind'], i['name']) for i in items], [('component', 'Main'), ('struct', 'Palette')])
        self.assertEqual((items[0]['start'], items[0]['end']), (2, 4))


class Smoke(unittest.TestCase):
    def run_cli(self, *args, code=0):
        p = subprocess.run([sys.executable, '-I', str(TOOL)] + list(args), cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        self.assertEqual(p.returncode, code, p.stderr)
        return p.stdout

    def test_every_command_has_help(self):
        for c in ('outline', 'show', 'where', 'api', 'vector', 'test', 'check', 'state', 'nodelog', 'card', 'core', 'slint'):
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
