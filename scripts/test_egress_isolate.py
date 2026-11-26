"""Offline tests of the egress isolation lab: its topology, the deploy's
standby_distributors (a first forwarder's fan-out), the cells, a dry run,
and the report's dips and lateness on synthetic samples.
python3 -m unittest scripts/test_egress_isolate.py"""

from __future__ import annotations

import importlib.util
import io
import json
import os
import pathlib
import shutil
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stderr
from unittest import mock

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))


def load_module(name: str, path: pathlib.Path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


egress = load_module("egress_driver", HERE / "linode-egress-isolate.py")
report = load_module("egress_report_test", HERE / "compare" / "egress-report.py")
deploy = load_module("deploy_egress", HERE / "linode-small-mesh-deploy.py")
COMPILER = deploy.common.ROOT / "target" / "release" / "needletail-compile"
ROUTES = {"best_direct_rtt_us": 300, "primary_rtt_us": 300, "primary_jitter_us": 100,
          "secondary_rtt_us": 400, "secondary_jitter_us": 100}


def value_of(args, flag):
    return args[args.index(flag) + 1] if flag in args else None


def values_of(args, flag):
    return [args[index + 1] for index, arg in enumerate(args) if arg == flag]


def lab_state() -> dict:
    nodes = {}
    for index, node in enumerate(egress.make_topology()["nodes"], 10):
        nodes[node["name"]] = {**node, "public_ipv4": f"198.51.100.{index}",
                               "vlan_ipv4": (node.get("vlan_ipv4") or "").split("/")[0] or None}
    return {"run_id": "egrtest", "hourly_usd": 0.0, "nodes": nodes, "slots": {}}


class Topology(unittest.TestCase):
    def test_dedicated_cost_and_roles(self):
        topology = egress.make_topology()
        for node in topology["nodes"]:
            self.assertTrue(node["type"].startswith("g6-dedicated-"), node["name"])
        self.assertEqual(len(topology["nodes"]), 10)
        self.assertAlmostEqual(egress.hourly_usd(topology), 0.702)
        self.assertLessEqual(egress.hourly_usd(topology) * egress.BILLED_HOURS,
                             egress.LAB_CEILING_USD)
        self.assertLessEqual(len(topology["nodes"]), egress.MAX_NODES)
        types = {node["name"]: node["type"] for node in topology["nodes"]}
        self.assertEqual(types[egress.F4], "g6-dedicated-4")
        self.assertEqual(types[egress.F2], "g6-dedicated-2")
        self.assertEqual(types["contrib-lon"], "g6-dedicated-4")
        # The committed topology is copied, not edited.
        self.assertIn("lon-edge-1", egress.BASE_TOPOLOGY.read_text())


@unittest.skipUnless(COMPILER.is_file(), "needs target/release/needletail-compile")
class Render(unittest.TestCase):
    def setUp(self):
        self.dir = pathlib.Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.dir, True)
        for target, name, value in ((deploy, "SETTINGS_FILE", self.dir / "settings.json"),
                                    (deploy, "HUNT_FILE", self.dir / "ecmp-ports.json"),
                                    (deploy.common, "ARTIFACT_DIR", self.dir)):
            patcher = mock.patch.object(target, name, value)
            patcher.start()
            self.addCleanup(patcher.stop)

    def render(self, item: dict) -> dict:
        (self.dir / "settings.json").unlink(missing_ok=True)
        state = lab_state()
        with redirect_stderr(io.StringIO()):
            settings = deploy.load_settings(egress.cell_settings(item, set(state["nodes"])))
            active = deploy.active_state(state, settings)
            program = deploy.build_program(active, settings, ROUTES)
            plan = deploy.compile_plan(program)
            rendered = deploy.render(active, settings, plan)
        return {name: entry["args"] for name, entry in rendered.items()}

    def forwards(self, args, name):
        return [value.split("=", 1)[1] for value in values_of(args[name], "--relay-forward")]

    def test_the_fan_out_follows_the_sinks_in_service(self):
        for spec in egress.CELLS:
            item = egress.cell_item(spec)
            if item["kind"] != "mesh":
                continue
            args = self.render(item)
            sinks = {egress.SINKS[child] for child in item["children"]}
            served = {name for name in args if name in egress.SINKS.values()}
            self.assertEqual(served, sinks, item["name"])
            # Each sink takes F4 as its primary and F2 as its secondary.
            for sink in sinks:
                self.assertEqual(value_of(args[sink], "--relay-primary-id"), egress.F4)
                self.assertEqual(value_of(args[sink], "--relay-secondary-id"), egress.F2)
            source = [target for target in self.forwards(args, egress.F4) if target.endswith(",source")]
            repair = [target for target in self.forwards(args, egress.F2) if target.endswith(",repair")]
            self.assertEqual(len(source), len(sinks), item["name"])
            self.assertEqual(len(repair), len(sinks), item["name"])
            # The London sink over the VLAN, the far ones over the public net.
            vlan = [target for target in source if target.startswith("10.78.1.")]
            self.assertEqual(len(vlan), 1 if "lon" in item["children"] else 0, item["name"])
            self.assertEqual(value_of(args[egress.F4], "--send-pacing"), str(item["pacing"]))

    def render_settings(self, overrides: list[str]) -> dict:
        (self.dir / "settings.json").unlink(missing_ok=True)
        state = lab_state()
        with redirect_stderr(io.StringIO()):
            settings = deploy.load_settings(overrides)
            active = deploy.active_state(state, settings)
            plan = deploy.compile_plan(deploy.build_program(active, settings, ROUTES))
            rendered = deploy.render(active, settings, plan)
        return {name: entry["args"] for name, entry in rendered.items()}

    def test_smoothing_decimal_pacing_and_the_first_forwarder(self):
        args = self.render_settings(["video_smooth_fraction=0.8", "video_smooth_tick_us=1000",
                                     "video_smooth_min_datagrams=32", "send_pacing=1.3"])
        contrib = args["contrib-lon"]
        self.assertEqual(value_of(contrib, "--relay-video-smooth-fraction"), "0.8")
        self.assertEqual(value_of(contrib, "--relay-video-smooth-tick-us"), "1000")
        self.assertEqual(value_of(contrib, "--relay-video-smooth-min-datagrams"), "32")
        self.assertEqual(value_of(args[egress.F4], "--send-pacing"), "1.3")
        self.assertEqual(deploy.class_plan({**deploy.DEFAULT_SETTINGS, "send_pacing": 1.3})
                         ["host_qdisc"], "fq")
        off = self.render_settings(["video_smooth_fraction=0", "send_pacing=0"])
        self.assertEqual(value_of(off["contrib-lon"], "--relay-video-smooth-fraction"), "0")
        self.assertEqual(value_of(off[egress.F4], "--send-pacing"), "0")
        # None renders nothing (the binary's default).
        self.assertNotIn("--relay-video-smooth-fraction", self.render_settings([])["contrib-lon"])
        for bad in (["video_smooth_fraction=1.5"], ["send_pacing=-1"], ["send_pacing=fast"]):
            with self.assertRaises(SystemExit), redirect_stderr(io.StringIO()):
                self.render_settings(bad)
        # F2 as the first forwarder: every sink takes it as its primary.
        swapped = self.render_settings([f"first_forwarder={egress.F2}"])
        for sink in egress.SINKS.values():
            self.assertEqual(value_of(swapped[sink], "--relay-primary-id"), egress.F2, sink)
            self.assertEqual(value_of(swapped[sink], "--relay-secondary-id"), egress.F4, sink)
        with self.assertRaises(SystemExit), redirect_stderr(io.StringIO()):
            self.render_settings(["first_forwarder=lon-sink-a"])

    def test_a_first_forwarder_is_never_held_out(self):
        state = lab_state()
        for name in (egress.F4, egress.F2, "contrib-lon"):
            with self.assertRaises(SystemExit), redirect_stderr(io.StringIO()):
                deploy.active_state(state, {"standby_distributors": [name]})
        held = deploy.active_state(state, {"standby_distributors": ["syd-dist-a"]})
        self.assertNotIn("syd-dist-a", held["nodes"])
        self.assertIn("syd-dist-a", held["roster"])


class Plan(unittest.TestCase):
    def test_run2_cells(self):
        names = [spec["name"] for spec in egress.RUN2_CELLS]
        self.assertEqual(names[0], "R2-a-F4-c4-s0")
        self.assertEqual(len(set(names)), len(names))
        base = egress.cell_item2(egress.RUN2_CELLS[0])
        settings = dict(item.split("=", 1) for item in egress.cell_settings(base, {
            node for node in egress.SINKS.values()}))
        self.assertEqual(settings["video_smooth_fraction"], "0")
        self.assertEqual(settings["send_pacing"], "0")
        self.assertEqual(settings["first_forwarder"], egress.F4)
        self.assertEqual(json.loads(settings["standby_distributors"]), ["fra-dist-a", "lon-sink-a"])
        best = egress.cell_item2(next(spec for spec in egress.RUN2_CELLS if spec.get("best")),
                                 {"smooth": 0.8, "pacing": 1.3})
        self.assertEqual((best["smooth"], best["pacing"]), (0.8, 1.3))
        f2 = egress.cell_item2(next(spec for spec in egress.RUN2_CELLS if spec["sender"] == "F2"))
        self.assertEqual((f2["sender"], f2["first_forwarder"]), (egress.F2, egress.F2))
        tick = egress.cell_item2(next(spec for spec in egress.RUN2_CELLS if spec.get("tick")))
        self.assertIn("video_smooth_tick_us=1000", egress.cell_settings(tick, set()))
        # Run 2 never drops F4 at the sinks (F2 is the primary instead).
        self.assertNotIn("DROP", egress.block_command(None))
        self.assertLessEqual(18 + len(names) * egress.CELL_EXPECTED_S / 60, egress.PLAN_END_MINUTE)

    def test_cells(self):
        names = [spec[0] for spec in egress.CELLS]
        self.assertEqual(names[:4], ["F4-c1", "F4-c2", "F4-c3", "F4-c4"])
        self.assertEqual(len(set(names)), len(names))
        for spec in egress.CELLS:
            item = egress.cell_item(spec)
            self.assertEqual(item["seconds"], 180)
            self.assertEqual(item["restart"], item["kind"] == "mesh")
        item = egress.cell_item(egress.CELLS[1])
        self.assertEqual(egress.held_out(item["children"]),
                         ["ams-dist-a", "fra-dist-a", "lon-sink-a", "syd-dist-a"])
        self.assertIn("-s 192.0.2.4 -p udp -j DROP", egress.block_command("192.0.2.4"))
        self.assertNotIn("DROP", egress.block_command(None))



COMPARE = pathlib.Path(os.environ.get("NEEDLETAIL_COMPARE_ROOT",
                                      str(deploy.common.WORKSPACE / "needletail-compare")))


@unittest.skipUnless((COMPARE / "target" / "ntcmp").is_file(), "needs the referee's checkout")
class Dry(unittest.TestCase):
    def test_a_dry_run(self):
        environment = {**os.environ, "NEEDLETAIL_COMPARE_ROOT": str(COMPARE),
                       "NEEDLETAIL_DATA_ROOT": tempfile.mkdtemp()}
        self.addCleanup(shutil.rmtree, environment["NEEDLETAIL_DATA_ROOT"], True)
        result = subprocess.run([sys.executable, str(HERE / "linode-egress-isolate.py"), "run",
                                 "--dry", "--run-id", "egrtestdry"], capture_output=True,
                                text=True, env=environment, timeout=300)
        self.addCleanup(shutil.rmtree, egress.OUT / "egrtestdry", True)
        self.assertEqual(result.returncode, 0, result.stdout[-2000:] + result.stderr[-2000:])
        text = result.stdout
        self.assertIn("--allow-egress-over", text)
        self.assertIn("--separate-hosts", text)
        self.assertIn("standby_distributors=", text)
        self.assertIn("cell R2-g3-F2-c4-s8-p13", text)
        self.assertIn("first_forwarder=lon-dist-b", text)
        self.assertIn("video_smooth_fraction=0.8", text)
        self.assertIn("send_pacing=1.3", text)
        self.assertIn("the 1 ms sampler of eth0", text)
        self.assertLess(text.index("# collect"), text.index("# down"))


def sample(t, tx, cpu_busy=10, softirq=1, steal=0):
    total = 1000
    busy = cpu_busy * 10
    return {"t": t, "net": {"eth0": [tx, 0, 0, 0, 0, 0], "eth1": [0, 0, 0, 0, 0, 0]},
            "cpu": {"cpu0": [int(t * busy), 0, 0, int(t * (total - busy)), 0, 0,
                             int(t * softirq * 10), int(t * steal * 10)]},
            "udp": [0, 0, 0], "qdisc": [{"root": True, "drops": 0, "requeues": int(t), "backlog": 0}]}


class Report(unittest.TestCase):
    def test_a_dip_is_found(self):
        samples, tx = [], 0
        for step in range(600):
            t = step / 10
            rate = 1000e6 if not 30 <= t < 36 else 500e6
            tx += int(rate / 8 / 10)
            samples.append(sample(t, tx))
        series = report.rate_series(samples, "eth0")
        self.assertAlmostEqual(report.statistics.median(r for _, r in series), 1000, delta=5)
        found = report.dips(series)
        self.assertEqual(found["count"], 1)
        self.assertIn(found["longest_s"], (5, 6, 7))
        self.assertAlmostEqual(found["deepest"], 0.5, delta=0.05)
        self.assertEqual(report.qdisc(samples)["requeues"], 59)

    def test_sink_lateness_and_bursts(self):
        published = {seq: 1_000_000 + seq * 41_667 for seq in range(100)}
        arrived = {seq: at + 50_000 + (300_000 if seq == 40 else 0)
                   for seq, at in published.items() if seq != 70}
        figures = report.lateness(arrived, published, 0, 10**9)
        self.assertEqual(figures["missing"], 1)
        self.assertEqual(figures["max_ms"], 300.0)
        self.assertEqual(figures["late_over_200ms"], 1)
        directory = pathlib.Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, directory, True)
        (directory / "r.txt").write_text("".join(
            f"{n} {n * 41_666_000} {n * 41_666_000 + 3_000_000} "
            f"{n * 41_666_000 + (9_000_000 if n == 5 else 5_000_000)} {988 if n == 7 else 989} 989\n"
            for n in range(50)))
        bursts = report.burst_lateness(directory / "r.txt")
        self.assertEqual(bursts["bursts"], 50)
        self.assertEqual(bursts["incomplete"], 1)
        self.assertEqual(bursts["max_ms"], 4.0)


if __name__ == "__main__":
    unittest.main()
