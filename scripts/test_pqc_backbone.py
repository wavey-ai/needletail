import base64
import stat
import tempfile
import unittest
from pathlib import Path

from pqc_backbone import (
    DEFAULT_WG_MTU,
    DEFAULT_WG_PORT,
    assign_overlay_addresses,
    firewall_inbound_rules,
    generate_mesh_bundle,
    render_wg_config,
)


class PqcBackboneTest(unittest.TestCase):
    def test_generates_symmetric_pq_psk_mesh_with_strict_permissions(self):
        raw_nodes = [
            {"name": "ewr-relay-1", "region": "us-east", "public_ipv4": "198.51.100.1"},
            {"name": "lon-relay-1", "region": "gb-lon", "public_ipv4": "198.51.100.2"},
            {"name": "nrt-edge-1", "region": "ap-northeast", "public_ipv4": "198.51.100.3"},
        ]
        nodes = assign_overlay_addresses(raw_nodes)
        self.assertEqual(len({n.overlay_ipv4 for n in nodes}), 3)

        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "pqc-backbone"
            manifest = generate_mesh_bundle(nodes, out, include_rosenpass=True)

            self.assertEqual(manifest["mtu"], DEFAULT_WG_MTU)
            self.assertEqual(len(manifest["nodes"]), 3)
            self.assertEqual(len(manifest["firewall_rules"]), 2)

            # Verify mode 0600 on every secret config and symmetric PSKs between peers
            psks_by_pair: dict[tuple[str, str], list[str]] = {}
            for node in nodes:
                wg_path = out / node.name / "wg0.conf"
                rp_path = out / node.name / "rosenpass.toml"
                self.assertTrue(wg_path.exists())
                self.assertTrue(rp_path.exists())
                self.assertEqual(stat.S_IMODE(wg_path.stat().st_mode), 0o600)
                self.assertEqual(stat.S_IMODE(rp_path.stat().st_mode), 0o600)

                text = wg_path.read_text()
                self.assertIn(f"MTU = {DEFAULT_WG_MTU}", text)
                self.assertIn(f"ListenPort = {DEFAULT_WG_PORT}", text)
                current_peer = None
                for line in text.splitlines():
                    if line.startswith("# Peer: "):
                        current_peer = line.split()[2]
                    elif line.startswith("PresharedKey = "):
                        psk = line.split(" = ", 1)[1].strip()
                        self.assertEqual(len(base64.b64decode(psk)), 32)
                        pair = tuple(sorted((node.name, current_peer)))
                        psks_by_pair.setdefault(pair, []).append(psk)

            # 3 unordered pairs, each peer pair shares the exact same 256-bit PSK,
            # and all 3 links use distinct PSKs.
            self.assertEqual(len(psks_by_pair), 3)
            distinct_psks = set()
            for pair, vals in psks_by_pair.items():
                self.assertEqual(len(vals), 2, f"missing symmetric PSK for {pair}")
                self.assertEqual(vals[0], vals[1], f"mismatched PSK for {pair}")
                distinct_psks.add(vals[0])
            self.assertEqual(len(distinct_psks), 3)

            # Manifest must NEVER leak private keys or PSKs
            manifest_text = (out / "manifest.json").read_text()
            self.assertNotIn("PrivateKey", manifest_text)
            for psk in distinct_psks:
                self.assertNotIn(psk, manifest_text)

    def test_refuses_mtu_too_small_for_raptorq_symbols(self):
        nodes = assign_overlay_addresses(
            [{"name": "a", "region": "us-east", "public_ipv4": "198.51.100.1"}]
        )
        from pqc_backbone import generate_wg_keypair

        kp = generate_wg_keypair()
        with self.assertRaises(ValueError):
            render_wg_config(nodes[0], kp, nodes, {"a": kp}, {}, mtu=1280)

    def test_firewall_rules_scope_strictly_to_node_ips(self):
        nodes = assign_overlay_addresses(
            [
                {"name": "a", "region": "us-east", "public_ipv4": "203.0.113.10"},
                {"name": "b", "region": "gb-lon", "public_ipv4": "203.0.113.20"},
            ]
        )
        rules = firewall_inbound_rules(nodes, include_rosenpass=True)
        self.assertEqual(rules[0]["addresses"]["ipv4"], ["203.0.113.10/32", "203.0.113.20/32"])
        self.assertEqual(rules[1]["addresses"]["ipv4"], ["203.0.113.10/32", "203.0.113.20/32"])


if __name__ == "__main__":
    unittest.main()
