#!/usr/bin/env python3
"""Unit tests for WireGuard management subnet + orchestration Linode bootstrap."""

from __future__ import annotations

import importlib.util
import json
import pathlib
import sys
import tempfile
import threading
import unittest
import urllib.request
from http.server import BaseHTTPRequestHandler, HTTPServer

SCRIPT_DIR = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPT_DIR))

import wg_mgmt  # noqa: E402
import wg_ops_collector  # noqa: E402


def _load(name: str, filename: str):
    spec = importlib.util.spec_from_file_location(name, SCRIPT_DIR / filename)
    mod = importlib.util.module_from_spec(spec)
    assert spec and spec.loader
    spec.loader.exec_module(mod)
    return mod


ORCH = _load("linode_orchestrator_bootstrap", "linode-orchestrator-bootstrap.py")
DEPLOY = _load("linode_small_mesh_deploy", "linode-small-mesh-deploy.py")


class WgMgmtTests(unittest.TestCase):
    def test_allocate_wg_ips_deterministic_and_preserves_existing(self) -> None:
        first = wg_mgmt.allocate_wg_ips(["lon-edge-1", "chi-dist-a", "contrib-new"])
        self.assertEqual(
            first,
            {
                "chi-dist-a": "10.100.0.10",
                "contrib-new": "10.100.0.11",
                "lon-edge-1": "10.100.0.12",
            },
        )
        # Adding a node preserves earlier IPs and assigns the next free host.
        grown = wg_mgmt.allocate_wg_ips(
            ["lon-edge-1", "chi-dist-a", "contrib-new", "ams-edge-1"],
            existing=first,
        )
        self.assertEqual(grown["chi-dist-a"], "10.100.0.10")
        self.assertEqual(grown["contrib-new"], "10.100.0.11")
        self.assertEqual(grown["lon-edge-1"], "10.100.0.12")
        self.assertEqual(grown["ams-edge-1"], "10.100.0.13")

    def test_render_hub_and_peer_configs(self) -> None:
        hub = wg_mgmt.render_hub_config(
            "HUB_PRIV",
            [{"name": "chi-edge-1", "region": "us-ord", "role": "edge", "wg_ipv4": "10.100.0.10", "public_key": "PEER_PUB"}],
        )
        self.assertIn("Address = 10.100.0.1/24", hub)
        self.assertIn("ListenPort = 51820", hub)
        self.assertIn("PublicKey = PEER_PUB", hub)
        self.assertIn("AllowedIPs = 10.100.0.10/32", hub)

        peer = wg_mgmt.render_peer_config("PEER_PRIV", "10.100.0.10", "HUB_PUB", "198.51.100.5:51820")
        self.assertIn("Address = 10.100.0.10/24", peer)
        self.assertIn("Endpoint = 198.51.100.5:51820", peer)
        self.assertIn("AllowedIPs = 10.100.0.0/24", peer)
        self.assertIn("PersistentKeepalive = 25", peer)

    def test_render_collector_targets_and_ssh_config(self) -> None:
        nodes = {
            "contrib-new": {"role": "contributor", "region": "us-east", "site": "newyork", "wg_ipv4": "10.100.0.10"},
            "chi-edge-1": {"role": "edge", "region": "us-ord", "site": "chicago", "wg_ipv4": "10.100.0.11"},
            "chi-edge-2": {"role": "edge", "region": "us-ord", "site": "chicago", "wg_ipv4": "10.100.0.12", "slot": True},
        }
        targets = wg_mgmt.render_collector_targets(nodes)
        self.assertEqual(targets["schema"], "needletail.wg-collector-targets.v1")
        self.assertEqual(len(targets["contributors"]), 1)
        self.assertEqual(targets["contributors"][0]["status_url"], "https://10.100.0.10:19443/api/status")
        self.assertEqual(len(targets["mesh_nodes"]), 1)
        self.assertEqual(targets["mesh_nodes"][0]["mesh_url"], "https://10.100.0.11:19446/api/mesh")

        ssh_cfg = wg_mgmt.render_ssh_config(nodes)
        self.assertIn("Host chi-edge-1\n    HostName 10.100.0.11", ssh_cfg)
        self.assertNotIn("chi-edge-2", ssh_cfg)

    def test_orchestrator_firewall_and_render(self) -> None:
        fw = ORCH.orchestrator_firewall_rules("203.0.113.42/32")
        self.assertEqual(fw["inbound_policy"], "DROP")
        labels = {r["label"]: r for r in fw["inbound"]}
        self.assertEqual(labels["operator-ssh"]["addresses"]["ipv4"], ["203.0.113.42/32"])
        self.assertEqual(labels["wg-mgmt-hub"]["ports"], "51820")
        self.assertEqual(labels["hosted-ui-https"]["ports"], "80, 443")

        with tempfile.TemporaryDirectory() as td:
            ORCH.main(["render", "--domain", "ops.wavey.io", "--out-dir", td, "--operator-cidr", "203.0.113.42/32"])
            caddy = (pathlib.Path(td) / "Caddyfile").read_text(encoding="utf-8")
            self.assertIn("ops.wavey.io", caddy)
            self.assertIn("handle /api/mesh*", caddy)
            self.assertIn("handle /v1/*", caddy)
            self.assertIn("https://api.wavey.io", caddy)
            fw_disk = json.loads((pathlib.Path(td) / "firewall-rules.json").read_text(encoding="utf-8"))
            self.assertEqual(fw_disk["inbound_policy"], "DROP")

    def test_deploy_common_mesh_args_binds_admin_to_wg_when_enabled(self) -> None:
        node = {
            "name": "chi-edge-1",
            "role": "edge",
            "site": "chicago",
            "region": "us-ord",
            "public_ipv4": "198.51.100.20",
            "vlan_ipv4": "10.90.3.21",
            "wg_ipv4": "10.100.0.11",
        }
        state = {"nodes": {"chi-edge-1": node}}
        base_settings = dict(DEPLOY.DEFAULT_SETTINGS)

        with tempfile.TemporaryDirectory() as td:
            stub = pathlib.Path(td) / "av-mesh"
            stub.write_text("#!/bin/sh\necho '  --admin-bind <ADDR>'\n", encoding="utf-8")
            stub.chmod(0o755)
            prev = dict(DEPLOY.RENDER_BINARIES)
            DEPLOY.RENDER_BINARIES["av-mesh"] = stub
            try:
                off_args = DEPLOY.common_mesh_args(node, base_settings, state)
                self.assertNotIn("--admin-bind", off_args)

                on_settings = {**base_settings, "wg_mgmt_enabled": True, "admin_bind_port": 19446}
                on_args = DEPLOY.common_mesh_args(node, on_settings, state)
                idx = on_args.index("--admin-bind")
                self.assertEqual(on_args[idx + 1], "10.100.0.11:19446")

                # strip_flag_pair prevents duplicate --admin-bind flags when extra_edge_args has one.
                cleaned = DEPLOY.strip_flag_pair(
                    ["--edge-webtransport", "--admin-bind", "127.0.0.1:9090", "--edge-auth-url", "https://api.wavey.io/v1/x"],
                    "--admin-bind",
                )
                self.assertEqual(cleaned, ["--edge-webtransport", "--edge-auth-url", "https://api.wavey.io/v1/x"])

                # systemd unit includes optional edge-auth.env file for secret bearer delivery.
                unit = DEPLOY.unit_text("needletail-mesh", "info", base_settings)
                self.assertIn("EnvironmentFile=-/etc/needletail/edge-auth.env", unit)
            finally:
                DEPLOY.RENDER_BINARIES.clear()
                DEPLOY.RENDER_BINARIES.update(prev)

    def test_wg_ops_collector_polls_and_serves_operations_snapshot(self) -> None:
        class MockNode(BaseHTTPRequestHandler):
            def log_message(self, *args):
                return

            def do_GET(self):
                if self.path == "/api/mesh":
                    body = json.dumps({
                        "service": "av-mesh",
                        "status": "ok",
                        "nodes": [{"node_id": "chi-edge-1", "region": "us-ord"}],
                        "edge_services": [{"service_id": "chi-edge-1", "active_readers": 12}],
                        "streams": [{"stream_id": 1, "active": True}],
                    }).encode()
                elif self.path == "/api/status":
                    body = json.dumps({"service": "av-contrib", "status": "ok", "default_stream_id": "1"}).encode()
                else:
                    self.send_response(404)
                    self.end_headers()
                    return
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        mock_srv = HTTPServer(("127.0.0.1", 0), MockNode)
        mock_port = mock_srv.server_address[1]
        t_mock = threading.Thread(target=mock_srv.serve_forever, daemon=True)
        t_mock.start()
        try:
            with tempfile.TemporaryDirectory() as td:
                targets_path = pathlib.Path(td) / "collector-targets.json"
                targets_path.write_text(json.dumps({
                    "schema": "needletail.wg-collector-targets.v1",
                    "contributors": [{"name": "contrib-new", "status_url": f"http://127.0.0.1:{mock_port}/api/status"}],
                    "mesh_nodes": [{"name": "chi-edge-1", "mesh_url": f"http://127.0.0.1:{mock_port}/api/mesh"}],
                }), encoding="utf-8")

                state = wg_ops_collector.CollectorState(targets_path, poll_interval_s=5.0, timeout_s=2.0)
                state.poll_once()
                ops_srv = wg_ops_collector.make_server("127.0.0.1:0", state)
                ops_port = ops_srv.server_address[1]
                t_ops = threading.Thread(target=ops_srv.serve_forever, daemon=True)
                t_ops.start()
                try:
                    with urllib.request.urlopen(f"http://127.0.0.1:{ops_port}/api/mesh", timeout=3) as resp:
                        snap = json.loads(resp.read().decode("utf-8"))
                    self.assertEqual(snap["schema"], "needletail.operations-snapshot.v1")
                    self.assertEqual(snap["status"], "ok")
                    self.assertEqual(snap["contributor"]["service"], "av-contrib")
                    self.assertEqual(snap["nodes"][0]["node_id"], "chi-edge-1")
                    self.assertEqual(snap["orchestration"]["collector"]["nodes_current"], 1)
                finally:
                    ops_srv.shutdown()
                    ops_srv.server_close()
        finally:
            mock_srv.shutdown()
            mock_srv.server_close()


if __name__ == "__main__":
    unittest.main()
