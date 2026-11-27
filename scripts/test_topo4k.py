#!/usr/bin/env python3
"""The four-region 4K topology with a London long-haul tier (topo4k, 26 Nov):
deploy/compare-cloudflare/topology-4k-lk2.json. The egress plan judges public
and VLAN egress apart (London long haul 550, an edge's viewers 500, any VLAN
1,000); the topology passes at 247 Mbit/s where topology-4k-lk.json (what
cmpd8 and cmpd9 ran) does not; each far region's two forwarders take their
full copies by two chains that share no node below the contributor, and
repair from the other chain; the deploy compiles and renders the three-tier
chain (needletail-compile, when built); the lab tool records the tier and
keeps the senders of a region's two full copies on different hosts; the
topology's deploy defaults and run plan.
python3 -m unittest scripts/test_topo4k.py"""

from __future__ import annotations

import copy
import argparse
import importlib.util
import io
import json
import pathlib
import shutil
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from unittest import mock

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import egress_plan  # noqa: E402
import test_host_separation  # noqa: E402
import test_lab_slots  # noqa: E402


def load_module(name: str, file: str):
    spec = importlib.util.spec_from_file_location(name, HERE / file)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


deploy = load_module("deploy_topo4k", "linode-small-mesh-deploy.py")
lab_tool = test_lab_slots.lab_tool
ROOT = HERE.parent
LK2 = ROOT / "deploy" / "compare-cloudflare" / "topology-4k-lk2.json"
LK1 = ROOT / "deploy" / "compare-cloudflare" / "topology-4k-lk.json"
COMPILER = ROOT / "target" / "release" / "needletail-compile"
ROUTES = {"best_direct_rtt_us": 250000, "primary_rtt_us": 250000, "primary_jitter_us": 1000,
          "secondary_rtt_us": 260000, "secondary_jitter_us": 1000}
RELAYS = ["lon-lh-1", "lon-lh-2", "lon-lh-3", "lon-lh-4"]
FAR = ["new-dist-a", "new-dist-b", "syd-dist-a", "syd-dist-b", "tok-dist-a", "tok-dist-b"]
PRICES = {"g6-dedicated-2": 0.054, "g6-dedicated-4": 0.108}


def load(path: pathlib.Path) -> dict:
    return json.loads(path.read_text())


def topology_state(topology: dict) -> dict:
    """A lab state as `up` leaves it, the relay tier's fields kept as
    create_node keeps them."""
    nodes = {}
    for index, node in enumerate(topology["nodes"], 1):
        nodes[node["name"]] = {
            "name": node["name"], "role": node["role"], "site": node["site"],
            "region": node["region"], "type": node["type"],
            **({"purpose": node["purpose"]} if node.get("purpose") else {}),
            **({"long_haul": True} if node.get("long_haul") else {}),
            **({"relay_parents": list(node["relay_parents"])}
               if node.get("relay_parents") else {}),
            "public_ipv4": f"198.51.{index // 250}.{index % 250 + 1}",
            "vlan_ipv4": (node.get("vlan_ipv4") or "").split("/")[0] or None}
    return {"run_id": "t1", "nodes": nodes, "slots": {}, "topology_file": str(LK2)}


class Plan(unittest.TestCase):
    def test_the_run_plan_asks_no_more_viewers_than_the_edges_fit(self):
        """Integration 7: a 4K viewer is planned at the lane's wire rate
        (288 at 247), so London's two edges fit one each: two UDP viewers
        pass, three are refused."""
        topology = load(LK2)
        self.assertEqual(lab_tool.run_plan_problems(topology), [])
        more = copy.deepcopy(topology)
        more["run_plan"]["udp_viewer_entries"]["london"] = ["lon-dist-a", "lon-dist-b",
                                                            "lon-edge-1"]
        problems = lab_tool.run_plan_problems(more)
        self.assertTrue(any("london asks 3 UDP 4K viewers, its edges are planned for 2" in p
                            for p in problems), problems)

    def test_every_node_within_its_public_and_vlan_limits(self):
        planned = egress_plan.topology_plan(load(LK2))
        self.assertEqual(planned["over"], [])
        nodes = planned["nodes"]
        for name in ("lon-lh-1", "lon-lh-2"):
            self.assertEqual((nodes[name]["public_mbit"], nodes[name]["vlan_mbit"],
                              nodes[name]["limit"]), (543.4, 0.0, 550.0), name)
        for name in ("lon-lh-3", "lon-lh-4"):
            self.assertEqual(nodes[name]["public_mbit"], 345.8, name)
        for name in ("lon-dist-a", "lon-dist-b"):
            self.assertEqual((nodes[name]["public_mbit"], nodes[name]["vlan_mbit"]),
                             (0.0, 889.2), name)
            self.assertEqual((len(nodes[name]["full"]), len(nodes[name]["repair"])), (3, 3))
        self.assertEqual((nodes["contrib-lon"]["public_mbit"], nodes["contrib-lon"]["vlan_mbit"]),
                         (0.0, 543.4))
        # London's edges: fed over the VLAN; ONE viewer at the lane's wire
        # rate (288 of 500: two, 576, would not fit), a far edge two.
        self.assertEqual((nodes["lon-edge-1"]["public_mbit"], nodes["lon-edge-1"]["limit"],
                          nodes["lon-edge-1"]["viewers"]), (288.0, 500.0, 1))
        self.assertEqual((nodes["new-edge-1"]["public_mbit"], nodes["new-edge-1"]["viewers"]),
                         (576.0, 2))
        # Each region's two UDP viewers fit what its edges are planned for.
        self.assertEqual(egress_plan.site_viewers(planned),
                         {"london": 2, "newyork": 4, "tokyo": 4, "sydney": 4})
        for name in FAR:
            self.assertEqual((nodes[name]["public_mbit"], nodes[name]["vlan_mbit"]),
                             (0.0, 296.4), name)
        # Six full copies and six repair lanes over the long haul.
        long_haul = sum(nodes[name]["public_mbit"] for name in RELAYS)
        self.assertAlmostEqual(long_haul, 1778.4)

    def test_the_old_file_is_refused_on_its_first_hop(self):
        planned = egress_plan.topology_plan(load(LK1))
        self.assertEqual(sorted(planned["over"]), ["lon-dist-a", "lon-dist-b"])
        # Three far regions on its public interface (its edges are on the VLAN).
        self.assertEqual(planned["nodes"]["lon-dist-a"]["over_by"], ["public 889 > 550"])

    def test_limits_by_role_and_interface(self):
        settings = egress_plan.settings_from()
        self.assertEqual(egress_plan.node_limit({"role": "edge", "region": "gb-lon"}, settings)[0],
                         500.0)
        self.assertEqual(egress_plan.node_limit({"role": "distributor", "region": "gb-lon"},
                                                settings), (550.0, "long haul, region gb-lon"))
        self.assertEqual(egress_plan.node_limit({"role": "distributor", "region": "us-east"},
                                                settings)[0], 750.0)
        self.assertEqual(settings["max_vlan_egress_mbit"], 1000.0)
        # A forwarder with five VLAN children in full is refused on its VLAN.
        nodes = [{"name": "c", "role": "contributor", "site": "s", "region": "gb-lon",
                  "vlan_ipv4": "10.0.0.5"},
                 {"name": "s-dist-a", "role": "distributor", "site": "s", "region": "gb-lon",
                  "vlan_ipv4": "10.0.0.11"},
                 {"name": "s-dist-b", "role": "distributor", "site": "s", "region": "gb-lon",
                  "vlan_ipv4": "10.0.0.12"}]
        nodes += [{"name": f"s-edge-{index}", "role": "edge", "site": "s", "region": "gb-lon",
                   "vlan_ipv4": f"10.0.0.{20 + index}"} for index in range(1, 9)]
        planned = egress_plan.plan(nodes, {**settings, "plan_edge_viewers": 0})
        self.assertIn("s-dist-a", planned["over"])
        self.assertTrue(planned["nodes"]["s-dist-a"]["over_by"][0].startswith("VLAN 1186 > 1000"))
        self.assertIn("VLAN 1186 > 1000", egress_plan.refusal(planned))
        overridden = egress_plan.settings_from({"max_vlan_egress_mbit": 1200,
                                                "max_long_haul_egress_mbit": "gb-lon=600"})
        self.assertEqual((overridden["max_vlan_egress_mbit"],
                          overridden["max_long_haul_egress_mbit"]["gb-lon"]), (1200.0, 600.0))


class Shape(unittest.TestCase):
    def test_two_independent_full_chains_per_far_region(self):
        topology = load(LK2)
        nodes = {node["name"]: node for node in topology["nodes"]}
        chains = lab_tool.full_chains(nodes)
        self.assertEqual(sorted(chains), ["ap-northeast", "ap-southeast", "us-east"])
        for region, forwarders in chains.items():
            (a, chain_a), (b, chain_b) = sorted(forwarders.items())
            self.assertEqual(len(chain_a), 2, region)
            self.assertFalse(set(chain_a) & set(chain_b), (region, chain_a, chain_b))
            for name, chain in ((a, chain_a), (b, chain_b)):
                repair = nodes[name]["relay_parents"][1]
                # Repair from yet another sender, on the other chain.
                self.assertNotIn(repair, chain, name)
                other = chain_b if name == a else chain_a
                self.assertEqual(nodes[repair]["relay_parents"][0], other[1], name)
        # Every relay a d2 on London's VLAN, long haul; every node dedicated.
        for name in RELAYS:
            self.assertEqual((nodes[name]["type"], nodes[name]["region"],
                              nodes[name].get("long_haul")), ("g6-dedicated-2", "gb-lon", True))
        self.assertTrue(all(node["type"].startswith("g6-dedicated-") for node in nodes.values()))

    def test_nodes_and_cost_against_the_old_file(self):
        new, old = load(LK2)["nodes"], load(LK1)["nodes"]
        self.assertEqual((len(new), len(old)), (35, 31))
        cost = lambda nodes: round(sum(PRICES[node["type"]] for node in nodes), 3)  # noqa: E731
        # Lead, 26 Nov: each region's edge-1 a g6-dedicated-4 (+$0.216/h).
        self.assertEqual((cost(new), cost(old)), (2.376, 2.052))
        self.assertIn("NEEDLETAIL_LINODE_MAX_HOURLY_USD=2.40", load(LK2)["description"])
        edges = {node["name"]: node["type"] for node in new if node["role"] == "edge"}
        self.assertEqual({name for name, kind in edges.items() if kind == "g6-dedicated-4"},
                         {"lon-edge-1", "new-edge-1", "tok-edge-1", "syd-edge-1"})
        self.assertEqual({kind for name, kind in edges.items() if name.endswith("-edge-2")},
                         {"g6-dedicated-2"})
        # The lab tool's node ceiling holds it; its hourly default does not.
        self.assertLessEqual(len(new), 40)

    def test_deploy_defaults_and_run_plan(self):
        topology = load(LK2)
        self.assertEqual(topology["deploy_settings"],
                         {"video_smooth_fraction": 0.8, "video_smooth_tick_us": 1000,
                          "send_pacing": 0, "late_primary": True, "part_repair_group": "off",
                          "heavy_egress_max_mbps": "plan"})
        self.assertEqual(lab_tool.run_plan_problems(topology), [])
        # Lead, 26 Nov: the headline sender starts realtime.
        self.assertEqual(topology["run_plan"]["sender_start"], "realtime")
        broken = json.loads(json.dumps(topology))
        broken["run_plan"]["udp_viewer_entries"]["tokyo"] = ["tok-dist-a", "tok-dist-a"]
        broken["run_plan"]["crowd_load_hosts_min"] = 3
        problems = lab_tool.run_plan_problems(broken)
        self.assertTrue(any("tokyo" in item and "two different" in item for item in problems))
        self.assertTrue(any("load hosts" in item for item in problems))
        # The run plan says each region's two UDP viewers land one on each edge.
        self.assertEqual(topology["run_plan"]["udp_viewer_edges"]["london"],
                         ["lon-edge-1", "lon-edge-2"])
        broken = json.loads(json.dumps(topology))
        broken["run_plan"]["udp_viewer_edges"]["sydney"] = ["syd-edge-1", "syd-dist-a"]
        problems = lab_tool.run_plan_problems(broken)
        self.assertTrue(any("syd-dist-a is not an edge of sydney" in item for item in problems),
                        problems)


class Deploy(unittest.TestCase):
    def setUp(self):
        self.dir = pathlib.Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.dir, True)
        for target, name, value in ((deploy, "SETTINGS_FILE", self.dir / "settings.json"),
                                    (deploy, "HUNT_FILE", self.dir / "ecmp-ports.json"),
                                    (deploy.common, "ARTIFACT_DIR", self.dir)):
            patcher = mock.patch.object(target, name, value)
            patcher.start()
            self.addCleanup(patcher.stop)
        self.full = topology_state(load(LK2))

    def settings(self, overrides=()) -> dict:
        with redirect_stderr(io.StringIO()):
            return deploy.load_settings(list(overrides))

    def test_the_relay_tree_and_its_levels(self):
        settings = self.settings()
        state = deploy.active_state(self.full, settings)
        tree = deploy.relay_tree(state, settings)
        self.assertEqual([node["name"] for node in tree["first"]], ["lon-dist-a", "lon-dist-b"])
        by = {child["node"]["name"]: child for child in tree["children"]}
        self.assertEqual(sorted(by), sorted(RELAYS + FAR))
        for name in RELAYS:
            self.assertEqual(by[name]["level"], 2, name)
        self.assertEqual((by["new-dist-a"]["primary"]["name"], by["new-dist-a"]["secondary"]["name"],
                          by["new-dist-a"]["level"]), ("lon-lh-1", "lon-lh-4", 3))
        self.assertEqual((by["lon-lh-2"]["primary"]["name"], by["lon-lh-2"]["secondary"]["name"]),
                         ("lon-dist-b", "lon-dist-a"))
        program = deploy.build_program(state, settings, ROUTES)
        levels = {node["node_id"]: node["level"] for node in program["topology"]["nodes"]}
        self.assertEqual((levels["lon-dist-a"], levels["lon-lh-1"], levels["tok-dist-b"]), (1, 2, 3))
        # Both parents of every relay and every far forwarder are London
        # nodes: declared gaps of the plan, as the far forwarders' were.
        self.assertEqual(sorted(program["shared_domain_parents"]), sorted(RELAYS + FAR))
        # The fast plane: London's edges from lon-dist-a/b over the VLAN; no
        # relay feeds an edge or is an edge's cache-mesh parent.
        feed = deploy.fast_plane_feed(state, deploy.class_plan(settings))
        self.assertEqual({feed["edges"]["lon-edge-1"]["primary"]["name"],
                          feed["edges"]["lon-edge-1"]["secondary"]["name"]},
                         {"lon-dist-a", "lon-dist-b"})
        self.assertFalse(set(feed["forwarders"]) & set(RELAYS))
        for name in RELAYS:
            self.assertEqual(deploy.mesh_peer_nodes(state["nodes"][name], settings, state), [])
        peers = [peer["name"] for peer in deploy.mesh_peer_nodes(state["nodes"]["lon-edge-1"],
                                                                 settings, state)]
        self.assertEqual(peers, ["lon-dist-a", "lon-dist-b"])

    def test_bad_declared_parents_are_refused(self):
        settings = self.settings()
        for parents, text in ((["lon-lh-9", "lon-lh-1"], "not a distributor"),
                              (["lon-lh-1", "lon-lh-1"], "two other distributors")):
            full = json.loads(json.dumps(self.full))
            full["nodes"]["new-dist-a"]["relay_parents"] = parents
            with self.assertRaises(SystemExit) as caught:
                deploy.relay_tree(deploy.active_state(full, settings), settings)
            self.assertIn(text, str(caught.exception))
        full = json.loads(json.dumps(self.full))
        full["nodes"]["lon-lh-1"]["relay_parents"] = ["new-dist-a", "lon-dist-b"]
        with self.assertRaises(SystemExit) as caught:
            deploy.relay_tree(deploy.active_state(full, settings), settings)
        self.assertIn("cycle", str(caught.exception))

    def test_the_egress_plan_follows_the_deploy(self):
        settings = self.settings()
        state = deploy.active_state(self.full, settings)
        tree = deploy.relay_tree(state, settings)
        mine = egress_plan.topology_plan(load(LK2))["nodes"]
        for child in tree["children"]:
            name = child["node"]["name"]
            self.assertIn(name, mine[child["primary"]["name"]]["full"], name)
            self.assertIn(name, mine[child["secondary"]["name"]]["repair"], name)
        planned = deploy.lab_egress_plan(self.full, settings)
        self.assertEqual(planned["over"], [])

    def test_the_topology_s_deploy_defaults_on_a_lab_s_first_settings(self):
        with mock.patch.object(deploy.common, "load_state", lambda: self.full), \
                redirect_stderr(io.StringIO()) as err:
            settings = deploy.load_settings(["send_pacing=1.3"], lab_run_id="t1")
        self.assertEqual((settings["video_smooth_fraction"], settings["video_smooth_tick_us"],
                          settings["send_pacing"], settings["late_primary"]),
                         (0.8, 1000, 1.3, True))
        self.assertIn("the topology's deploy defaults", err.getvalue())
        # Saved: a later run keeps them, and its --set changes them.
        with mock.patch.object(deploy.common, "load_state", lambda: {}), \
                redirect_stderr(io.StringIO()):
            again = deploy.load_settings(["video_smooth_fraction=0"], lab_run_id="t1")
        self.assertEqual((again["video_smooth_fraction"], again["send_pacing"]), (0, 1.3))
        bad = {**self.full, "topology_file": str(self.dir / "bad.json")}
        (self.dir / "bad.json").write_text(json.dumps({"deploy_settings": {"no_such": 1}}))
        with self.assertRaises(SystemExit):
            deploy.topology_deploy_settings(bad)

    @unittest.skipUnless(COMPILER.is_file(), "needs target/release/needletail-compile")
    def test_the_compiler_renders_the_three_tier_chain(self):
        settings = self.settings()
        state = deploy.active_state(self.full, settings)
        plan = deploy.compile_plan(deploy.build_program(state, settings, ROUTES))
        services = {item["node_id"]: item for item in plan["services"]}
        relay = services["lon-lh-1"]
        self.assertEqual((relay["primary_parent"]["parent_node_id"],
                          relay["primary_parent"]["lane"],
                          relay["secondary_parent"]["parent_node_id"],
                          relay["secondary_parent"]["lane"]),
                         ("lon-dist-a", "source", "lon-dist-b", "repair"))
        self.assertEqual(sorted((item["child_node_id"], item["lane"]) for item in relay["forwards"]),
                         [("new-dist-a", "source"), ("syd-dist-b", "repair"),
                          ("tok-dist-a", "source")])
        self.assertEqual(len(relay["failover_listeners"]), 1)
        far = services["new-dist-a"]
        self.assertEqual((far["primary_parent"]["parent_node_id"],
                          far["secondary_parent"]["parent_node_id"]), ("lon-lh-1", "lon-lh-4"))
        self.assertIsNotNone(far["failover_controller"])
        first = services["lon-dist-a"]
        self.assertEqual(sorted((item["child_node_id"], item["lane"]) for item in first["forwards"]),
                         [("lon-lh-1", "source"), ("lon-lh-2", "repair"), ("lon-lh-3", "source"),
                          ("lon-lh-4", "repair")])
        with redirect_stderr(io.StringIO()):
            rendered = deploy.render(state, settings, plan)
        deploy.check_merged(state, rendered)
        deploy.check_fast_plane(state, rendered)
        args = rendered["lon-lh-1"]["args"]
        forwards = [args[index + 1] for index, arg in enumerate(args) if arg == "--relay-forward"]
        self.assertEqual(len(forwards), 3)
        self.assertTrue(all(item.endswith((",source", ",repair")) for item in forwards))
        self.assertNotIn("--peer", args)
        self.assertEqual(deploy.flag_value(args, "--relay-lease-children"), "false")
        edge = rendered["lon-edge-1"]["args"]
        self.assertEqual({deploy.flag_value(edge, "--relay-primary-id"),
                          deploy.flag_value(edge, "--relay-secondary-id")},
                         {"lon-dist-a", "lon-dist-b"})


class PlannedChain(unittest.TestCase):
    """rm/place3 b2fc1ff: each edge renders --planned-chain, its planned
    primary's first-hop chain from the relay tree."""

    def test_lk2_edges_are_split_across_the_london_chains(self):
        topology = load(LK2)
        state = {"run_id": "t", "nodes": {n["name"]: dict(n) for n in topology["nodes"]}, "slots": {}}
        settings = {**deploy.DEFAULT_SETTINGS, **topology["deploy_settings"]}
        state = deploy.active_state(state, settings)
        chains = deploy.planned_chains(state, settings,
                                       deploy.fast_plane_feed(state, deploy.class_plan(settings)))
        for site in ("lon", "new", "tok", "syd"):
            self.assertEqual(chains[f"{site}-edge-1"], "lon-dist-a", site)
            self.assertEqual(chains[f"{site}-edge-2"], "lon-dist-b", site)


class LabTool(test_lab_slots.Base):
    def test_create_node_keeps_the_relay_tier(self):
        api = test_lab_slots.FakeApi()
        node = {"name": "lon-lh-1", "role": "distributor", "site": "london", "region": "gb-lon",
                "type": "g6-dedicated-2", "vlan_ipv4": "10.79.1.41/24", "_hourly": 0.054,
                "long_haul": True, "relay_parents": ["lon-dist-a", "lon-dist-b"],
                "deadline_unix": 9_999_999_999}
        created = lab_tool.create_node(api, "t1", "tag", "img", "key", node)
        self.assertEqual((created["long_haul"], created["relay_parents"]),
                         (True, ["lon-dist-a", "lon-dist-b"]))

    def test_four_relays_on_one_host_are_separated(self):
        """All four long-haul relays put on one host: every one made after
        the first is made anew (the retries handle four), and the senders
        of a region's two full copies end on different hosts."""
        path = self.tmp / "lk2.json"
        path.write_text(LK2.read_text())
        api = test_host_separation.HostedApi()
        state = test_lab_slots.lab_state(self.tmp, api)
        # The scale lab's nodes, replaced by lk2's: one by one, as up makes them.
        state["nodes"] = {}
        state["topology_file"] = str(path)
        for index, node in enumerate(load(LK2)["nodes"]):
            api.next_id += 1
            label = f"ntsm-t1-{node['name']}"
            api.instances[api.next_id] = {
                "id": api.next_id, "label": label, "tags": ["needletail-qualification", api.tag],
                "type": node["type"], "status": "running", "ipv4": [f"198.51.100.{index + 1}"],
                "host_uuid": "h-lon" if node["name"] in RELAYS else f"host-{index}"}
            api.configs[api.next_id] = [{"id": 700 + api.next_id,
                                         "interfaces": lab_tool.node_interfaces("t1", node)}]
            api.devices.append({"id": len(api.devices) + 1,
                                "entity": {"id": api.next_id, "type": "linode"}})
            state["nodes"][node["name"]] = {
                "id": api.next_id, "name": node["name"], "label": label, "role": node["role"],
                "site": node["site"], "region": node["region"], "type": node["type"],
                "hourly_usd": PRICES[node["type"]], "public_ipv4": f"198.51.100.{index + 1}",
                "vlan_ipv4": (node.get("vlan_ipv4") or "").split("/")[0] or None,
                "created_unix": int(state["created_unix"]) + index,
                **({"long_haul": True} if node.get("long_haul") else {}),
                **({"relay_parents": node["relay_parents"]} if node.get("relay_parents") else {})}
        state["hourly_usd"] = 2.16
        pathlib.Path(self.args.state).write_text(json.dumps(state))
        args = argparse.Namespace(**{**vars(self.args), "separate_hosts": True,
                                     "separate_attempts": 2, "budget_usd": None,
                                     "spent_before_usd": None})
        out = io.StringIO()
        with redirect_stdout(out), redirect_stderr(io.StringIO()):
            lab_tool.separate_after(args, api, pathlib.Path(self.args.state), "up")
        saved = json.loads(pathlib.Path(self.args.state).read_text())
        self.assertEqual(saved["host_separation"]["replaced"],
                         {"lon-lh-2": 1, "lon-lh-3": 1, "lon-lh-4": 1})
        hosts = [saved["nodes"][name]["host_uuid"] for name in RELAYS]
        self.assertEqual(len(set(hosts)), 4)
        self.assertEqual(saved["nodes"]["lon-lh-3"]["relay_parents"], ["lon-dist-a", "lon-dist-b"])
        self.assertTrue(saved["nodes"]["lon-lh-4"]["long_haul"])
        self.assertIn("SHARED HOST in gb-lon: lon-lh-1, lon-lh-2, lon-lh-3, lon-lh-4", out.getvalue())

    def test_the_full_senders_rule_names_its_reason(self):
        nodes = {node["name"]: {**node, "id": index, "host_uuid": f"h{index}"}
                 for index, node in enumerate(load(LK2)["nodes"])}
        # Two senders of New York's full copies (by their chains) on one host,
        # seen as such even across regions' rules.
        nodes["lon-lh-1"]["host_uuid"] = nodes["lon-lh-2"]["host_uuid"] = "same"
        pairs = lab_tool.separation_pairs(nodes)
        self.assertEqual([(pair["keep"], pair["move"]) for pair in pairs],
                         [("lon-lh-1", "lon-lh-2")])
        # An edge's parents never include a relay.
        self.assertEqual(lab_tool.edge_parents(nodes, nodes["lon-edge-1"]),
                         ["lon-dist-a", "lon-dist-b"])


if __name__ == "__main__":
    unittest.main()
