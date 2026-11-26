#!/usr/bin/env python3
"""The egress isolation lab's report (scripts/linode-egress-isolate.py): one
row a cell, from what the driver left in steps/<cell>/.

    egress-report.py RUN [--out FILE.md] [--json FILE.json]

RUN is a run id (~/needletail-data/<run id>/, NEEDLETAIL_DATA_ROOT) or a
directory holding steps/<cell>/. A step has cell.json, samplers/<node>/
(fast.ndjson: the sender's 100 ms sampler; compare-meshlocal.log: the
node's /api/mesh/local at 1 s), nodes/<node>/hops-video.ndjson and, for a
generator cell, gen/ (the sender's per-burst lines, the receivers' per-burst
lines, iperf3's JSON).

A row:
  egress        the sender's public (eth0) and VLAN (eth1) transmit rate in
                1 s windows of the 100 ms samples over the measured window:
                median and p95, Mbit/s
  dips          runs of at least DIP_MIN_S seconds whose public rate is below
                DIP_FRACTION of the cell's median: count, longest, and the
                deepest (rate in the dip / median)
  CPU           the sender's busiest vCPU, its softirq and steal (from the
                100 ms /proc/stat), each 1 s window; the median and the worst
  qdisc         drops and requeues over the window, the largest backlog seen
  kernel        UdpSndbufErrors over the window
  send path     the fast plane's would_block and child_send_defer deferred /
                expired / refused over the window (1 s /api/mesh/local)
  sinks         per sink: each part's arrival (hop journal: committed, else
                relay_decoded, else relay_first) less its publication (the
                contributor's packaged), less the median of that: p99 and
                max, and the parts missing in the sink's range; for a
                generator cell the same from the receivers' burst lines
"""

from __future__ import annotations

import argparse
import json
import os
import pathlib
import statistics
import sys

DIP_FRACTION = 0.85
DIP_MIN_S = 2
PUBLIC_IF = "eth0"
VLAN_IF = "eth1"
ARRIVAL_STAGES = ("committed", "relay_decoded", "relay_first")
PUBLISH_STAGES = ("packaged", "sent_first", "src_last")


def load_json(path: pathlib.Path):
    try:
        return json.loads(pathlib.Path(path).read_text())
    except (OSError, ValueError):
        return None


def pct(values: list[float], q: float) -> float | None:
    if not values:
        return None
    ordered = sorted(values)
    return ordered[min(len(ordered) - 1, int(q * (len(ordered) - 1) + 0.5))]


def fast_samples(path: pathlib.Path, start: float, end: float) -> list[dict]:
    """The 100 ms sampler's lines in [start, end]."""
    out = []
    if not pathlib.Path(path).is_file():
        return out
    for line in pathlib.Path(path).read_text(errors="replace").splitlines():
        try:
            item = json.loads(line)
        except ValueError:
            continue
        if start <= item.get("t", 0) <= end:
            out.append(item)
    return out


def rate_series(samples: list[dict], interface: str, window_s: float = 1.0) -> list[tuple]:
    """(t, Mbit/s) of `interface`'s transmit bytes in windows of window_s."""
    points = [(item["t"], (item.get("net") or {}).get(interface)) for item in samples]
    points = [(t, values[0]) for t, values in points if values]
    out = []
    if len(points) < 2:
        return out
    begin = points[0]
    for t, value in points[1:]:
        if t - begin[0] >= window_s - 0.02:
            out.append((t, (value - begin[1]) * 8 / (t - begin[0]) / 1e6))
            begin = (t, value)
    return out


def dips(series: list[tuple], fraction: float = DIP_FRACTION, minimum_s: int = DIP_MIN_S) -> dict:
    """Runs of windows below `fraction` of the median rate, at least
    `minimum_s` long: count, longest (s), and the deepest's rate/median."""
    if not series:
        return {"count": 0, "longest_s": 0, "deepest": None, "list": []}
    median = statistics.median(rate for _, rate in series)
    runs, current = [], []
    for t, rate in series:
        if median > 0 and rate < fraction * median:
            current.append((t, rate))
        elif current:
            runs.append(current)
            current = []
    if current:
        runs.append(current)
    runs = [run for run in runs if len(run) >= minimum_s]
    listed = [{"from": round(run[0][0] - 1, 1), "seconds": len(run),
               "rate_over_median": round(min(rate for _, rate in run) / median, 2)}
              for run in runs]
    return {"count": len(runs), "longest_s": max((len(run) for run in runs), default=0),
            "deepest": min((item["rate_over_median"] for item in listed), default=None),
            "list": listed}


STALL_BACKLOG_BYTES = 64 << 20


def seconds(samples: list[dict], interface: str = PUBLIC_IF) -> list[dict]:
    """Per 1 s window: the interface's transmit Mbit/s, UdpSndbufErrors,
    requeues and the largest qdisc backlog of the interface."""
    out, begin, window = [], None, []
    for item in samples:
        if begin is None:
            begin, window = item, [item]
            continue
        window.append(item)
        if item["t"] - begin["t"] < 0.98:
            continue
        wall = item["t"] - begin["t"]
        tx = ((item.get("net") or {}).get(interface) or [0])[0] - ((begin.get("net") or {}).get(interface) or [0])[0]

        def qsum(entry, key, root_only=True):
            return sum(q.get(key) or 0 for q in entry.get("qdisc") or []
                       if q.get("dev") == interface and (q.get("root") or not root_only))
        out.append({"t": item["t"], "mbit": tx * 8 / wall / 1e6,
                    "sndbuf": ((item.get("udp") or [0])[0] - (begin.get("udp") or [0])[0]),
                    "requeues": qsum(item, "requeues") - qsum(begin, "requeues"),
                    "backlog": max(qsum(entry, "backlog", False) for entry in window)})
        begin, window = item, [item]
    return out


def stalls(per_second: list[dict], expired: dict[int, int] | None = None) -> dict:
    """Runs of seconds in which the send path was overrun: UdpSndbufErrors,
    expired datagrams (1 s mesh samples, keyed by whole unix second) or the
    interface's qdisc backlog past STALL_BACKLOG_BYTES. Count, longest (s),
    the lowest 1 s rate inside one, the largest backlog."""
    expired = expired or {}
    runs, current = [], []
    for row in per_second:
        hit = (row["sndbuf"] > 0 or row["backlog"] >= STALL_BACKLOG_BYTES
               or expired.get(int(row["t"]), 0) > 0)
        if hit:
            current.append(row)
        elif current:
            runs.append(current)
            current = []
    if current:
        runs.append(current)
    return {"count": len(runs), "longest_s": max((len(run) for run in runs), default=0),
            "min_mbit": round(min((row["mbit"] for run in runs for row in run), default=0), 0) if runs else None,
            "backlog_max_mb": round(max((row["backlog"] for row in per_second), default=0) / 2**20, 1),
            "requeues_per_s": round(statistics.median([row["requeues"] for row in per_second]), 0)
            if per_second else None,
            "list": [{"from": round(run[0]["t"] - 1, 1), "seconds": len(run),
                      "min_mbit": round(min(row["mbit"] for row in run)),
                      "backlog_mb": round(max(row["backlog"] for row in run) / 2**20, 1),
                      "sndbuf": sum(row["sndbuf"] for row in run)} for run in runs]}


def expired_per_second(path: pathlib.Path, start: float, end: float) -> dict[int, int]:
    """child_send_defer.expired per whole unix second (1 s mesh samples)."""
    points = []
    if not pathlib.Path(path).is_file():
        return {}
    for line in pathlib.Path(path).read_text(errors="replace").splitlines():
        head, _, body = line.partition(" ")
        try:
            at = float(head)
            value = json.loads(body)["relay_session"]["fast_plane"]["child_send_defer"]["expired"]
        except (ValueError, KeyError, TypeError):
            continue
        if start - 2 <= at <= end + 2:
            points.append((at, value))
    return {int(b[0]): b[1] - a[1] for a, b in zip(points, points[1:]) if b[1] > a[1]}


def cpu_series(samples: list[dict], window_s: float = 1.0) -> list[dict]:
    """Per window: the busiest vCPU's busy %, its softirq %, and the worst
    steal % of any vCPU."""
    out = []
    begin = None
    for item in samples:
        cpus = item.get("cpu") or {}
        if not cpus:
            continue
        if begin is None:
            begin = item
            continue
        if item["t"] - begin["t"] < window_s - 0.02:
            continue
        busiest, softirq, steal = 0.0, 0.0, 0.0
        for name, now in cpus.items():
            then = (begin.get("cpu") or {}).get(name)
            if not then:
                continue
            delta = [b - a for a, b in zip(then, now)]
            total = sum(delta[:8]) or 1
            busy = 100.0 * (total - delta[3] - delta[4]) / total
            if busy > busiest:
                busiest, softirq = busy, 100.0 * delta[6] / total
            steal = max(steal, 100.0 * delta[7] / total)
        out.append({"t": item["t"], "busiest": round(busiest, 1), "softirq": round(softirq, 1),
                    "steal": round(steal, 1)})
        begin = item
    return out


def threads(samples: list[dict]) -> dict:
    """Each thread's share of a CPU over the window (comm/tid: percent)."""
    if len(samples) < 2:
        return {}
    first, last = samples[0], samples[-1]
    wall = last["t"] - first["t"]
    out = {}
    for tid, now in (last.get("threads") or {}).items():
        then = (first.get("threads") or {}).get(tid)
        if then and wall > 0:
            share = 100.0 * (now[1] - then[1]) / 100.0 / wall
            if share >= 2:
                out[f"{now[0]}/{tid}"] = round(share, 1)
    return dict(sorted(out.items(), key=lambda item: -item[1]))


def qdisc(samples: list[dict]) -> dict:
    """Drops and requeues over the window (summed over the root qdiscs of
    the public and VLAN interfaces), the largest backlog seen."""
    def totals(item, key):
        return sum(q.get(key) or 0 for q in item.get("qdisc") or [] if q.get("root"))
    if len(samples) < 2:
        return {}
    return {"drops": totals(samples[-1], "drops") - totals(samples[0], "drops"),
            "requeues": totals(samples[-1], "requeues") - totals(samples[0], "requeues"),
            "backlog_max_bytes": max((sum(q.get("backlog") or 0 for q in item.get("qdisc") or [])
                                      for item in samples), default=0)}


def udp_errors(samples: list[dict]) -> int | None:
    if len(samples) < 2 or not samples[0].get("udp") or not samples[-1].get("udp"):
        return None
    return samples[-1]["udp"][0] - samples[0]["udp"][0]


def mesh_counters(path: pathlib.Path, start: float, end: float) -> dict:
    """would_block and child_send_defer over [start, end] (1 s samples of
    /api/mesh/local)."""
    first = last = None
    if not pathlib.Path(path).is_file():
        return {}
    for line in pathlib.Path(path).read_text(errors="replace").splitlines():
        head, _, body = line.partition(" ")
        try:
            at = float(head)
        except ValueError:
            continue
        if not start - 1.5 <= at <= end + 1.5:
            continue
        try:
            fast = json.loads(body)["relay_session"]["fast_plane"]
        except (ValueError, KeyError, TypeError):
            continue
        first = first or fast
        last = fast
    if first is None or last is None:
        return {}
    defer0, defer1 = first.get("child_send_defer") or {}, last.get("child_send_defer") or {}
    out = {"would_block": (last.get("would_block") or 0) - (first.get("would_block") or 0)}
    for key in ("deferred", "expired", "refused"):
        out[key] = (defer1.get(key) or 0) - (defer0.get(key) or 0)
    return out


def hop_times(path: pathlib.Path, stages: tuple) -> dict[int, int]:
    """A node's hop journal of the video stream: {seq: t_us} of the first
    of `stages` it has for the part (stages in order of preference)."""
    found: dict[str, dict[int, int]] = {stage: {} for stage in stages}
    if not pathlib.Path(path).is_file():
        return {}
    for line in pathlib.Path(path).read_text(errors="replace").splitlines():
        try:
            event = json.loads(line)
        except ValueError:
            continue
        stage = event.get("stage")
        if stage in found:
            seq, at = int(event["seq"]), int(event["t_us"])
            if seq not in found[stage] or at < found[stage][seq]:
                found[stage][seq] = at
    for stage in stages:
        if found[stage]:
            return found[stage]
    return {}


def lateness(arrived: dict[int, int], published: dict[int, int], start_us: int,
             end_us: int) -> dict:
    """Arrival less publication less its median, for the parts published in
    the window: p99, max (ms); parts missing in the sink's range."""
    parts = sorted(seq for seq, at in published.items() if start_us <= at <= end_us)
    delays = [(arrived[seq] - published[seq]) / 1000.0 for seq in parts if seq in arrived]
    if not delays:
        return {"parts": 0, "missing": len(parts)}
    median = statistics.median(delays)
    late = [delay - median for delay in delays]
    return {"parts": len(delays), "missing": len(parts) - len(delays),
            "median_ms": round(median, 1), "p99_ms": round(pct(late, 0.99), 1),
            "max_ms": round(max(late), 1),
            "late_over_200ms": sum(1 for value in late if value > 200)}


def burst_lateness(path: pathlib.Path) -> dict:
    """A generator receiver's per-burst lines (seq sent_ns first_ns last_ns
    got expected): completion less send less its median."""
    rows = []
    if not pathlib.Path(path).is_file():
        return {}
    for line in pathlib.Path(path).read_text().splitlines():
        words = line.split()
        if len(words) == 6 and words[0].isdigit():
            rows.append([int(word) for word in words])
    if not rows:
        return {"bursts": 0}
    delays = [(last - sent) / 1e6 for _, sent, _, last, _, _ in rows]
    median = statistics.median(delays)
    late = [delay - median for delay in delays]
    return {"bursts": len(rows), "incomplete": sum(1 for row in rows if row[4] < row[5]),
            "median_ms": round(median, 1), "p99_ms": round(pct(late, 0.99), 1),
            "max_ms": round(max(late), 1)}


def fine_shape(path: pathlib.Path) -> dict:
    """An interface's transmit shape from the ~1 ms sampler ("unix_ns
    tx_bytes" a line): the busiest 1 ms and 10 ms, and their p99, as
    multiples of the mean rate."""
    points = []
    if not pathlib.Path(path).is_file():
        return {}
    for line in pathlib.Path(path).read_text().splitlines():
        words = line.split()
        if len(words) == 2 and words[0].isdigit() and words[1].isdigit():
            points.append((int(words[0]), int(words[1])))
    if len(points) < 100:
        return {}
    total_ns = points[-1][0] - points[0][0]
    mean = (points[-1][1] - points[0][1]) / total_ns if total_ns else 0
    if mean <= 0:
        return {}
    one = [(b - a) / (tb - ta) for (ta, a), (tb, b) in zip(points, points[1:])
           if 500_000 <= tb - ta <= 3_000_000]
    ten, begin = [], points[0]
    for point in points[1:]:
        if point[0] - begin[0] >= 10_000_000:
            ten.append((point[1] - begin[1]) / (point[0] - begin[0]))
            begin = point
    return {"mean_mbit": round(mean * 8e3, 1),
            "ms1_peak": round(max(one) / mean, 2) if one else None,
            "ms1_p99": round(pct(one, 0.99) / mean, 2) if one else None,
            "ms10_peak": round(max(ten) / mean, 2) if ten else None,
            "ms10_p99": round(pct(ten, 0.99) / mean, 2) if ten else None}


def thread_total(shares: dict, prefix: str = "") -> float:
    return round(sum(value for name, value in shares.items() if name.startswith(prefix)), 1)


def step_row(directory: pathlib.Path) -> dict:
    directory = pathlib.Path(directory)
    cell = load_json(directory / "cell.json") or {}
    sender = cell.get("sender")
    start, end = cell.get("window_from_unix") or 0, cell.get("window_to_unix") or 0
    samples = fast_samples(directory / "samplers" / str(sender) / "fast.ndjson", start, end)
    public = rate_series(samples, PUBLIC_IF)
    vlan = rate_series(samples, VLAN_IF)
    cpu = cpu_series(samples)
    row = {key: cell.get(key) for key in ("name", "kind", "sender", "plan", "rung", "children",
                                          "pacing", "host")}
    row.update({
        "samples": len(samples),
        "public_median": round(statistics.median([r for _, r in public]), 1) if public else None,
        "public_p95": round(pct([r for _, r in public], 0.95), 1) if public else None,
        "vlan_median": round(statistics.median([r for _, r in vlan]), 1) if vlan else None,
        "vlan_p95": round(pct([r for _, r in vlan], 0.95), 1) if vlan else None,
        "stalls": stalls(seconds(samples), expired_per_second(
            directory / "samplers" / str(sender) / "compare-meshlocal.log", start, end)),
        # The VLAN's own: its qdisc backlog (UdpSndbufErrors are the node's).
        "vlan_stalls": stalls([{**row, "sndbuf": 0} for row in seconds(samples, VLAN_IF)]),
        "dips": dips(public), "vlan_dips": dips(vlan) if vlan and statistics.median(
            [r for _, r in vlan]) > 50 else None,
        "cpu_busiest_median": round(statistics.median([c["busiest"] for c in cpu]), 1) if cpu else None,
        "cpu_busiest_max": max((c["busiest"] for c in cpu), default=None),
        "softirq_max": max((c["softirq"] for c in cpu), default=None),
        "steal_max": max((c["steal"] for c in cpu), default=None),
        "threads": dict(list(threads(samples).items())[:6]),
        "qdisc": qdisc(samples), "udp_sndbuf_errors": udp_errors(samples),
        "mesh": mesh_counters(directory / "samplers" / str(sender) / "compare-meshlocal.log",
                              start, end) if cell.get("kind") == "mesh" else {},
    })
    if cell.get("run") == 2:
        row.update({key: cell.get(key) for key in ("smooth", "tick", "first_forwarder")})
        fine = directory / "fine"
        row["shape_sender"] = fine_shape(fine / str(sender) / "fine-eth0.txt")
        row["shape_contrib"] = fine_shape(fine / "contrib-lon" / "fine-eth1.txt")
        sender_threads = threads(samples)
        row["class_threads_cpu"] = thread_total(sender_threads, "needletail-fast")
        row["sender_cpu"] = thread_total(sender_threads)
        contrib = fast_samples(directory / "samplers" / "contrib-lon" / "fast.ndjson", start, end)
        row["contrib_cpu"] = thread_total(threads(contrib))
        api = [item.get("api") for item in samples if item.get("api")]
        row["pacing_api"] = (api[-1] or {}).get("send_pacing") if api else None
        capi = [item.get("api") for item in contrib if item.get("api")]
        row["smooth_api"] = (capi[-1] or {}).get("smooth") if capi else None
    sinks = {}
    if cell.get("kind") == "mesh":
        published = hop_times(directory / "nodes" / "contrib-lon" / "hops-video.ndjson",
                              PUBLISH_STAGES)
        for sink in cell.get("sink_nodes") or []:
            arrived = hop_times(directory / "nodes" / sink / "hops-video.ndjson", ARRIVAL_STAGES)
            sinks[sink] = lateness(arrived, published, int(start * 1e6), int(end * 1e6))
    else:
        for path in sorted((directory / "gen").glob("recv-*.txt")):
            sinks[path.stem.removeprefix("recv-")] = burst_lateness(path)
        for path in sorted((directory / "gen").glob("iperf-*.json")):
            report = load_json(path) or {}
            summary = ((report.get("end") or {}).get("sum") or {})
            sinks[path.stem.removeprefix("iperf-")] = {
                "lost_percent": summary.get("lost_percent"), "jitter_ms": summary.get("jitter_ms"),
                "mbit": round((summary.get("bits_per_second") or 0) / 1e6, 1)}
    row["sinks"] = sinks
    late = [item.get("p99_ms") for item in sinks.values() if item.get("p99_ms") is not None]
    worst = [item.get("max_ms") for item in sinks.values() if item.get("max_ms") is not None]
    row["sink_p99_ms"] = max(late) if late else None
    row["sink_max_ms"] = max(worst) if worst else None
    row["sink_missing"] = sum(item.get("missing") or item.get("incomplete") or 0
                              for item in sinks.values())
    medians = [item.get("median_ms") for item in sinks.values() if item.get("median_ms") is not None]
    row["sink_median_ms"] = round(statistics.median(medians), 1) if medians else None
    return row


def run_dir(run: str) -> pathlib.Path:
    path = pathlib.Path(run)
    if (path / "steps").is_dir():
        return path
    root = pathlib.Path(os.environ.get("NEEDLETAIL_DATA_ROOT") or "~/needletail-data").expanduser()
    return root / run


def rows(directory: pathlib.Path) -> list[dict]:
    steps = sorted((pathlib.Path(directory) / "steps").glob("*/cell.json"),
                   key=lambda path: (load_json(path) or {}).get("started_unix") or 0)
    return [step_row(path.parent) for path in steps]


def fmt(value, digits=0) -> str:
    if value is None:
        return "-"
    if isinstance(value, float):
        return f"{value:.{digits}f}"
    return str(value)


def markdown(table: list[dict]) -> str:
    out = ["| cell | sender | children | pacing | public med/p95 | VLAN med | stalls n / longest s / "
           "min Mbit/s / backlog max MB | dips n / longest s / depth "
           "| busiest core med/max, si, steal | qdisc drop/requeue | SndbufErr | would_block / "
           "deferred / expired | sink p99/max ms, missing |",
           "|---|---|---|---|---|---|---|---|---|---|---|---|---|"]
    for row in table:
        dip = row.get("dips") or {}
        mesh = row.get("mesh") or {}
        q = row.get("qdisc") or {}
        out.append(
            f"| {row['name']} | {row.get('sender')} ({row.get('plan')}) | "
            f"{'+'.join(row.get('children') or [])} | {row.get('pacing') or 0} | "
            f"{fmt(row.get('public_median'))}/{fmt(row.get('public_p95'))} | "
            f"{fmt(row.get('vlan_median'))} | {(row.get('stalls') or {}).get('count', '-')} / "
            f"{(row.get('stalls') or {}).get('longest_s', '-')} / "
            f"{fmt((row.get('stalls') or {}).get('min_mbit'))} / "
            f"{fmt((row.get('stalls') or {}).get('backlog_max_mb'), 1)} | "
            f"{dip.get('count', '-')} / {dip.get('longest_s', '-')} / "
            f"{fmt(dip.get('deepest'), 2)} | {fmt(row.get('cpu_busiest_median'))}/"
            f"{fmt(row.get('cpu_busiest_max'))}, {fmt(row.get('softirq_max'))}, "
            f"{fmt(row.get('steal_max'))} | {q.get('drops', '-')}/{q.get('requeues', '-')} | "
            f"{fmt(row.get('udp_sndbuf_errors'))} | {mesh.get('would_block', '-')} / "
            f"{mesh.get('deferred', '-')} / {mesh.get('expired', '-')} | "
            f"{fmt(row.get('sink_p99_ms'))}/{fmt(row.get('sink_max_ms'))}, {row.get('sink_missing')} |")
    return "\n".join(out) + "\n"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("run")
    parser.add_argument("--out")
    parser.add_argument("--json")
    args = parser.parse_args()
    table = rows(run_dir(args.run))
    if not table:
        print(f"no steps in {run_dir(args.run)}", file=sys.stderr)
        return 1
    text = markdown(table)
    if args.out:
        pathlib.Path(args.out).write_text(text)
    else:
        print(text)
    if args.json:
        pathlib.Path(args.json).write_text(json.dumps(table, indent=1) + "\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
