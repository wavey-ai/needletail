#!/usr/bin/env python3
"""The egress isolation lab: what public egress one London forwarder
sustains without the 4-9 s send dips of cmpd9, whether pacing removes them,
whether the VLAN interface is touched, whether a bigger plan helps, and
whether it is the host (a second node on another host, a plain UDP
generator).

    linode-egress-isolate.py plan [--run-id ID]
    linode-egress-isolate.py run --budget-usd B [--spent-before-usd S] [--run-id ID] [--dry]
    linode-egress-isolate.py cells --names A,B [--suffix S] [--dry]
    linode-egress-isolate.py collect [--dry]
    linode-egress-isolate.py down [--dry]

The lab (make_topology, written into the run's directory from a copy of
deploy/low-latency/topology-4k-iso.json, which is not edited): in London the
contributor (g6-dedicated-4) alone, the source host lon-src (-4), the two
first forwarders lon-dist-a = F4 (g6-dedicated-4) and lon-dist-b = F2 (-2),
on different physical hosts (the lab tool's --separate-hosts), and a London
sink lon-sink-a (-2) on the VLAN; far sinks ams-dist-a, new-dist-a,
tok-dist-a, syd-dist-a (-2 each; Sydney optional). Every sink is a
distributor of its site, the first by name, so the merged topology makes it
a compiled child with lon-dist-a (F4) as its primary (full copies) and
lon-dist-b (F2) as its secondary (repair lane only); each sink measures by
its own hop journal (the part's arrival) against the contributor's.

How a cell sets one forwarder's fan-out:
  F4  the sinks not in the cell are held out of the compiled program and
      stopped (deploy setting standby_distributors), so F4 sends exactly
      one full copy to each sink in the cell (and F2 a repair lane to each)
  F2  the same, and on every sink in the cell F4's datagrams are dropped at
      the sink's input (iptables chain NTEGR), so the sink's failover
      controller promotes its secondary: F2 then sends the full copies (F4
      still sends its copies, into the drop; it is not the node measured)
A generator cell stops the 4K source (the mesh idles) and sends from the
same node to the same sinks at the same total rate: iperf3 (smooth, -b per
child) or the burst sender BURST_PY (1.3 MB every 41.7 ms per child, UDP
GSO messages, optionally paced by SO_MAX_PACING_RATE), received by
RECEIVE_PY on each sink (per burst: first and last arrival).

Every cell restarts the mesh (`deploy restart --roles distributor,contributor`,
every knob given), then 3 minutes are measured. On F2 and F4 the sampler
FAST_PY writes every 100 ms: transmit and receive bytes and packets of every
interface, /proc/stat per CPU (softirq, steal), the Udp counters, every
qdisc (tc -s -j: bytes, drops, requeues, backlog), each thread of av-mesh,
iperf3 and the burst sender (CPU ticks, last CPU), and every 500 ms the
interface's ethtool -S. Beside it the referee's 1 s samplers on every node
(/api/mesh/local: the fast plane's would_block and child_send_defer
deferred/expired) and the stall hunt's extra sampler. Each cell's hop
journals (stream 1 since the cell's source started), /api/node and
/api/mesh/local of every node, kernel counter snapshots at both ends and
the samplers' new lines go into the step's directory and the run archive
as the cell ends.

The lab's egress plan is over its limit by design (F4 is planned at five
full copies, 1,235 Mbit/s, against 1,200 for a g6-dedicated-4): `up` is
given --allow-egress-over, and the archive's notes say so.
"""

from __future__ import annotations

import argparse
import datetime as dt
import importlib.util
import io
import json
import os
import pathlib
import shlex
import signal
import statistics
import sys
import tarfile
import threading
import time

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import small_mesh_common as common  # noqa: E402


def _load(name: str, path: pathlib.Path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


iso = _load("egress_iso_base", HERE / "linode-4k-isolate.py")
ROOT = common.ROOT
BASE_TOPOLOGY = ROOT / "deploy" / "low-latency" / "topology-4k-iso.json"
OUT = ROOT / "target" / "egress-iso"
STATE = common.QUALIFICATION_ROOT / "egress-lab.json"
REPORT_TOOL = HERE / "compare" / "egress-report.py"
REMOTE = "/var/lib/needletail-runs/egress"
# Which plan `run` runs: run2 (the smooth fix) by default since 26 Nov 07:30.
PLAN = "run2"
MAX_HOURLY_USD = 0.75
MAX_NODES = 10
WATCHDOG_HOURS = 1.95
BILLED_HOURS = 2
LAB_CEILING_USD = 3.0
COLLECT_TIMEOUT_S = 240
# No cell starts unless it ends by this minute after `up` began (expected
# length plus FIT_MARGIN_S); collect and down follow inside the second
# billed hour and well before the watchdog (117 min; its collect from ~108).
PLAN_END_MINUTE = 100
FIT_MARGIN_S = 60
WINDOW_S = 180
# The source starts this long before the measured window (contributor
# restarted by the restart; F2's promotion needs 100 ms of silence and a
# 300 ms warm).
LEAD_S = 15
RUNGS = {"247": ("2160p240", 247.4), "164": ("2160p160", 163.8)}
F4, F2 = "lon-dist-a", "lon-dist-b"
SENDERS = {"F4": F4, "F2": F2}
# The sinks by their short name, in the order a fan-out takes them: the
# long-haul ones first (New York, Tokyo, Sydney), then Amsterdam.
SINKS = {"new": "new-dist-a", "tok": "tok-dist-a", "syd": "syd-dist-a", "ams": "ams-dist-a",
         "fra": "fra-dist-a", "lon": "lon-sink-a"}
PUBLIC_ORDER = ("new", "tok", "syd", "ams", "fra")
BURST_BYTES = 1_300_000
BURST_PERIOD_S = 1.0 / 24.0
GEN_PORT = 5301
IPERF_PORT = 5201
CONTROL_ROLES = "distributor,contributor"

# The cells in priority order: (name, sender, kind, rung, children, pacing).
# kind: mesh, burst (the burst generator), smooth (iperf3).
CELLS = (
    ("F4-c1", "F4", "mesh", "247", ("new",), 0),
    ("F4-c2", "F4", "mesh", "247", ("new", "tok"), 0),
    ("F4-c3", "F4", "mesh", "247", ("new", "tok", "syd"), 0),
    ("F4-c4", "F4", "mesh", "247", ("new", "tok", "syd", "ams"), 0),
    ("F4-c4-p4", "F4", "mesh", "247", ("new", "tok", "syd", "ams"), 4),
    ("F4-c3-p4", "F4", "mesh", "247", ("new", "tok", "syd"), 4),
    ("G-F4-burst4", "F4", "burst", "247", ("new", "tok", "syd", "ams"), 0),
    ("G-F4-smooth4", "F4", "smooth", "247", ("new", "tok", "syd", "ams"), 0),
    ("F4-c3v1", "F4", "mesh", "247", ("new", "tok", "syd", "lon"), 0),
    ("G-F4-vlan4", "F4", "burst", "247", ("lon", "lon", "lon", "lon"), 0),
    ("F4-c4-164", "F4", "mesh", "164", ("new", "tok", "syd", "ams"), 0),
    ("F2-c2", "F2", "mesh", "247", ("new", "tok"), 0),
    ("F2-c3", "F2", "mesh", "247", ("new", "tok", "syd"), 0),
    ("F2-c4", "F2", "mesh", "247", ("new", "tok", "syd", "ams"), 0),
    ("F2-c4-p4", "F2", "mesh", "247", ("new", "tok", "syd", "ams"), 4),
    ("G-F2-burst4", "F2", "burst", "247", ("new", "tok", "syd", "ams"), 0),
)
# Cells added during egr11260339, run by `cells`: send_pacing in this build
# keeps each socket's first rate (its measured egress reads 0), so pacing is
# tested with the generator's own SO_MAX_PACING_RATE at 4x per socket; and
# 164 at three children (the egress of two children at 247).
EXTRA_CELLS = (
    ("G-F4-burst4-p4", "F4", "burst", "247", ("new", "tok", "syd", "ams"), 4),
    ("F4-c3-164", "F4", "mesh", "164", ("new", "tok", "syd"), 0),
    ("G-F4-burst3", "F4", "burst", "247", ("new", "tok", "syd"), 0),
    ("F4-c2-again", "F4", "mesh", "247", ("new", "tok"), 0),
    ("G-F2-smooth4", "F2", "smooth", "247", ("new", "tok", "syd", "ams"), 0),
    ("G-F2-burst4-p4", "F2", "burst", "247", ("new", "tok", "syd", "ams"), 4),
)
CELL_EXPECTED_S = 40 + LEAD_S + WINDOW_S + 25
RUN1_CELLS = CELLS

# Run 2 (26 Nov, the smooth fix: av-contrib cacf264, av-mesh ee8c0ac): cells
# as dicts. smooth: --relay-video-smooth-fraction (0: the pushed send);
# tick: -tick-us; pacing: --send-pacing (with a root fq). Names ending "?"
# are decided in the run (plan_run2): the baseline's repeat, the best
# setting of b and c.
C4 = ("new", "tok", "syd", "ams")
RUN2_CELLS = (
    {"name": "R2-a-F4-c4-s0", "sender": "F4", "children": C4, "smooth": 0, "pacing": 0},
    {"name": "R2-b1-F4-c4-s8", "sender": "F4", "children": C4, "smooth": 0.8, "pacing": 0},
    {"name": "R2-b2-F4-c4-s8", "sender": "F4", "children": C4, "smooth": 0.8, "pacing": 0},
    {"name": "R2-c1-F4-c4-s8-p13", "sender": "F4", "children": C4, "smooth": 0.8, "pacing": 1.3},
    {"name": "R2-c2-F4-c4-s8-p13", "sender": "F4", "children": C4, "smooth": 0.8, "pacing": 1.3},
    {"name": "R2-d-F4-c4v1-best", "sender": "F4", "children": C4 + ("lon",), "best": True},
    {"name": "R2-e-F4-c3-best", "sender": "F4", "children": C4[:3], "best": True},
    {"name": "R2-f-F4-c4-s8-t1000", "sender": "F4", "children": C4, "smooth": 0.8, "pacing": 0,
     "tick": 1000},
    {"name": "R2-g1-F2-c4-s0", "sender": "F2", "children": C4, "smooth": 0, "pacing": 0},
    {"name": "R2-g2-F2-c4-s8", "sender": "F2", "children": C4, "smooth": 0.8, "pacing": 0},
    {"name": "R2-g3-F2-c4-s8-p13", "sender": "F2", "children": C4, "smooth": 0.8, "pacing": 1.3},
    {"name": "R2-h-F4-c5-best", "sender": "F4", "children": C4 + ("fra",), "best": True},
    # Added in egr11260707 (run by `cells`): three copies stalled with the
    # best setting, so the clean level is looked for at two.
    {"name": "R2-i-F4-c2-best", "sender": "F4", "children": C4[:2], "best": True},
    {"name": "R2-j-F4-c2-s0", "sender": "F4", "children": C4[:2], "smooth": 0, "pacing": 0},
)
SMOOTH_TICK_US = 250
SMOOTH_MIN_DATAGRAMS = 32

# The sender's 100 ms sampler (python3 on F2, F4 and the contributor).
FAST_PY = r'''
import glob, json, os, subprocess, sys, time
out = open(sys.argv[1], "a", buffering=1)
period = 0.1
def read(path):
    try:
        return open(path).read()
    except OSError:
        return ""
def ifaces():
    return [n for n in os.listdir("/sys/class/net") if n != "lo"]
def pids():
    found = []
    for path in glob.glob("/proc/[0-9]*/comm"):
        name = read(path).strip()
        if name in ("av-mesh", "av-contrib", "iperf3") or (name == "python3" and "burst" in read(path[:-4] + "cmdline")):
            found.append(path.split("/")[2])
    return found
api = sys.argv[2] if len(sys.argv) > 2 else ""
import ssl, urllib.request
context = ssl.create_default_context()
context.check_hostname = False
context.verify_mode = ssl.CERT_NONE
def find(value, key):
    if isinstance(value, dict):
        if key in value:
            return value[key]
        for item in value.values():
            found = find(item, key)
            if found is not None:
                return found
    elif isinstance(value, list):
        for item in value:
            found = find(item, key)
            if found is not None:
                return found
    return None
names, tick, ethtool = ifaces(), 0, {}
next_t = time.time()
while True:
    next_t += period
    tick += 1
    item = {"t": round(time.time(), 4), "net": {}, "cpu": {}}
    for n in names:
        s = f"/sys/class/net/{n}/statistics/"
        item["net"][n] = [int(read(s + k) or 0) for k in ("tx_bytes", "tx_packets", "rx_bytes", "rx_packets", "tx_dropped", "tx_errors")]
    for line in read("/proc/stat").splitlines():
        if line.startswith("cpu") and line[3:4].isdigit():
            w = line.split()
            item["cpu"][w[0]] = [int(x) for x in w[1:9]]
    snmp = read("/proc/net/snmp").splitlines()
    for a, b in zip(snmp, snmp[1:]):
        if a.startswith("Udp:") and b.startswith("Udp:"):
            keys, vals = a.split()[1:], [int(x) for x in b.split()[1:]]
            row = dict(zip(keys, vals))
            item["udp"] = [row.get("SndbufErrors", 0), row.get("RcvbufErrors", 0), row.get("OutDatagrams", 0)]
            break
    try:
        q = json.loads(subprocess.run(["tc", "-s", "-j", "qdisc", "show"], capture_output=True, text=True, timeout=1).stdout or "[]")
        item["qdisc"] = [{"dev": x.get("dev"), "kind": x.get("kind"), "handle": x.get("handle"), "root": bool(x.get("root")),
                          "bytes": x.get("bytes"), "packets": x.get("packets"), "drops": x.get("drops"),
                          "requeues": x.get("requeues"), "backlog": x.get("backlog"), "qlen": x.get("qlen")} for x in q]
    except Exception:
        pass
    if tick % 10 == 1:
        threads_pids = pids()
    item["threads"] = {}
    for pid in threads_pids:
        for task in glob.glob(f"/proc/{pid}/task/*"):
            stat = read(task + "/stat")
            if not stat:
                continue
            comm = stat[stat.index("(") + 1:stat.rindex(")")].replace(" ", "_")
            f = stat[stat.rindex(")") + 2:].split()
            item["threads"][task.rsplit("/", 1)[1]] = [comm, int(f[11]) + int(f[12]), int(f[36])]
    if tick % 5 == 1:
        for n in names:
            text = subprocess.run(["ethtool", "-S", n], capture_output=True, text=True, timeout=1).stdout
            stats = {}
            for line in text.splitlines():
                k, _, v = line.strip().partition(":")
                v = v.strip()
                if v.isdigit() and ("tx" in k or "kick" in k or "drop" in k):
                    stats[k.strip()] = int(v)
            ethtool[n] = stats
        item["ethtool"] = ethtool
        if api:
            url, key = api.split("|")
            try:
                with urllib.request.urlopen(url, timeout=0.3, context=context) as response:
                    item["api"] = {key: find(json.loads(response.read()), key)}
            except Exception as error:
                item["api"] = {"error": str(error)[:80]}
    out.write(json.dumps(item, separators=(",", ":")) + "\n")
    time.sleep(max(0.0, next_t - time.time()))
'''

# The ~1 ms transmit sampler of one interface during a cell's window: one
# line "unix_ns tx_bytes" a read, a read about every 1 ms.
FINE_PY = r'''
import sys, time
iface, seconds, out = sys.argv[1], float(sys.argv[2]), open(sys.argv[3], "w", buffering=1 << 20)
f = open(f"/sys/class/net/{iface}/statistics/tx_bytes")
end = time.time() + seconds
last = None
while time.time() < end:
    f.seek(0)
    value = f.read().strip()
    now = time.time_ns()
    out.write(f"{now} {value}\n")
    time.sleep(0.0008)
out.close()
'''

# The burst generator: every 41.7 ms, BURST_BYTES to each destination as
# UDP GSO messages of 1,316-byte datagrams (header: burst, index, count,
# send_ns); one socket a destination; optional SO_MAX_PACING_RATE. Writes
# one line a burst a destination: dest seq t_ns handed_ns (the time the
# kernel took the whole burst).
BURST_PY = r'''
import socket, struct, sys, time
dests = [(d.split(":")[0], int(d.split(":")[1])) for d in sys.argv[1].split(",")]
seconds, pace_bps, out = float(sys.argv[2]), int(sys.argv[3]), open(sys.argv[4], "w", buffering=1)
size, period, seg = 1300000, 1.0 / 24.0, 1316
count = -(-size // seg)
socks = []
for host, port in dests:
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 16 << 20)
    if pace_bps:
        s.setsockopt(socket.SOL_SOCKET, 47, pace_bps // 8)
    gso = True
    try:
        s.setsockopt(17, 103, seg)
    except OSError:
        gso = False
    s.connect((host, port))
    socks.append((s, gso))
per = 49
buf = bytearray(seg * per)
start, n = time.time(), 0
out.write(f"# gso {[g for _, g in socks]} pace_bps {pace_bps} count {count}\n")
while time.time() - start < seconds:
    due = start + n * period
    now = time.time()
    if due > now:
        time.sleep(due - now)
    t_ns = time.time_ns()
    for d, (s, gso) in enumerate(socks):
        i = 0
        while i < count:
            k = min(per if gso else 1, count - i)
            for j in range(k):
                struct.pack_into("!IIIq", buf, j * seg, n, i + j, count, t_ns)
            s.send(memoryview(buf)[:k * seg])
            i += k
        out.write(f"{d} {n} {t_ns} {time.time_ns() - t_ns}\n")
    n += 1
'''

# A sink's receiver of the burst generator: one line a burst (seq sent_ns
# first_ns last_ns got expected) once a later burst has begun.
RECEIVE_PY = r'''
import socket, struct, sys, time
port, seconds, out = int(sys.argv[1]), float(sys.argv[2]), open(sys.argv[3], "w", buffering=1)
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 64 << 20)
s.bind(("0.0.0.0", port))
s.settimeout(1.0)
buf = bytearray(2048)
bursts, done, end = {}, set(), time.time() + seconds
def flush(limit):
    for seq in sorted(k for k in bursts if k < limit):
        b = bursts.pop(seq)
        out.write(f"{seq} {b[0]} {b[1]} {b[2]} {b[3]} {b[4]}\n")
        done.add(seq)
while time.time() < end:
    try:
        n = s.recv_into(buf)
    except socket.timeout:
        continue
    now = time.time_ns()
    if n < 20:
        continue
    seq, idx, count, sent = struct.unpack_from("!IIIq", buf)
    if seq in done:
        continue
    b = bursts.get(seq)
    if b is None:
        bursts[seq] = [sent, now, now, 1, count]
        flush(seq - 2)
    else:
        b[2] = now
        b[3] += 1
flush(1 << 40)
'''


def make_topology() -> dict:
    """The lab's topology: a copy of the committed 4k-iso topology with its
    London mesh replaced by F4 and F2, the London VLAN sink and the far
    sinks."""
    topology = json.loads(BASE_TOPOLOGY.read_text())
    keep = {node["name"]: node for node in topology["nodes"]
            if node["name"] in ("contrib-lon", "lon-src")}
    london = lambda name, kind, vlan: {"name": name, "role": "distributor", "site": "london",  # noqa: E731
                                       "region": "gb-lon", "type": kind, "vlan_ipv4": vlan}
    far = lambda name, site, region, vlan: {"name": name, "role": "distributor", "site": site,  # noqa: E731
                                            "region": region, "type": "g6-dedicated-2",
                                            "vlan_ipv4": vlan}
    nodes = [keep["contrib-lon"], keep["lon-src"],
             london(F4, "g6-dedicated-4", "10.78.1.11/24"),
             london(F2, "g6-dedicated-2", "10.78.1.12/24"),
             london("lon-sink-a", "g6-dedicated-2", "10.78.1.21/24"),
             far("ams-dist-a", "amsterdam", "nl-ams", "10.78.5.11/24"),
             far("new-dist-a", "newyork", "us-east", "10.78.2.11/24"),
             far("tok-dist-a", "tokyo", "ap-northeast", "10.78.3.11/24"),
             far("syd-dist-a", "sydney", "ap-southeast", "10.78.4.11/24"),
             far("fra-dist-a", "frankfurt", "eu-central", "10.78.6.11/24")]
    return {
        "description": (
            "The egress isolation lab (26 Nov 2026, after cmpd9's first-hop send dips), a copy of "
            "topology-4k-iso.json extended: London contributor and source host (g6-dedicated-4), "
            "the two first forwarders lon-dist-a = F4 (g6-dedicated-4) and lon-dist-b = F2 "
            "(g6-dedicated-2) on different physical hosts, a London VLAN sink and one sink in "
            "Amsterdam, New York, Tokyo and Sydney (g6-dedicated-2 each), every sink the first "
            "distributor of its site (primary F4, secondary F2). Its egress plan is over the limit "
            "by design (F4 at five full copies): up is given --allow-egress-over. Written by "
            "scripts/linode-egress-isolate.py make_topology."),
        "image": topology.get("image", "linode/debian13"),
        "iso": {"shapes": {}, "video_ports": "23000-23999"},
        "egress": {"senders": SENDERS, "sinks": SINKS},
        "nodes": nodes,
    }


def hourly_usd(topology: dict) -> float:
    return round(sum(iso.HOURLY[node["type"]] for node in topology["nodes"]), 4)


def cell_item2(spec: dict, best: dict | None = None, suffix: str = "") -> dict:
    """A run-2 cell: a mesh cell at 247 with its smoothing and pacing (a
    "best" cell takes the setting plan_run2 chose)."""
    spec = {**spec, **(best or {})} if spec.get("best") else spec
    item = cell_item((spec["name"], spec["sender"], "mesh", "247", spec["children"],
                      spec.get("pacing", 0)), suffix)
    item.update({"smooth": spec.get("smooth", 0.8), "tick": spec.get("tick", SMOOTH_TICK_US),
                 "first_forwarder": SENDERS[spec["sender"]], "run": 2})
    return item


def cell_item(spec: tuple, suffix: str = "") -> dict:
    name, sender, kind, rung, children, pacing = spec
    return {"name": name + (f"-{suffix}" if suffix else ""), "sender_key": sender,
            "sender": SENDERS[sender], "plan": "d4" if sender == "F4" else "d2", "kind": kind,
            "rung": rung, "clip": RUNGS[rung][0], "mbit": RUNGS[rung][1],
            "children": list(children), "pacing": pacing, "seconds": WINDOW_S, "scored": True,
            "restart": kind == "mesh", "guard_mb": iso.RSS_GUARD_MB}


def held_out(children: list[str]) -> list[str]:
    """The sinks not in the cell: held out of the program."""
    wanted = {SINKS[child] for child in children}
    return sorted(node for node in SINKS.values() if node not in wanted)


def cell_settings(item: dict, present: set[str]) -> list[str]:
    """The `--set` values of a mesh cell: every knob it may change."""
    held = [name for name in held_out(item["children"]) if name in present]
    out = [f"standby_distributors={json.dumps(held, separators=(',', ':'))}",
           f"send_pacing={item['pacing']}", "part_repair_group=off"]
    if item.get("run") == 2:
        out += [f"first_forwarder={item['first_forwarder']}",
                f"video_smooth_fraction={item['smooth']}",
                f"video_smooth_tick_us={item['tick']}",
                f"video_smooth_min_datagrams={SMOOTH_MIN_DATAGRAMS}"]
    return out


def block_command(address: str | None) -> str:
    """A sink's drop of F4's datagrams (F2 cells), or none."""
    base = ("iptables -N NTEGR 2>/dev/null; iptables -F NTEGR; "
            "iptables -C INPUT -j NTEGR 2>/dev/null || iptables -I INPUT 1 -j NTEGR; ")
    if address is None:
        return base + "true"
    return base + f"iptables -A NTEGR -s {address} -p udp -j DROP; iptables -L NTEGR -n | grep -c DROP"


def install_files() -> str:
    """The sampler, the generator and the receiver into REMOTE on a node."""
    return (f"mkdir -p {REMOTE} && cat >{REMOTE}/fast.py <<'EOS'\n{FAST_PY}EOS\n"
            f"cat >{REMOTE}/burst.py <<'EOS'\n{BURST_PY}EOS\n"
            f"cat >{REMOTE}/receive.py <<'EOS'\n{RECEIVE_PY}EOS\n"
            f"cat >{REMOTE}/fine.py <<'EOS'\n{FINE_PY}EOS\n"
            "command -v iperf3 >/dev/null || { export DEBIAN_FRONTEND=noninteractive; "
            "apt-get install -y -q iperf3 >/dev/null 2>&1 || { apt-get update -q >/dev/null; "
            "apt-get install -y -q iperf3 >/dev/null; }; }; command -v iperf3")


def fast_start(api: str) -> str:
    """The 100 ms sampler, with the node's API field to read every 500 ms."""
    return (f"[ -f {REMOTE}/fast.pid ] && kill $(cat {REMOTE}/fast.pid) 2>/dev/null; "
            f"(setsid nohup python3 {REMOTE}/fast.py {REMOTE}/fast.ndjson {shlex.quote(api)} "
            f">{REMOTE}/fast.err 2>&1 </dev/null & echo $! >{REMOTE}/fast.pid)")


FAST_API = {"forwarder": "https://127.0.0.1:19444/api/node|send_pacing",
            "contributor": "https://127.0.0.1:19443/api/status|smooth"}
INCREMENT_FILES = iso.SAMPLER_FILES[:-1] + (f"{REMOTE}/extra.log", f"{REMOTE}/fast.ndjson")
INCREMENT = (
    f"mkdir -p {REMOTE}/inc/out && rm -f {REMOTE}/inc/out/*; "
    f"for f in {' '.join(INCREMENT_FILES)}; do [ -f \"$f\" ] || continue; "
    "b=$(basename $f); o=$(cat " + REMOTE + "/inc/$b.off 2>/dev/null || echo 0); "
    "s=$(stat -c %s $f); [ $s -lt $o ] && o=0; "
    "tail -c +$((o + 1)) $f | head -c $((s - o)) >" + REMOTE + "/inc/out/$b; "
    "echo $s >" + REMOTE + "/inc/$b.off; done; "
    f"tar -C {REMOTE}/inc/out -czf - .")


def patch_base() -> None:
    """The base driver's module constants, this lab's."""
    for name, value in (("STATE", STATE), ("OUT", OUT), ("MAX_HOURLY_USD", MAX_HOURLY_USD),
                        ("MAX_NODES", MAX_NODES), ("WATCHDOG_HOURS", WATCHDOG_HOURS),
                        ("REMOTE", REMOTE), ("COLLECT_TIMEOUT_S", COLLECT_TIMEOUT_S),
                        ("PLAN_END_MINUTE", PLAN_END_MINUTE), ("FIT_MARGIN_S", FIT_MARGIN_S)):
        setattr(iso, name, value)


def report_module():
    return _load("egress_report", REPORT_TOOL)


class Egress(iso.Iso):
    def __init__(self, runner, topology: dict, topology_path: pathlib.Path, run_id: str,
                 budget_usd=None, spent_before_usd=None, clock=time.time, sleep=time.sleep):
        super().__init__(runner, topology, topology_path, run_id, budget_usd, spent_before_usd,
                         clock, sleep)
        self.record["schema"] = "needletail.egress-iso.v1"
        self.record["cells"] = []

    # ---- bring-up

    def up(self) -> None:
        args = ["up", "--topology", iso.relative(self.topology_path), "--run-id", self.run_id,
                "--watchdog-hours", f"{WATCHDOG_HOURS:g}",
                "--collect-timeout-s", f"{COLLECT_TIMEOUT_S:g}", "--optional-sites", "sydney,frankfurt",
                "--separate-hosts", "--allow-egress-over",
                "--budget-usd", f"{self.budget_usd:g}" if self.budget_usd is not None
                else "<budget>"]
        if self.spent_before_usd is not None:
            args += ["--spent-before-usd", f"{self.spent_before_usd:g}"]
        self.up_started = self.clock()
        self.record["up_started_unix"] = round(self.up_started, 3)
        status, _ = self.lab(*args)
        if self.runner.dry:
            return
        if status != 0:
            raise RuntimeError(f"lab up failed with status {status}")
        self.use_lab_nodes()
        self.record["up_ended_unix"] = round(self.clock(), 3)
        self.save()

    def push(self) -> None:
        status = self.deploy("push", "--remeasure", "--slow-host", "report",
                             "--set", "standby_distributors=[]", "--set", "send_pacing=0",
                             "--set", "part_repair_group=off")
        if status != 0 and not self.runner.dry:
            self.runner.say("deploy push failed: once more")
            self.wait_ssh()
            status = self.deploy("push", "--slow-host", "report",
                                 "--set", "standby_distributors=[]", "--set", "send_pacing=0",
                                 "--set", "part_repair_group=off")
        if status != 0:
            raise RuntimeError("deploy push failed")

    def media(self) -> None:
        """The two clips, the loop's PCM, ntcmp and ffmpeg on the source host."""
        source = self.purpose("source")
        clips = iso.clips_root()
        self.runner.ssh(source, f"mkdir -p {REMOTE} {iso.REMOTE_MEDIA}/clips && "
                                "{ command -v ffmpeg >/dev/null || { export "
                                "DEBIAN_FRONTEND=noninteractive; apt-get update -q >/dev/null; "
                                "apt-get install -y -q ffmpeg >/dev/null; }; }", timeout=900)
        jobs = [(source, [iso.compare_root() / "target" / "ntcmp"], "/usr/local/bin/")]
        jobs += [(source, [clips / clip], f"{iso.REMOTE_MEDIA}/clips/") for clip, _ in RUNGS.values()]
        if self.runner.dry:
            for job in jobs:
                self.runner.rsync_to(*job)
            return
        errors = []

        def one(job) -> None:
            try:
                self.runner.rsync_to(*job)
            except Exception as error:  # noqa: BLE001 - named below
                errors.append(f"{job[0]} {job[2]}: {error}")
        threads = [threading.Thread(target=one, args=(job,)) for job in jobs]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join()
        if errors:
            raise RuntimeError("media: " + "; ".join(errors))

    def tools(self) -> None:
        """The sampler, generator and receiver on every mesh node, iperf3;
        the 100 ms sampler started on F4, F2 and the contributor."""
        names = sorted(name for name, node in self.nodes.items() if node["role"] != "load")
        results = self.runner.each(names, lambda name: self.runner.ssh(
            name, install_files(), timeout=600, what="the sampler, generator, receiver; iperf3"))
        self.record["tools"] = results
        senders = [name for name in (F4, F2, "contrib-lon") if name in self.nodes]
        self.runner.each(senders, lambda name: self.runner.ssh(name, fast_start(
            FAST_API["contributor" if name == "contrib-lon" else "forwarder"]),
            what="the 100 ms sampler"))
        self.save()

    def bring_up(self) -> None:
        if self.resume:
            self.use_lab_nodes()
            self.up_started = float(self.record.get("created_unix") or self.clock())
            self.record["up_started_unix"] = self.up_started
            self.runner.say(f"resumed on the lab up since {self.elapsed() / 60:.1f} min")
        else:
            self.up()
        self.hosts("first")
        self.wait_ssh()
        self.media_beside_push()
        self.warm_table()
        self.start_samplers()
        self.tools()

    # ---- a cell

    def present(self) -> set[str]:
        return set(self.nodes)

    def sink_nodes(self, item: dict) -> list[str]:
        return sorted({SINKS[child] for child in item["children"]} & self.present())

    def blocks(self, item: dict) -> None:
        """F2 cells: F4 dropped at every sink in the cell; else no drop."""
        f4 = self.nodes.get(F4) or {}

        def one(name: str) -> None:
            address = None
            if (item["kind"] == "mesh" and item["sender_key"] == "F2" and item.get("run") != 2
                    and name in self.sink_nodes(item)):
                node = self.nodes[name]
                address = ((f4.get("vlan_ipv4") or "").split("/")[0]
                           if node.get("site") == "london" else f4.get("public_ipv4"))
            self.runner.ssh(name, block_command(address), check=False,
                            what=f"drop F4 {address}" if address else "no drop")
        self.runner.each(sorted(set(SINKS.values()) & self.present()), one)

    def restart_mesh(self, item: dict) -> float:
        started = self.clock()
        status = self.deploy("restart", "--roles", CONTROL_ROLES,
                             *[part for setting in cell_settings(item, self.present())
                               for part in ("--set", setting)], timeout=600)
        if status != 0:
            raise RuntimeError(f"{item['name']}: restart --roles failed ({status})")
        return self.clock() - started

    def target_of(self, name: str, sender: str) -> str:
        node = self.nodes[name]
        if node.get("site") == "london" and node.get("vlan_ipv4"):
            return node["vlan_ipv4"].split("/")[0]
        return node["public_ipv4"]

    def run_cell(self, item: dict) -> dict:
        name = item["name"]
        directory = self.out() / "steps" / name
        source = self.purpose("source")
        contributor = "contrib-lon"
        target = (self.nodes[contributor].get("vlan_ipv4") or "<contrib-vlan>").split("/")[0]
        entry = {**item, "sink_nodes": self.sink_nodes(item), "started_unix": round(self.clock(), 3),
                 "host": {name_: (self.nodes.get(name_) or {}).get("host_uuid")
                          for name_ in (F4, F2)}}
        self.runner.say(f"cell {name}: {item['kind']} from {item['sender_key']} ({item['plan']}) "
                        f"to {'+'.join(item['children'])} at {item['clip']}, pacing {item['pacing']}")
        self.runner.ssh(source, iso.STOP_SOURCES, check=False)
        self.blocks(item)
        if item["kind"] == "mesh":
            entry["restart_s"] = round(self.restart_mesh(item), 1)
            entry["rss_start_mb"] = self.rss_mb()
            if not self.runner.dry:
                directory.mkdir(parents=True, exist_ok=True)
            self.snapshot(directory, "start")
            self.runner.ssh(source, iso.video_sender_command(item["clip"], target, f"{REMOTE}/src"))
            entry["video_started_unix"] = round(self.clock(), 3)
            if not self.runner.dry:
                self.sleep(LEAD_S)
            entry["window_from_unix"] = round(self.clock(), 3)
            fine_dir = f"{REMOTE}/{name}"
            for node_name, iface in ((item["sender"], "eth0"), ("contrib-lon", "eth1")):
                self.runner.ssh(node_name, f"mkdir -p {fine_dir} && (setsid nohup python3 "
                                           f"{REMOTE}/fine.py {iface} {WINDOW_S} "
                                           f"{fine_dir}/fine-{iface}.txt >/dev/null 2>&1 "
                                           "</dev/null &)", what=f"the 1 ms sampler of {iface}")
            stats = {"from": self.clock()}
            if self.runner.dry:
                self.runner.say(f"# {WINDOW_S} s measured; guard: each mesh node's RSS every "
                                f"{iso.GUARD_EVERY_S:g} s")
            else:
                self.guard(item, self.clock() + WINDOW_S, stats)
            entry["window_to_unix"] = round(self.clock(), 3)
            self.runner.ssh(source, iso.STOP_SOURCES, check=False)
            for node_name in (item["sender"], "contrib-lon"):
                try:
                    self.runner.rsync_from(node_name, f"{fine_dir}/",
                                           directory / "fine" / node_name)
                except Exception as error:  # noqa: BLE001 - the cell keeps the rest
                    self.runner.say(f"{name}: the 1 ms sampler of {node_name}: {error}")
            entry["rss_peak_mb"], entry["cut"] = stats.get("rss_peak_mb"), stats.get("cut")
            since = int(entry["video_started_unix"] * 1e6)
        else:
            if not self.runner.dry:
                directory.mkdir(parents=True, exist_ok=True)
            self.snapshot(directory, "start")
            entry.update(self.generate(item, directory))
            since = None
        self.parallel_parts(item, directory, since)
        entry["ended_unix"] = round(self.clock(), 3)
        if not self.runner.dry:
            (directory / "cell.json").write_text(json.dumps(entry, indent=1) + "\n")
            try:
                row = report_module().step_row(directory)
                entry["summary"] = {key: row.get(key) for key in (
                    "public_median", "public_p95", "vlan_median", "cpu_busiest_max", "steal_max",
                    "udp_sndbuf_errors", "mesh", "sink_p99_ms", "sink_max_ms", "sink_missing")}
                entry["summary"]["dips"] = {key: (row.get("dips") or {}).get(key)
                                            for key in ("count", "longest_s", "deepest")}
                entry["summary"]["stalls"] = {key: (row.get("stalls") or {}).get(key)
                                              for key in ("count", "longest_s", "min_mbit",
                                                          "backlog_max_mb", "requeues_per_s")}
                (directory / "cell.json").write_text(json.dumps(entry, indent=1) + "\n")
                self.runner.say(f"{name}: {json.dumps(entry['summary'], default=str)}")
            except Exception as error:  # noqa: BLE001 - recorded; the cell's data is kept
                self.runner.say(f"{name}: no summary ({error})")
        self.record["cells"].append(entry)
        self.save()
        self.archive("add-tree", self.run_id, iso.relative(directory), "--as", f"steps/{name}",
                     "--kind", "raw", "--description",
                     f"cell {name}: {item['kind']} from {item['sender_key']} to "
                     f"{'+'.join(item['children'])}, {item['clip']}, pacing {item['pacing']}")
        return entry

    def generate(self, item: dict, directory: pathlib.Path) -> dict:
        """A generator cell: receivers (or iperf3 servers) on the sinks, the
        sender on the forwarder, WINDOW_S seconds; their records into gen/."""
        sender = item["sender"]
        sinks = [SINKS[child] for child in item["children"] if SINKS[child] in self.present()]
        remote = f"{REMOTE}/{item['name']}"
        rate_bps = int(item["mbit"] * 1e6)
        pace = int(rate_bps * item["pacing"]) if item["pacing"] else 0
        dests, servers = [], []
        for index, sink in enumerate(sinks):
            port = (GEN_PORT if item["kind"] == "burst" else IPERF_PORT) + index
            dests.append((sink, self.target_of(sink, sender), port, index))
        # Earlier receivers and servers gone, by exact name (a pattern would
        # match the remote shell that runs this).
        self.runner.each(sorted(set(sinks)), lambda sink: self.runner.ssh(
            sink, "pkill -x iperf3; pkill -f 'receive[.]py'; true", check=False,
            what="stop earlier receivers"))
        for sink, _, port, index in dests:
            if item["kind"] == "burst":
                command = (f"mkdir -p {remote} && (setsid nohup python3 {REMOTE}/receive.py {port} "
                           f"{WINDOW_S + 10} {remote}/recv-{sink}-{index}.txt >{remote}/recv-{index}.err "
                           "2>&1 </dev/null &)")
            else:
                command = (f"mkdir -p {remote} && (setsid nohup iperf3 "
                           f"-s -p {port} -1 >{remote}/iperf-server-{index}.txt 2>&1 </dev/null &)")
            self.runner.ssh(sink, command, what=command)
            servers.append(sink)
        if not self.runner.dry:
            self.sleep(2.0)
        if item["kind"] == "burst":
            dest_text = ",".join(f"{address}:{port}" for _, address, port, _ in dests)
            command = (f"mkdir -p {remote} && cd {remote} && python3 {REMOTE}/burst.py {dest_text} "
                       f"{WINDOW_S} {pace} {remote}/burst-send.txt >burst.err 2>&1")
        else:
            command = (f"mkdir -p {remote} && cd {remote} && {{ "
                       + " & ".join(f"iperf3 -u -c {address} -p {port} -b {item['mbit']:.0f}M -l 1316 "
                                    f"-t {WINDOW_S} -i 1 -J --pacing-timer 1000 "
                                    f">iperf-{sink}-{index}.json 2>&1" for sink, address, port, index in dests)
                       + " & wait; }")
        entry = {"gen_command": command, "gen_dests": dests,
                 "window_from_unix": round(self.clock(), 3)}
        self.runner.ssh(sender, command, timeout=WINDOW_S + 120, check=False, what=command)
        entry["window_to_unix"] = round(self.clock(), 3)
        if not self.runner.dry:
            self.sleep(12.0 if item["kind"] == "burst" else 3.0)
        self.runner.rsync_from(sender, f"{remote}/", directory / "gen")
        for sink in sorted(set(servers)):
            self.runner.rsync_from(sink, f"{remote}/", directory / "gen")
        return entry

    def pulls(self, item: dict, directory: pathlib.Path, since_us) -> None:
        """Each mesh node's /api/node, /api/mesh/local, and (a mesh cell)
        its hop journal of the video stream since the source started."""
        def one(name: str) -> None:
            if self.nodes[name]["role"] == "distributor" and name in held_out(item["children"]) \
                    and item["kind"] == "mesh":
                return
            port = iso.CONTRIB_HTTP_PORT if self.nodes[name]["role"] == "contributor" else iso.HTTP_PORT
            target = directory / "nodes" / name
            files = [("/api/node", "api-node.json"), ("/api/mesh/local", "api-mesh-local.json")]
            if since_us is not None:
                files.append((f"/api/hops?since_us={since_us}&stream=1", "hops-video.ndjson"))
            for path, file in files:
                try:
                    body = self.runner.fetch(name, port, path, timeout=60)
                except Exception as error:  # noqa: BLE001 - a node without it
                    body = json.dumps({"error": str(error)[:300]}).encode()
                if not self.runner.dry:
                    target.mkdir(parents=True, exist_ok=True)
                    (target / file).write_bytes(body)
        self.runner.each(self.mesh, one)

    def increments(self, directory: pathlib.Path) -> None:
        def one(name: str) -> None:
            data = self.runner.ssh_bytes(name, INCREMENT, what="the samplers' new lines")
            if self.runner.dry or not data:
                return
            target = directory / "samplers" / name
            target.mkdir(parents=True, exist_ok=True)
            with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as archive:
                archive.extractall(target, filter="data")
        self.runner.each(sorted(self.nodes), one)

    # ---- the plan

    def fits(self, item: dict) -> bool:
        if self.runner.dry:
            return True
        return self.elapsed() + CELL_EXPECTED_S + FIT_MARGIN_S <= PLAN_END_MINUTE * 60

    def stalls_of(self, name: str) -> tuple[int, float]:
        """(stalls, the worst sink lateness) of a cell run so far."""
        for entry in self.record["cells"]:
            if entry.get("name") == name:
                summary = entry.get("summary") or {}
                return (int(((summary.get("stalls") or {}).get("count")) or 0),
                        float(summary.get("sink_max_ms") or 0))
        return (10**6, 10**9)

    def plan_run2(self) -> None:
        """Run 2 in order; the baseline repeated once if it did not stall;
        the "best" cells take pacing 1.3 when c had fewer stalls than b (on
        a tie, a lower worst lateness), else no pacing."""
        cells = {spec["name"]: spec for spec in RUN2_CELLS}
        order = [spec["name"] for spec in RUN2_CELLS]
        best = None
        for name in order:
            spec = cells[name]
            if spec.get("best") and best is None:
                if self.runner.dry:
                    best = {"smooth": 0.8, "pacing": 1.3}
                else:
                    b = [self.stalls_of(n) for n in order if n.startswith("R2-b")]
                    c = [self.stalls_of(n) for n in order if n.startswith("R2-c")]
                    paced = (sum(x[0] for x in c), max(x[1] for x in c)) < \
                        (sum(x[0] for x in b), max(x[1] for x in b))
                    best = {"smooth": 0.8, "pacing": 1.3 if paced else 0}
                self.record["best"] = best
                self.runner.say(f"best setting of b and c: {best}")
                self.save()
            missing = [child for child in spec["children"]
                       if SINKS[child] not in self.present()]
            if missing and not self.runner.dry:
                self.runner.say(f"{name} not run: {', '.join(missing)} not in the lab")
                self.record["left_out"].append({"name": name, "missing": missing})
                self.save()
                continue
            self.try_cell(cell_item2(spec, best))
            if name == "R2-a-F4-c4-s0" and not self.runner.dry \
                    and self.stalls_of(name)[0] == 0:
                self.runner.say("the baseline did not stall: once more")
                self.try_cell(cell_item2({**spec, "name": "R2-a2-F4-c4-s0"}))
        self.join_pending()

    def plan_run(self) -> None:
        if PLAN == "run2":
            return self.plan_run2()
        for spec in CELLS:
            item = cell_item(spec)
            missing = [child for child in item["children"] if SINKS[child] not in self.present()]
            if missing and not self.runner.dry:
                # Sydney refused: the fan-out takes the next sink there is.
                spare = [child for child in PUBLIC_ORDER if child not in item["children"]
                         and SINKS[child] in self.present()]
                if item["kind"] != "burst" or "lon" not in item["children"]:
                    replaced = [child if child not in missing else (spare.pop(0) if spare else None)
                                for child in item["children"]]
                    item["children"] = [child for child in replaced if child]
                    item["note"] = f"{', '.join(missing)} not in the lab"
            self.try_cell(item)
        self.join_pending()


# ----------------------------------------------------------------- commands

def default_run_id() -> str:
    return "egr" + dt.datetime.now(dt.timezone.utc).strftime("%m%d%H%M")


def topology_for(run_id: str, write: bool) -> pathlib.Path:
    path = OUT / run_id / "topology-egress-iso.json"
    if write:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(make_topology(), indent=2) + "\n")
    return path


def print_plan(topology: dict) -> None:
    hourly = hourly_usd(topology)
    by_plan: dict[str, int] = {}
    for node in topology["nodes"]:
        by_plan[node["type"]] = by_plan.get(node["type"], 0) + 1
    print(f"{len(topology['nodes'])} instances ("
          + ", ".join(f"{count} {plan}" for plan, count in sorted(by_plan.items()))
          + f"): ${hourly:.3f} an hour; {BILLED_HOURS} billed hours ${hourly * BILLED_HOURS:.2f} "
          f"(cap ${LAB_CEILING_USD:g}); ceilings ${MAX_HOURLY_USD:.2f}/h, {MAX_NODES} nodes; "
          f"watchdog {WATCHDOG_HOURS:g} h; egress plan over its limit by design "
          "(--allow-egress-over)")
    minute = 18.0
    print(f"schedule (minutes after up began, expected; a cell runs only if it ends by minute "
          f"{PLAN_END_MINUTE}):")
    print(f"  {minute:5.1f}  up, hosts, ssh, push --slow-host report (warm pass on every host), "
          "media, samplers, tools")
    for spec in RUN2_CELLS:
        item = cell_item2(spec, {"smooth": 0.8, "pacing": "best"})
        minute += CELL_EXPECTED_S / 60
        print(f"  {minute:5.1f}  {item['name']:20} {item['sender_key']} ({item['plan']}) -> "
              f"{'+'.join(item['children']):21} {item['clip']} smooth {item['smooth']} tick "
              f"{item['tick']} pacing {item['pacing']}")


def command_run(args: argparse.Namespace) -> None:
    patch_base()
    path = topology_for(args.run_id, write=True)
    topology = iso.load_topology(path)
    problems = []
    if not args.resume and STATE.exists():
        problems.append(f"{iso.relative(STATE)} exists: a lab is up")
    if hourly_usd(topology) * BILLED_HOURS > LAB_CEILING_USD or hourly_usd(topology) > MAX_HOURLY_USD:
        problems.append("over the lab's cost ceilings")
    for node in topology["nodes"]:
        if not node["type"].startswith("g6-dedicated-"):
            problems.append(f"{node['name']}: {node['type']} is not dedicated")
    for file in ("settings.json", "routes.json"):
        if (common.ARTIFACT_DIR / file).is_file() and not args.resume:
            problems.append(f"{iso.relative(common.ARTIFACT_DIR / file)} is left from another lab")
    required = [ROOT / "target" / "release" / "needletail-compile", iso.mesh_binary("av-mesh"),
                iso.compare_root() / "target" / "ntcmp", REPORT_TOOL,
                ROOT / "deploy" / "linode-small-mesh" / "soundkit-part-check" / "target"
                / "x86_64-unknown-linux-gnu" / "release" / "soundkit-part-check"]
    required += [iso.clips_root() / clip / "video.h264" for clip, _ in RUNGS.values()]
    problems += [f"missing: {item}" for item in required if not pathlib.Path(item).is_file()]
    if args.dry:
        print_plan(topology)
        for problem in problems:
            print(f"# a real run would refuse: {problem}")
    elif problems:
        sys.exit("the egress lab does not start (nothing was created):\n  " + "\n  ".join(problems))
    lab = Egress(iso.Runner(args.dry, OUT / args.run_id), topology, path, args.run_id,
                 args.budget_usd, args.spent_before_usd)
    lab.resume = args.resume
    if not args.dry:
        notes = OUT / args.run_id / "notes.txt"
        notes.write_text(
            "Egress isolation lab. The lab tool's up is given --allow-egress-over: the "
            "topology's egress plan puts F4 (lon-dist-a, g6-dedicated-4) at five full copies "
            "(1,235 Mbit/s) against its 1,200 limit, because exceeding the plan is the "
            "experiment. Cells vary one forwarder's fan-out (standby_distributors; F2 cells "
            "promote its copies by dropping F4 at the sinks).\n")
        signal.signal(signal.SIGTERM, iso.interrupt)
        signal.signal(signal.SIGHUP, lambda *_: iso.hung_up(lab.out()))
    sys.exit(lab.run())


def existing(args: argparse.Namespace) -> Egress:
    patch_base()
    state = json.loads(STATE.read_text())
    path = pathlib.Path(state["topology_file"])
    lab = Egress(iso.Runner(args.dry, OUT / state["run_id"]), iso.load_topology(path), path,
                 state["run_id"])
    saved = lab.out() / "iso.json"
    if saved.is_file():
        lab.record = json.loads(saved.read_text())
    lab.use_lab_nodes()
    return lab


def command_cells(args: argparse.Namespace) -> None:
    lab = existing(args)
    lab.up_started = float(lab.record.get("up_started_unix") or lab.record.get("created_unix")
                           or time.time())
    by_name = {spec[0]: spec for spec in CELLS + EXTRA_CELLS}
    run2 = {spec["name"]: spec for spec in RUN2_CELLS}
    for name in args.names.split(","):
        if name in run2:
            best = lab.record.get("best") or {"smooth": 0.8, "pacing": 0}
            lab.try_cell(cell_item2(run2[name], best, args.suffix))
            continue
        if name not in by_name:
            sys.exit(f"no cell {name}: " + ", ".join(list(by_name) + list(run2)))
        lab.try_cell(cell_item(by_name[name], args.suffix))
    lab.join_pending()
    lab.save()


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = parser.add_subparsers(dest="command", required=True)
    run = sub.add_parser("run")
    run.add_argument("--run-id", default=default_run_id())
    run.add_argument("--budget-usd", type=float, default=None)
    run.add_argument("--spent-before-usd", type=float, default=None)
    run.add_argument("--dry", action="store_true")
    run.add_argument("--resume", action="store_true")
    run.set_defaults(handler=command_run)
    plan = sub.add_parser("plan")
    plan.add_argument("--run-id", default=default_run_id())
    plan.set_defaults(handler=lambda args: (patch_base(), print_plan(make_topology())))
    cells = sub.add_parser("cells")
    cells.add_argument("--names", required=True)
    cells.add_argument("--suffix", default="")
    cells.add_argument("--dry", action="store_true")
    cells.set_defaults(handler=command_cells)
    for name, handler in (("collect", lambda args: existing(args).collect()),
                          ("down", lambda args: existing(args).down())):
        item = sub.add_parser(name)
        item.add_argument("--dry", action="store_true")
        item.set_defaults(handler=handler)
    args = parser.parse_args()
    if args.command == "run" and not args.dry and args.budget_usd is None:
        parser.error("run needs --budget-usd (or --dry)")
    patch_base()
    os.environ.update(iso.tool_environment())
    args.handler(args)


if __name__ == "__main__":
    main()
