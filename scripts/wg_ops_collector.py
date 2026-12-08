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


_REGION_COORDS: dict[str, tuple[float, float, str]] = {
    "us-east": (40.7128, -74.0060, "Newark"),
    "us-ord": (41.8781, -87.6298, "Chicago"),
    "us-lax": (34.0522, -118.2437, "Los Angeles"),
    "us-mia": (25.7617, -80.1918, "Miami"),
    "us-central": (32.7767, -96.7970, "Dallas"),
    "us-sea": (47.6062, -122.3321, "Seattle"),
    "us-west": (37.5485, -121.9886, "Fremont"),
    "ca-central": (43.6532, -79.3832, "Toronto"),
    "gb-lon": (51.5074, -0.1278, "London"),
    "nl-ams": (52.3676, 4.9041, "Amsterdam"),
    "de-fra-2": (50.1109, 8.6821, "Frankfurt"),
    "fr-par": (48.8566, 2.3522, "Paris"),
    "se-sto": (59.3293, 18.0686, "Stockholm"),
    "it-mil": (45.4642, 9.1900, "Milan"),
    "es-mad": (40.4168, -3.7038, "Madrid"),
    "ap-northeast": (35.6762, 139.6503, "Tokyo"),
    "ap-southeast": (-33.8688, 151.2093, "Sydney"),
    "ap-south": (1.3521, 103.8198, "Singapore"),
    "ap-west": (19.0760, 72.8777, "Mumbai"),
    "br-gru": (-23.5505, -46.6333, "São Paulo"),
}


def assemble_snapshot(
    mesh_payloads: list[tuple[dict[str, Any], dict[str, Any] | None]],
    contrib_payload: dict[str, Any] | None,
    now_unix_ms: int | None = None,
    contrib_targets: list[dict[str, Any]] | None = None,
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

    # Aggregate fleet-wide counters & latency histograms across all mesh nodes
    # so Performance & Overview panels reflect the entire fleet instead of only
    # the first scraped node.
    def _merge_hist(acc: dict[str, Any] | None, cur: Any) -> dict[str, Any] | None:
        if not isinstance(cur, dict):
            return acc
        cur_count = int(cur.get("count") or 0)
        if cur_count <= 0 and acc is not None:
            return acc
        if acc is None:
            return dict(cur)
        out = dict(acc)
        out["count"] = int(out.get("count") or 0) + cur_count
        if isinstance(cur.get("sum_us"), (int, float)):
            out["sum_us"] = int(out.get("sum_us") or 0) + int(cur["sum_us"])
        if isinstance(cur.get("max_us"), (int, float)):
            out["max_us"] = max(int(out.get("max_us") or 0), int(cur["max_us"]))
        if isinstance(cur.get("min_us"), (int, float)) and int(cur["min_us"]) > 0:
            prev_min = int(out.get("min_us") or 0)
            out["min_us"] = int(cur["min_us"]) if prev_min == 0 else min(prev_min, int(cur["min_us"]))
        # Keep worst-case / active p50/p95/p99 if buckets aren't present
        for pk in ("p50_us", "p95_us", "p99_us"):
            if isinstance(cur.get(pk), (int, float)) and cur_count > 0:
                out[pk] = max(int(out.get(pk) or 0), int(cur[pk]))
        if isinstance(cur.get("buckets"), list) and isinstance(out.get("buckets"), list) and len(cur["buckets"]) == len(out["buckets"]):
            merged_b = []
            for a_b, c_b in zip(out["buckets"], cur["buckets"]):
                if isinstance(a_b, dict) and isinstance(c_b, dict):
                    nb = dict(a_b)
                    nb["count"] = int(a_b.get("count") or 0) + int(c_b.get("count") or 0)
                    merged_b.append(nb)
                else:
                    merged_b.append(a_b)
            out["buckets"] = merged_b
        return out

    agg_relay: dict[str, Any] = {}
    agg_mesh_fec: dict[str, Any] = {}
    agg_llhls: dict[str, Any] = {}
    best_edge_base: dict[str, Any] | None = None
    relay_sum_keys = (
        "primary_sessions", "secondary_sessions", "authenticated_sessions", "controlled_sessions",
        "active_objects", "completed_objects", "active_object_bytes", "buffered_datagrams",
        "datagrams_received", "datagrams_rejected", "source_datagrams", "repair_datagrams",
        "duplicate_datagrams", "decoded_objects", "repair_assisted_objects", "fec_recovered_objects",
        "fec_recovered_source_symbols", "expired_objects", "evicted_objects",
        "failover_promotions", "failover_demotions", "bytes_received", "bytes_sent",
    )
    fec_sum_keys = (
        "tx_objects", "tx_protected_bytes", "tx_source_datagrams", "tx_repair_datagrams",
        "tx_wire_bytes", "tx_errors", "rx_wire_datagrams", "rx_wire_bytes",
        "rx_source_datagrams", "rx_repair_datagrams", "rx_decoded_objects", "rx_decoded_bytes",
        "rx_repaired_objects", "rx_repaired_source_datagrams", "rx_late_source_datagrams",
        "rx_presumed_lost_source_datagrams", "rx_dropped_datagrams",
    )

    for target, payload in mesh_payloads:
        if payload is None:
            continue
        online_count += 1
        if base is None:
            base = dict(payload)
        if best_edge_base is None and target.get("role") == "edge":
            best_edge_base = dict(payload)
        rs = payload.get("relay_session")
        if isinstance(rs, dict):
            if not agg_relay:
                agg_relay = dict(rs)
                for k in relay_sum_keys:
                    if k in agg_relay and isinstance(agg_relay[k], (int, float)):
                        agg_relay[k] = 0
            for k in relay_sum_keys:
                if isinstance(rs.get(k), (int, float)):
                    agg_relay[k] = int(agg_relay.get(k) or 0) + int(rs[k])
            for hk in ("decode_latency", "availability_latency", "publication_to_cache_latency", "relay_processing_latency"):
                if hk in rs:
                    agg_relay[hk] = _merge_hist(agg_relay.get(hk), rs.get(hk))
        mf = payload.get("mesh_fec")
        if isinstance(mf, dict):
            if not agg_mesh_fec:
                agg_mesh_fec = dict(mf)
                for k in fec_sum_keys:
                    if k in agg_mesh_fec and isinstance(agg_mesh_fec[k], (int, float)):
                        agg_mesh_fec[k] = 0
            for k in fec_sum_keys:
                if isinstance(mf.get(k), (int, float)):
                    agg_mesh_fec[k] = int(agg_mesh_fec.get(k) or 0) + int(mf[k])
        ll = payload.get("llhls_runtime")
        if isinstance(ll, dict):
            if not agg_llhls:
                agg_llhls = dict(ll)
            for hk in ("part_response_latency", "playlist_response_latency", "blocking_wait_latency", "request_latency"):
                if hk in ll:
                    agg_llhls[hk] = _merge_hist(agg_llhls.get(hk), ll.get(hk))
            for sk in ("exact_waiter_keys", "exact_waiter_registrations"):
                if isinstance(ll.get(sk), (int, float)):
                    agg_llhls[sk] = max(int(agg_llhls.get(sk) or 0), int(ll[sk]))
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
                # Drop stale/dead ghost streams whose last ingest exceeded stale_threshold_ms (e.g. hours-old idle slots).
                age_ms = s.get("last_ingest_age_ms")
                stale_ms = s.get("stale_threshold_ms") or 30000
                if isinstance(age_ms, (int, float)) and age_ms > stale_ms:
                    continue
                node_key = str(s.get("node_id") or target.get("name") or "")
                sid_key = str(s["stream_id"])
                streams_by_id[f"{node_key}:{sid_key}"] = s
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

    snapshot: dict[str, Any] = dict(best_edge_base or base) if (best_edge_base or base) is not None else {}
    if agg_relay:
        snapshot["relay_session"] = agg_relay
    if agg_mesh_fec:
        snapshot["mesh_fec"] = agg_mesh_fec
    if agg_llhls:
        snapshot["llhls_runtime"] = agg_llhls
    snapshot["schema"] = OPERATIONS_SNAPSHOT_SCHEMA
    snapshot["updated_unix_ms"] = ts
    snapshot["service"] = snapshot.get("service") or "needletail-wg-ops-collector"
    snapshot["status"] = "ok" if online_count > 0 or contrib_payload is not None else "awaiting_nodes"
    snapshot["nodes"] = sorted(nodes_by_id.values(), key=lambda n: str(n.get("node_id") or ""))[:128]
    snapshot["edge_services"] = sorted(edges_by_id.values(), key=lambda e: str(e.get("node_id") or e.get("service_id") or ""))[:64]
    if relay_by_id:
        snapshot["relay_nodes"] = sorted(relay_by_id.values(), key=lambda r: str(r.get("node_id") or ""))[:64]
    merged_links = sorted(
        links_by_key.values(),
        key=lambda l: (str(l.get("from_node_id") or ""), str(l.get("to_node_id") or ""), str(l.get("role") or "")),
    )[:256]
    snapshot["topology_links"] = merged_links
    snapshot["link_observations"] = merged_links
    # Contributor origins (multi-origin audio & VPU contributors) for map filtering,
    # node fleet tables, and ingest reporting.
    origins: list[dict[str, Any]] = []
    seen_origin_ids: set[str] = set()
    for c in contrib_targets or []:
        if not isinstance(c, dict):
            continue
        cid = str(c.get("name") or c.get("node_id") or "").strip()
        region = str(c.get("region") or "").strip()
        if not cid or cid in seen_origin_ids:
            continue
        seen_origin_ids.add(cid)
        coords = _REGION_COORDS.get(region)
        lat = c.get("latitude") if isinstance(c.get("latitude"), (int, float)) else (coords[0] if coords else None)
        lon = c.get("longitude") if isinstance(c.get("longitude"), (int, float)) else (coords[1] if coords else None)
        label = str(c.get("label") or (coords[2] if coords else "") or c.get("site") or cid)
        kind = str(c.get("kind") or "contributor")
        origins.append(
            {
                "node_id": cid,
                "region": region,
                "site": str(c.get("site") or label),
                "label": label,
                "kind": kind,
                "latitude": lat,
                "longitude": lon,
                "target_regions": list(c.get("target_regions") or []),
            }
        )
        nodes_by_id.setdefault(
            cid,
            {
                "node_id": cid,
                "provider": "Linode",
                "region": region,
                "zone": label,
                "role": "contributor",
                "latitude": lat,
                "longitude": lon,
                "contributor_streams": 1,
                "active_streams": 1,
                "draining": False,
            },
        )
    if origins:
        snapshot["contributor_origins"] = origins
    snapshot["nodes"] = sorted(nodes_by_id.values(), key=lambda n: str(n.get("node_id") or ""))[:128]
    # Scrub raw socket/VLAN peer addresses so public status snapshots never leak private IPs.
    snapshot.pop("connections", None)
    snapshot.pop("peers", None)
    # Sort by (edge-first, node_id, stream_id) so every active stream_id appears
    # immediately across edges without one stream starving others at the cap.
    snapshot["streams"] = sorted(
        streams_by_id.values(),
        key=lambda s: (
            0 if "-edge-" in str(s.get("node_id") or "") else 1,
            str(s.get("node_id") or ""),
            str(s.get("stream_id") or ""),
        ),
    )[:256]
    snapshot["alerts"] = alerts[:32]
    snapshot["activity"] = activity[:64]
    agg = dict(snapshot.get("aggregate") or {})
    agg["node_count"] = len(nodes_by_id)
    agg["healthy_nodes"] = online_count
    agg["edge_service_count"] = len(edges_by_id)
    unique_live_streams = {str(s.get("stream_id")) for s in streams_by_id.values() if s.get("stream_id") is not None}
    agg["active_streams"] = max(int(agg.get("active_streams") or 0), len(unique_live_streams))
    if contrib_payload is not None:
        agg["contributor_streams"] = max(
            int(agg.get("contributor_streams") or 0),
            len(contrib_payload.get("streams") or []),
            len(contrib_payload.get("ingest_sessions") or []),
        )
    agg["total_egress_capacity_bps"] = sum(
        int(e.get("egress_capacity_bps") or 0) for e in edges_by_id.values()
    ) or int(agg.get("total_egress_capacity_bps") or 0)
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
        self._contrib_status: dict[str, Any] | None = None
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
        all_contribs = [t for t in targets.get("contributors", []) if isinstance(t, dict)]
        contrib_targets = [t for t in all_contribs if t.get("status_url")]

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

        snap = assemble_snapshot(mesh_results, contrib_payload, contrib_targets=all_contribs)
        scrubbed_contrib = _scrub_snapshot(contrib_payload) if contrib_payload is not None else None
        with self._lock:
            self._snapshot = snap
            self._contrib_status = scrubbed_contrib
        return snap

    def latest_bytes(self) -> bytes:
        with self._lock:
            return json.dumps(self._snapshot).encode("utf-8")

    def latest_contrib_bytes(self) -> bytes | None:
        with self._lock:
            if self._contrib_status is None:
                return None
            return json.dumps(self._contrib_status).encode("utf-8")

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
            elif path in ("/api/status", "/api/status/"):
                body = state.latest_contrib_bytes()
                if body is None:
                    self._send_json(HTTPStatus.SERVICE_UNAVAILABLE, b'{"error":"contributor_unavailable"}\n')
                else:
                    self._send_json(HTTPStatus.OK, body)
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
