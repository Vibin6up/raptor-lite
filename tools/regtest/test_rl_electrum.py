#!/usr/bin/env python3
"""test_rl_electrum.py — P6-X85: offline tests for the regtest Electrum server.

No node and no network beyond one loopback socket: the pure helpers (Merkle
branch/root, scripthash, status, values) and the method replies on a small
hand-built chain with a mempool. Run with `python3 -B` (the gate's
`.cards/P6-X85.accept`): the import must not leave a __pycache__ in the tree.
"""

import contextlib
import io
import json
import os
import socket
import sys
import threading
import unittest
from decimal import Decimal

sys.dont_write_bytecode = True
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import rl_electrum as E  # noqa: E402


def naive_root(hashes):
    level = list(hashes)
    while len(level) > 1:
        if len(level) & 1:
            level.append(level[-1])
        level = [E.sha256d(level[i] + level[i + 1]) for i in range(0, len(level), 2)]
    return level[0]


def p2pkh(n):
    return "76a914" + ("%02x" % n) * 20 + "88ac"


S_A, S_B, S_C = p2pkh(0xA1), p2pkh(0xB2), p2pkh(0xC3)
SH_A, SH_B, SH_C = (E.script_hash(s) for s in (S_A, S_B, S_C))


def txid(n):
    return ("%02x" % n) * 32


def vout(n, script, sat):
    return {"n": n, "valueSat": sat, "scriptPubKey": {"hex": script}}


def tx(t, vins, vouts):
    return {"txid": t, "hex": "0100" + t[:8], "vin": vins, "vout": vouts}


C0, C1, T1, T2, M1, M2 = (txid(n) for n in (0x10, 0x11, 0x21, 0x22, 0x31, 0x32))


def build_index():
    """Genesis (C0 pays A), block 1 (C1 pays B; T1 spends C0 -> B + A; T2 pays C),
    mempool M1 (spends T1:0, confirmed parent -> C) and M2 (spends M1:0 -> A)."""
    ix = E.Index(rpc=None)
    blocks = [
        [tx(C0, [{"coinbase": "00"}], [vout(0, S_A, 5_000_000_000)])],
        [
            tx(C1, [{"coinbase": "01"}], [vout(0, S_B, 5_000_000_000)]),
            tx(T1, [{"txid": C0, "vout": 0}], [vout(0, S_B, 3_000_000_000), vout(1, S_A, 1_990_000_000)]),
            tx(T2, [{"coinbase": "02"}], [vout(0, S_C, 10_000)]),
        ],
    ]
    prev = "00" * 32
    for height, txs in enumerate(blocks):
        root = E.hash_to_hex(naive_root([E.hex_to_hash(t["txid"]) for t in txs]))
        header = "04000000" + E.hex_to_hash(prev).hex() + E.hex_to_hash(root).hex() + "00" * 12
        bh = E.header_hash(header)
        block = {"tx": txs, "merkleroot": root}
        if height:
            block["previousblockhash"] = prev
        ix.add_block(height, bh, block, header)
        prev = bh
    ix.mempool = {
        M1: tx(M1, [{"txid": T1, "vout": 0}], [vout(0, S_C, 2_999_990_000)]),
        M2: tx(M2, [{"txid": M1, "vout": 0}], [vout(0, S_A, 2_999_980_000)]),
    }
    ix.rebuild_mempool_overlay()
    return ix


class FakeRpc:
    """node0 at the index's own tip, with the index's own mempool."""

    def __init__(self, ix):
        self.ix = ix

    def call(self, method, *params):
        if method == "getblockcount":
            return self.ix.tip()
        if method == "getblockhash":
            return self.ix.hashes[params[0]]
        if method == "getrawmempool":
            return list(self.ix.mempool)
        raise E.RpcError(method)

    def batch(self, calls, allow_errors=False):
        raise E.RpcError("no batch calls expected")


def app_with(ix):
    app = E.App(rpc=None)
    ix.rpc = FakeRpc(ix)
    app.index = ix
    return app


class Helpers(unittest.TestCase):
    def test_scripthash_matches_the_protocol_docs_vector(self):
        # Electrum protocol docs: P2PKH 1A1zP1eP5QGefi2DMPTfTL5SLmv7DivfNa.
        self.assertEqual(
            E.script_hash("76a91462e907b15cbf27d5425399ebf6f0fb50ebb88f1888ac"),
            "8b01df4e368ea28f8dc0423bcf7a4923e3a12d307c875e47a0cfbf90b5c39161",
        )

    def test_merkle_branch_folds_to_the_root_for_every_size_and_position(self):
        for size in range(1, 10):
            hashes = [E.sha256(bytes([size, i])) for i in range(size)]
            want = naive_root(hashes)
            for pos in range(size):
                branch, root = E.merkle_branch_and_root(hashes, pos)
                self.assertEqual(root, want)
                self.assertEqual(E.fold_branch(hashes[pos], branch, pos), want)
        self.assertEqual(E.merkle_branch_and_root([b"x" * 32], 0), ([], b"x" * 32))
        with self.assertRaises(ValueError):
            E.merkle_branch_and_root([b"x" * 32], 1)

    def test_status_is_null_without_history(self):
        self.assertIsNone(E.history_status([]))
        items = [(C0, 0), (M2, -1)]
        want = E.sha256(("%s:0:%s:-1:" % (C0, M2)).encode()).hex()
        self.assertEqual(E.history_status(items), want)

    def test_sats_prefers_valuesat_and_reads_decimal_values(self):
        self.assertEqual(E.sats({"valueSat": 7, "value": Decimal("1")}), 7)
        self.assertEqual(E.sats({"value": Decimal("19.9")}), 1_990_000_000)
        self.assertEqual(E.sats({"value": Decimal("0.00000001")}), 1)


class Replies(unittest.TestCase):
    def setUp(self):
        self.ix = build_index()
        self.app = app_with(self.ix)

    def call(self, method, *params):
        return self.app.dispatch(method, list(params))

    def test_history_is_chain_order_then_mempool_with_0_and_minus_1(self):
        self.assertEqual(
            self.call("blockchain.scripthash.get_history", SH_A),
            [{"tx_hash": C0, "height": 0}, {"tx_hash": T1, "height": 1}, {"tx_hash": M2, "height": -1}],
        )
        self.assertEqual(
            self.call("blockchain.scripthash.get_history", SH_B),
            [{"tx_hash": C1, "height": 1}, {"tx_hash": T1, "height": 1}, {"tx_hash": M1, "height": 0}],
        )
        self.assertEqual(self.call("blockchain.scripthash.get_history", "ab" * 32), [])
        self.assertIsNone(self.call("blockchain.scripthash.subscribe", "ab" * 32))

    def test_listunspent_drops_spent_outputs_and_shows_mempool_at_height_0(self):
        self.assertEqual(
            self.call("blockchain.scripthash.listunspent", SH_B),
            [{"height": 1, "tx_hash": C1, "tx_pos": 0, "value": 5_000_000_000}],
        )
        self.assertEqual(
            self.call("blockchain.scripthash.listunspent", SH_A),
            [
                {"height": 1, "tx_hash": T1, "tx_pos": 1, "value": 1_990_000_000},
                {"height": 0, "tx_hash": M2, "tx_pos": 0, "value": 2_999_980_000},
            ],
        )
        self.assertEqual(
            self.call("blockchain.scripthash.get_balance", SH_A),
            {"confirmed": 1_990_000_000, "unconfirmed": 2_999_980_000},
        )

    def test_both_ports_answer_the_same_status(self):
        st = self.call("blockchain.scripthash.subscribe", SH_A)
        self.assertEqual(st, E.history_status(self.ix.history_items(SH_A)))
        self.assertEqual(len(st), 64)

    def test_get_merkle_folds_to_the_block_merkle_root(self):
        root = E.merkle_branch_and_root([E.hex_to_hash(t) for t in self.ix.block_txids[1]], 0)[1]
        for pos, t in enumerate((C1, T1, T2)):
            r = self.call("blockchain.transaction.get_merkle", t, 1)
            self.assertEqual((r["block_height"], r["pos"]), (1, pos))
            branch = [E.hex_to_hash(h) for h in r["merkle"]]
            self.assertEqual(E.fold_branch(E.hex_to_hash(t), branch, pos), root)
        with self.assertRaises(E.ElectrumError):
            self.call("blockchain.transaction.get_merkle", C0, 1)

    def test_headers(self):
        tip = self.call("blockchain.headers.subscribe")
        self.assertEqual(tip["height"], 1)
        self.assertEqual(E.header_hash(tip["hex"]), self.ix.hashes[1])
        self.assertEqual(self.call("blockchain.block.header", 0), self.ix.headers[0])
        cp = self.call("blockchain.block.header", 0, 1)
        self.assertEqual(cp["header"], self.ix.headers[0])
        leaf = E.hex_to_hash(self.ix.hashes[0])
        branch = [E.hex_to_hash(h) for h in cp["branch"]]
        self.assertEqual(E.hash_to_hex(E.fold_branch(leaf, branch, 0)), cp["root"])
        many = self.call("blockchain.block.headers", 0, 10)
        self.assertEqual((many["count"], many["hex"]), (2, "".join(self.ix.headers)))
        with self.assertRaises(E.ElectrumError):
            self.call("blockchain.block.header", 2)
        with self.assertRaises(E.ElectrumError):  # cp_height past the tip
            self.call("blockchain.block.header", 1, 3)

    def test_transaction_get_raw_and_verbose(self):
        self.assertEqual(self.call("blockchain.transaction.get", T1), "0100" + T1[:8])
        v = self.call("blockchain.transaction.get", T1, True)
        self.assertEqual((v["height"], v["confirmations"], v["blockhash"]), (1, 1, self.ix.hashes[1]))
        m = self.call("blockchain.transaction.get", M1, True)
        self.assertEqual(m["confirmations"], 0)
        self.assertNotIn("height", m)
        with self.assertRaises(E.ElectrumError):
            self.call("blockchain.transaction.get", "cd" * 32)
        self.assertEqual(self.call("blockchain.transaction.id_from_pos", 1, 2), T2)

    def test_errors(self):
        with self.assertRaises(E.ElectrumError) as e:
            self.call("blockchain.nope")
        self.assertEqual(e.exception.code, E.METHOD_NOT_FOUND)
        with self.assertRaises(E.ElectrumError) as e:
            self.call("blockchain.scripthash.get_history", "zz")
        self.assertEqual(e.exception.code, E.BAD_REQUEST)
        with self.assertRaises(E.ElectrumError):
            self.call("blockchain.block.header", True)

    def test_a_block_that_does_not_link_is_a_chain_move(self):
        with self.assertRaises(E.ChainMoved):
            self.ix.add_block(2, "ee" * 32, {"tx": [], "previousblockhash": "ff" * 32}, "00" * 80)

    def test_process_ids_notifications_and_bad_requests(self):
        with contextlib.redirect_stdout(io.StringIO()) as out:
            r = self.app.process(5, {"id": 7, "method": "server.version", "params": ["t", "1.4"]})
            self.assertEqual(r, {"jsonrpc": "2.0", "id": 7, "result": [E.SERVER_NAME, "1.4"]})
            self.assertIsNone(self.app.process(5, {"method": "server.ping", "params": []}))
            r = self.app.process(5, {"id": 8, "method": "blockchain.nope", "params": []})
            self.assertEqual(r["error"]["code"], E.METHOD_NOT_FOUND)
            r = self.app.process(5, [1])
            self.assertEqual(r["error"]["code"], E.INVALID_REQUEST)
        self.assertIn(":5 server.version t", out.getvalue())

    def test_a_node_failure_is_an_error_reply_not_a_dropped_connection(self):
        class Dead:
            def call(self, *_a):
                raise OSError("connection refused")

        self.ix.rpc = Dead()
        with contextlib.redirect_stdout(io.StringIO()):
            r = self.app.process(5, {"id": 9, "method": "blockchain.headers.subscribe", "params": []})
        self.assertEqual(r["error"]["code"], E.DAEMON_ERROR)


class Tcp(unittest.TestCase):
    def test_line_protocol_and_batches_over_loopback(self):
        app = app_with(build_index())
        srv = E.bind_server(app)
        self.assertNotEqual(srv.server_address[1], E.TLS_PORT)
        th = threading.Thread(target=srv.serve_forever, daemon=True)
        th.start()
        try:
            with contextlib.redirect_stdout(io.StringIO()):
                with socket.create_connection(srv.server_address, timeout=10) as s:
                    f = s.makefile("rb")
                    s.sendall(b'{"id":1,"method":"server.version","params":["t","1.4"]}\n')
                    self.assertEqual(json.loads(f.readline())["result"][1], "1.4")
                    s.sendall(json.dumps([
                        {"id": 2, "method": "blockchain.headers.subscribe", "params": []},
                        {"id": 3, "method": "blockchain.scripthash.get_history", "params": [SH_C]},
                    ]).encode() + b"\n")
                    batch = json.loads(f.readline())
                    self.assertEqual([r["id"] for r in batch], [2, 3])
                    self.assertEqual(batch[0]["result"]["height"], 1)
                    s.sendall(b"not json\n")
                    self.assertEqual(json.loads(f.readline())["error"]["code"], E.PARSE_ERROR)
        finally:
            srv.shutdown()
            srv.server_close()


if __name__ == "__main__":
    unittest.main(verbosity=1)
