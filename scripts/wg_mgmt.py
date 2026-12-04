#!/usr/bin/env python3
"""WireGuard management subnet (10.100.0.0/24) helpers for Needletail.

Provides deterministic private management IPs, hub/peer wg0.conf rendering,
SSH config generation, and collector target lists so admin/telemetry traffic
(av-mesh --admin-bind, av-contrib /api/status, SSH) stays on an encrypted
cross-region WireGuard overlay rooted at the orchestration Linode.
"""

from __future__ import annotations

import ipaddress
import pathlib
import subprocess
from typing import Callable, Iterable

WG_SUBNET_DEFAULT = "10.100.0.0/24"
WG_HUB_IP_DEFAULT = "10.100.0.1"
WG_LISTEN_PORT_DEFAULT = 51820
WG_FIRST_NODE_HOST = 10
WG_LAST_NODE_HOST = 250
ADMIN_BIND_PORT_DEFAULT = 19446
CONTRIB_ADMIN_PORT_DEFAULT = 19443


def allocate_wg_ips(
    node_names: Iterable[str],
    existing: dict[str, str] | None = None,
    subnet: str = WG_SUBNET_DEFAULT,
) -> dict[str, str]:
    """Assign deterministic, collision-free WireGuard IPv4 addresses to nodes.

    Existing valid assignments inside `subnet` are preserved so scaling or
    re-deploying never renumbers running peers. New nodes receive the lowest
    free host address starting at `.10` (reserving `.1` for the hub and
    `.2..9` for operator laptops / secondary ops hosts).
    """
    net = ipaddress.IPv4Network(subnet, strict=False)
    hub_ip = str(net.network_address + 1)
    assigned: dict[str, str] = {}
    used: set[str] = {hub_ip}

    if existing:
        for name, raw_ip in sorted(existing.items()):
            if not raw_ip:
                continue
            ip_str = str(raw_ip).split("/")[0]
            try:
                addr = ipaddress.IPv4Address(ip_str)
            except ipaddress.AddressValueError:
                continue
            if addr in net and ip_str not in used:
                assigned[name] = ip_str
                used.add(ip_str)

    host_iter = (
        str(net.network_address + offset)
        for offset in range(WG_FIRST_NODE_HOST, min(WG_LAST_NODE_HOST + 1, net.num_addresses - 1))
    )

    def next_free() -> str:
        for candidate in host_iter:
            if candidate not in used:
                used.add(candidate)
                return candidate
        raise ValueError(f"WireGuard subnet {subnet} exhausted (max {WG_LAST_NODE_HOST - WG_FIRST_NODE_HOST + 1} peers)")

    out: dict[str, str] = {}
    for name in sorted(set(node_names)):
        out[name] = assigned[name] if name in assigned else next_free()
    return out


def render_hub_config(
    hub_private_key: str,
    peers: Iterable[dict],
    hub_ip: str = WG_HUB_IP_DEFAULT,
    prefix_len: int = 24,
    listen_port: int = WG_LISTEN_PORT_DEFAULT,
) -> str:
    """Render `/etc/wireguard/wg0.conf` for the orchestration Linode hub."""
    lines = [
        "# Managed by Needletail orchestrator (scripts/wg_mgmt.py)",
        "[Interface]",
        f"Address = {hub_ip}/{prefix_len}",
        f"ListenPort = {listen_port}",
        f"PrivateKey = {hub_private_key.strip()}",
        "SaveConfig = false",
        "",
    ]
    for peer in sorted(peers, key=lambda item: item["name"]):
        pubkey = peer["public_key"].strip()
        wg_ip = str(peer["wg_ipv4"]).split("/")[0]
        lines += [
            f"# {peer['name']} ({peer.get('region', '-')}, {peer.get('role', '-')})",
            "[Peer]",
            f"PublicKey = {pubkey}",
            f"AllowedIPs = {wg_ip}/32",
        ]
        if peer.get("endpoint"):
            lines.append(f"Endpoint = {peer['endpoint']}")
        lines.append("")
    return "\n".join(lines).rstrip() + "\n"


def render_peer_config(
    peer_private_key: str,
    peer_wg_ip: str,
    hub_public_key: str,
    hub_endpoint: str,
    subnet: str = WG_SUBNET_DEFAULT,
    prefix_len: int = 24,
    persistent_keepalive: int = 25,
) -> str:
    """Render `/etc/wireguard/wg0.conf` for a mesh Linode peer."""
    ip_only = str(peer_wg_ip).split("/")[0]
    lines = [
        "# Managed by Needletail orchestrator (scripts/wg_mgmt.py)",
        "[Interface]",
        f"Address = {ip_only}/{prefix_len}",
        f"PrivateKey = {peer_private_key.strip()}",
        "SaveConfig = false",
        "",
        "[Peer]",
        f"PublicKey = {hub_public_key.strip()}",
        f"Endpoint = {hub_endpoint.strip()}",
        f"AllowedIPs = {subnet}",
        f"PersistentKeepalive = {persistent_keepalive}",
        "",
    ]
    return "\n".join(lines)


def render_collector_targets(
    nodes: dict[str, dict],
    admin_port: int = ADMIN_BIND_PORT_DEFAULT,
    contrib_port: int = CONTRIB_ADMIN_PORT_DEFAULT,
) -> dict:
    """Build private WireGuard scrape targets for needletail-operations-collector."""
    edges: list[dict] = []
    contributors: list[dict] = []
    for name in sorted(nodes):
        node = nodes[name]
        if node.get("slot"):
            continue
        wg_ip = (node.get("wg_ipv4") or "").split("/")[0]
        if not wg_ip:
            continue
        role = node.get("role", "")
        entry = {
            "name": name,
            "role": role,
            "region": node.get("region"),
            "site": node.get("site"),
            "wg_ipv4": wg_ip,
        }
        if role == "contributor":
            entry["status_url"] = f"https://{wg_ip}:{contrib_port}/api/status"
            contributors.append(entry)
        elif role in ("distributor", "edge", "backbone"):
            entry["mesh_url"] = f"https://{wg_ip}:{admin_port}/api/mesh"
            edges.append(entry)
    return {
        "schema": "needletail.wg-collector-targets.v1",
        "contributors": contributors,
        "mesh_nodes": edges,
    }


def render_ssh_config(nodes: dict[str, dict], user: str = "root") -> str:
    """Render an SSH config snippet targeting every mesh node over WireGuard."""
    lines = [
        "# Managed by Needletail orchestrator (scripts/wg_mgmt.py)",
        "# Include this file from ~/.ssh/config: Include config.d/needletail-wg.conf",
        "",
    ]
    for name in sorted(nodes):
        node = nodes[name]
        if node.get("slot"):
            continue
        wg_ip = (node.get("wg_ipv4") or "").split("/")[0]
        if not wg_ip:
            continue
        lines += [
            f"Host {name}",
            f"    HostName {wg_ip}",
            f"    User {user}",
            "    StrictHostKeyChecking accept-new",
            "",
        ]
    return "\n".join(lines)


def generate_local_keypair() -> tuple[str, str]:
    """Generate a WireGuard keypair using local `wg` CLI."""
    priv = subprocess.check_output(["wg", "genkey"], text=True).strip()
    pub = subprocess.check_output(["wg", "pubkey"], input=priv + "\n", text=True).strip()
    return priv, pub


def bootstrap_peer_over_ssh(
    node: dict,
    wg_ip: str,
    hub_public_key: str,
    hub_endpoint: str,
    ssh_run: Callable[[dict, str], str],
    subnet: str = WG_SUBNET_DEFAULT,
) -> str:
    """Install WireGuard on a mesh node, generate its key on-host, and start wg0.

    Returns the node's WireGuard public key. The peer private key never leaves
    the remote host.
    """
    ip_only = str(wg_ip).split("/")[0]
    script = f"""set -euo pipefail
if ! command -v wg >/dev/null 2>&1; then
  export DEBIAN_FRONTEND=noninteractive
  apt-get update -qq && apt-get install -y -qq wireguard-tools >/dev/null
fi
install -d -m 700 /etc/wireguard
if [ ! -f /etc/wireguard/peer.key ]; then
  umask 077
  wg genkey > /etc/wireguard/peer.key
fi
PRIV=$(cat /etc/wireguard/peer.key)
PUB=$(printf '%s\\n' "$PRIV" | wg pubkey)
umask 077
cat > /etc/wireguard/wg0.conf <<EOF
# Managed by Needletail orchestrator
[Interface]
Address = {ip_only}/24
PrivateKey = $PRIV
SaveConfig = false

[Peer]
PublicKey = {hub_public_key.strip()}
Endpoint = {hub_endpoint.strip()}
AllowedIPs = {subnet}
PersistentKeepalive = 25
EOF
chmod 600 /etc/wireguard/wg0.conf
systemctl enable wg-quick@wg0 >/dev/null 2>&1 || true
systemctl restart wg-quick@wg0
printf '%s\\n' "$PUB"
"""
    output = ssh_run(node, script).strip().splitlines()
    if not output:
        raise RuntimeError(f"wg bootstrap on {node.get('name')} returned no public key")
    return output[-1].strip()


def write_hub_config_atomic(path: pathlib.Path, content: str) -> None:
    """Write `/etc/wireguard/wg0.conf` with 0600 permissions atomically."""
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(".conf.tmp")
    tmp.write_text(content, encoding="utf-8")
    tmp.chmod(0o600)
    tmp.replace(path)
