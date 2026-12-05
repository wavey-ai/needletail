#!/usr/bin/env python3
"""WireGuard Operations Snapshot Collector & HTTP server for the orchestrator.

Reads `/etc/needletail/collector-targets.json` (written by `linode-small-mesh-deploy.py
wg-sync`), scrapes every mesh node's private `--admin-bind` (`/api/mesh`) and
contributor (`/api/status`) over the encrypted WireGuard management subnet
(`10.100.0.0/24`), assembles a canonical `needletail.operations-snapshot.v1`
JSON document, and serves it on `127.0.0.1:19448/api/mesh` for Caddy + Leptos
Mission Control.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import json
import pathlib
import re
import ssl
import threading
import time
import urllib.request
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any

OPERATIONS_SNAPSHOT_SCHEMA = "needletail.operations-snapshot.v1"
MAX_RESPONSE_BYTES = 2 * 1024 * 1024
DEFAULT_BIND = "127.0.0.1:19448"
DEFAULT_TARGETS = "/etc/needletail/collector-targets.json"
_IPV4_RE = re.compile(r"\b(?:\d{1,3}\.){3}\d{1,3}(?::\d{1,5})?\b")
_SENSITIVE_QUERY_RE = re.compile(r"(?i)(?:^|[?&])(?:t|ticket|token|key|auth|sig|signature)=[^&\s]+")
_SENSITIVE_KEYS = frozenset({"query", "authorization", "cookie", "token", "ticket", "secret"})


def _scrub_snapshot(obj: Any, *, key: str = "") -> Any:
    """Recursively redact raw IPv4 addresses and any query/ticket/token fields from /api/mesh."""
    if isinstance(obj, dict):
        out: dict[str, Any] = {}
        for k, v in obj.items():
            lk = str(k).lower()
            if lk in _SENSITIVE_KEYS:
                out[k] = "" if isinstance(v, str) else None
            else:
                out[k] = _scrub_snapshot(v, key=lk)
        return out
    if isinstance(obj, list):
        return [_scrub_snapshot(v, key=key) for v in obj]
    if isinstance(obj, str):
        s = _SENSITIVE_QUERY_RE.sub("", obj)
        if key in ("peer", "addr", "target_addr", "mesh_peers", "playback_base_url", "url", "endpoint"):
            s = _IPV4_RE.sub("redacted-host", s)
        else:
            s = re.sub(r"\b10\.(?:90|100)\.\d{1,3}\.\d{1,3}(?::\d{1,5})?\b", "private-mesh", s)
        return s
    return obj


def _ssl_context(ca_cert: pathlib.Path | None, insecure: bool) -> ssl.SSLContext | None:
    if insecure:
        ctx = ssl.create_default_context()
        ctx.check_hostname = False
        ctx.verify_mode = ssl.CERT_NONE
        return ctx
    if ca_cert and ca_cert.is_file():
        return ssl.create_default_context(cafile=str(ca_cert))
    return None


def _fetch_json(url: str, timeout_s: float, ctx: ssl.SSLContext | None) -> dict[str, Any] | None:
    req = urllib.request.Request(
        url,
        headers={
            "Accept": "application/json",
            "User-Agent": "needletail-wg-ops-collector/1",
        },
    )
    try:
        with urllib.request.urlopen(req, timeout=timeout_s, context=ctx) as resp:
            raw = resp.read(MAX_RESPONSE_BYTES + 1)
            if len(raw) > MAX_RESPONSE_BYTES:
                return None
            doc = json.loads(raw.decode("utf-8"))
            return doc if isinstance(doc, dict) else None
    except Exception:
        return None


def assemble_snapshot(
    mesh_payloads: list[tuple[dict[str, Any], dict[str, Any] | None]],
    contrib_payload: dict[str, Any] | None,
    now_unix_ms: int | None = None,
) -> dict[str, Any]:
    """Assemble one canonical `needletail.operations-snapshot.v1` snapshot."""
    ts = now_unix_ms if now_unix_ms is not None else int(time.time() * 1000)
    base: dict[str, Any] | None = None
    nodes_by_id: dict[str, dict[str, Any]] = {}
    edges_by_id: dict[str, dict[str, Any]] = {}
    relay_by_id: dict[str, dict[str, Any]] = {}
    streams_by_id: dict[str, dict[str, Any]] = {}
    links_by_key: dict[tuple[str, str, str], dict[str, Any]] = {}
    conns_by_key: dict[tuple[str, str], dict[str, Any]] = {}
    alerts: list[dict[str, Any]] = []
    activity: list[dict[str, Any]] = []
    online_count = 0
    total_count = len(mesh_payloads)

    for target, payload in mesh_payloads:
        if payload is None:
            continue
        online_count += 1
        if base is None:
            base = dict(payload)
        for n in payload.get("nodes") or []:
            if isinstance(n, dict) and n.get("node_id"):
                nodes_by_id[str(n["node_id"])] = n
        self_node = payload.get("node")
        if isinstance(self_node, dict) and self_node.get("node_id"):
            nodes_by_id.setdefault(str(self_node["node_id"]), self_node)
        for e in payload.get("edge_services") or []:
            if isinstance(e, dict):
                key = str(e.get("service_id") or e.get("node_id") or target.get("name") or len(edges_by_id))
                edges_by_id[key] = e
        for r in payload.get("relay_nodes") or []:
            if isinstance(r, dict) and r.get("node_id"):
                relay_by_id[str(r["node_id"])] = r
        for s in payload.get("streams") or []:
            if isinstance(s, dict) and s.get("stream_id") is not None:
                streams_by_id[str(s["stream_id"])] = s
        for link in payload.get("topology_links") or []:
            if isinstance(link, dict) and link.get("from_node_id") and link.get("to_node_id"):
                lk = (str(link["from_node_id"]), str(link["to_node_id"]), str(link.get("role") or "primary"))
                links_by_key[lk] = dict(link)
        for obs in payload.get("link_observations") or []:
            if isinstance(obs, dict) and obs.get("from_node_id") and obs.get("to_node_id"):
                lk = (str(obs["from_node_id"]), str(obs["to_node_id"]), str(obs.get("role") or "primary"))
                prev = links_by_key.get(lk)
                prev_ts = int(prev.get("observed_unix_ms") or 0) if prev else -1
                cur_ts = int(obs.get("observed_unix_ms") or 0)
                if prev is None or cur_ts >= prev_ts:
                    entry = dict(obs)
                    if entry.get("rtt_us") is None and isinstance(entry.get("rtt_ms"), (int, float)):
                        entry["rtt_us"] = int(round(float(entry["rtt_ms"]) * 1000.0))
                    if not entry.get("reporting"):
                        entry["reporting"] = str(entry.get("method") or "measured")
                    if entry.get("state") == "measured":
                        entry["state"] = "healthy"
                    links_by_key[lk] = entry
        for c in payload.get("connections") or []:
            if isinstance(c, dict) and c.get("source_node_id") and c.get("target_node_id"):
                ck = (str(c["source_node_id"]), str(c["target_node_id"]))
                conns_by_key[ck] = c
        for a in payload.get("alerts") or []:
            if isinstance(a, dict):
                alerts.append(a)
        for ev in payload.get("activity") or []:
            if isinstance(ev, dict):
                activity.append(ev)

    snapshot: dict[str, Any] = dict(base) if base is not None else {}
    snapshot["schema"] = OPERATIONS_SNAPSHOT_SCHEMA
    snapshot["updated_unix_ms"] = ts
    snapshot["service"] = snapshot.get("service") or "needletail-wg-ops-collector"
    snapshot["status"] = "ok" if online_count > 0 or contrib_payload is not None else "awaiting_nodes"
    snapshot["nodes"] = sorted(nodes_by_id.values(), key=lambda n: str(n.get("node_id") or ""))[:64]
    snapshot["edge_services"] = sorted(edges_by_id.values(), key=lambda e: str(e.get("node_id") or e.get("service_id") or ""))[:64]
    if relay_by_id:
        snapshot["relay_nodes"] = sorted(relay_by_id.values(), key=lambda r: str(r.get("node_id") or ""))[:64]
    merged_links = sorted(
        links_by_key.values(),
        key=lambda l: (str(l.get("from_node_id") or ""), str(l.get("to_node_id") or ""), str(l.get("role") or "")),
    )[:64]
    snapshot["topology_links"] = merged_links
    snapshot["link_observations"] = merged_links
    # Scrub raw socket/VLAN peer addresses so public status snapshots never leak private IPs.
    snapshot.pop("connections", None)
    snapshot.pop("peers", None)
    snapshot["streams"] = list(streams_by_id.values())[:64]
    snapshot["alerts"] = alerts[:32]
    snapshot["activity"] = activity[:64]
    agg = dict(snapshot.get("aggregate") or {})
    agg["node_count"] = len(nodes_by_id)
    agg["healthy_nodes"] = online_count
    agg["edge_service_count"] = len(edges_by_id)
    snapshot["aggregate"] = agg
    if contrib_payload is not None:
        snapshot["contributor"] = contrib_payload
    snapshot["orchestration"] = {
        "collector": {
            "authority": "needletail-wg-ops-collector",
            "role": "orchestrator-scraper",
            "nodes_current": online_count,
            "nodes_stale": max(0, total_count - online_count),
            "nodes_awaiting": 0 if total_count > 0 else 1,
        },
        "telemetry_collection": {
            "mode": "wireguard-https-pull",
            "single_fleet_poller": True,
            "sources_expected": total_count,
            "sources_current": online_count,
            "sources_stale": max(0, total_count - online_count),
        },
    }
    return _scrub_snapshot(snapshot)


class CollectorState:
    def __init__(
        self,
        targets_file: pathlib.Path,
        *,
        poll_interval_s: float = 2.0,
        timeout_s: float = 2.0,
        ca_cert: pathlib.Path | None = None,
        insecure: bool = False,
    ) -> None:
        self._targets_file = targets_file
        self._poll_interval_s = poll_interval_s
        self._timeout_s = timeout_s
        self._ssl_ctx = _ssl_context(ca_cert, insecure)
        self._lock = threading.Lock()
        self._snapshot: dict[str, Any] = assemble_snapshot([], None)
        self._stop = threading.Event()

    def read_targets(self) -> dict[str, Any]:
        if not self._targets_file.is_file():
            return {"contributors": [], "mesh_nodes": []}
        try:
            doc = json.loads(self._targets_file.read_text(encoding="utf-8"))
            return doc if isinstance(doc, dict) else {"contributors": [], "mesh_nodes": []}
        except Exception:
            return {"contributors": [], "mesh_nodes": []}

    def poll_once(self) -> dict[str, Any]:
        targets = self.read_targets()
        mesh_targets = [t for t in targets.get("mesh_nodes", []) if isinstance(t, dict) and t.get("mesh_url")]
        contrib_targets = [t for t in targets.get("contributors", []) if isinstance(t, dict) and t.get("status_url")]

        mesh_results: list[tuple[dict[str, Any], dict[str, Any] | None]] = []
        contrib_payload: dict[str, Any] | None = None

        with concurrent.futures.ThreadPoolExecutor(max_workers=16) as pool:
            mesh_futs = [
                (t, pool.submit(_fetch_json, str(t["mesh_url"]), self._timeout_s, self._ssl_ctx))
                for t in mesh_targets
            ]
            contrib_futs = [
                pool.submit(_fetch_json, str(t["status_url"]), self._timeout_s, self._ssl_ctx)
                for t in contrib_targets
            ]
            for target, fut in mesh_futs:
                mesh_results.append((target, fut.result()))
            for fut in contrib_futs:
                res = fut.result()
                if res is not None and contrib_payload is None:
                    contrib_payload = res

        snap = assemble_snapshot(mesh_results, contrib_payload)
        with self._lock:
            self._snapshot = snap
        return snap

    def latest_bytes(self) -> bytes:
        with self._lock:
            return json.dumps(self._snapshot).encode("utf-8")

    def start_background(self) -> threading.Thread:
        def _loop() -> None:
            while not self._stop.is_set():
                try:
                    self.poll_once()
                except Exception:
                    pass
                self._stop.wait(self._poll_interval_s)

        thread = threading.Thread(target=_loop, name="wg-ops-poller", daemon=True)
        thread.start()
        return thread

    def stop(self) -> None:
        self._stop.set()


def make_server(bind: str, state: CollectorState) -> ThreadingHTTPServer:
    host, _, port_str = bind.rpartition(":")
    port = int(port_str) if port_str else 19448
    host = host or "127.0.0.1"

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
            return

        def _send_json(self, status: HTTPStatus, body: bytes) -> None:
            self.send_response(status)
            self.send_header("Content-Type", "application/json; charset=utf-8")
            self.send_header("Cache-Control", "no-store")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_GET(self) -> None:  # noqa: N802
            path = self.path.split("?", 1)[0]
            if path in ("/api/mesh", "/api/mesh/"):
                self._send_json(HTTPStatus.OK, state.latest_bytes())
            elif path in ("/healthz", "/readyz"):
                self._send_json(HTTPStatus.OK, b'{"ok":true}\n')
            else:
                self._send_json(HTTPStatus.NOT_FOUND, b'{"error":"not_found"}\n')

    return ThreadingHTTPServer((host, port), Handler)


def main(argv: list[str] | None = None) -> None:
    p = argparse.ArgumentParser(description="WireGuard Operations Snapshot Collector HTTP server")
    p.add_argument("--bind", default=DEFAULT_BIND, help="Listen address (default 127.0.0.1:19448)")
    p.add_argument("--targets-file", default=DEFAULT_TARGETS, help="Path to collector-targets.json")
    p.add_argument("--poll-interval-s", type=float, default=2.0)
    p.add_argument("--timeout-s", type=float, default=2.0)
    p.add_argument("--ca-cert", default="", help="Optional CA bundle PEM for private node TLS")
    p.add_argument("--insecure", action="store_true", help="Accept self-signed certs over WireGuard")
    args = p.parse_args(argv)

    ca_path = pathlib.Path(args.ca_cert) if args.ca_cert else None
    state = CollectorState(
        pathlib.Path(args.targets_file),
        poll_interval_s=args.poll_interval_s,
        timeout_s=args.timeout_s,
        ca_cert=ca_path,
        insecure=args.insecure,
    )
    state.poll_once()
    state.start_background()
    server = make_server(args.bind, state)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        state.stop()
        server.server_close()


if __name__ == "__main__":
    main()
