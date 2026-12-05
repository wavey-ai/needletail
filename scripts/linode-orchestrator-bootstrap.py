#!/usr/bin/env python3
"""Provision and bootstrap the single Needletail orchestration Linode.

The orchestration Linode is a non-media control host (default: g6-standard-1,
$12/mo) that runs:
  - WireGuard management hub (wg0, 10.100.0.1/24, UDP 51820)
  - wavey-agent (Cloudflare Worker API <-> Linode mesh kit executor)
  - needletail-operations-collector (scrapes mesh nodes over 10.100.0.0/24)
  - Caddy serving the Leptos mission-control/dist/ WASM UI with automatic TLS,
    proxying /api/mesh -> local collector and /v1/* -> https://api.wavey.io.

Credentials: reads LINODE_TOKEN / LINODE_PAT or NEEDLETAIL_LINODE_TOKEN_FILE
(default ../LINODE_PAT beside this repo). Never prints, logs, or passes tokens
on command lines.
"""

from __future__ import annotations

import argparse
import json
import os
import pathlib
import secrets
import subprocess
import sys
import time
import urllib.error
import urllib.request
from typing import Any

SCRIPT_DIR = pathlib.Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parent
sys.path.insert(0, str(SCRIPT_DIR))

import wg_mgmt  # noqa: E402

LINODE_API = "https://api.linode.com/v4"
ORCHESTRATOR_TAG = "needletail-orchestrator"
DEFAULT_PLAN = "g6-standard-1"
DEFAULT_REGION = "us-east"
DEFAULT_IMAGE = "linode/ubuntu24.04"
DEFAULT_DOMAIN = "ops.wavey.io"
DEFAULT_CLOUD_API = "https://api.wavey.io"
DEFAULT_COLLECTOR_PORT = 19448
DEFAULT_STATE_PATH = REPO_ROOT / "target" / "orchestrator" / "state.json"
CADDY_TEMPLATE_PATH = REPO_ROOT / "deploy" / "orchestrator" / "Caddyfile.tmpl"


def load_linode_token(token_file: pathlib.Path | None = None) -> str:
    for env_key in ("LINODE_TOKEN", "LINODE_PAT"):
        val = os.environ.get(env_key, "").strip()
        if val:
            return val
    candidates: list[pathlib.Path] = []
    if token_file:
        candidates.append(token_file)
    if os.environ.get("NEEDLETAIL_LINODE_TOKEN_FILE"):
        candidates.append(pathlib.Path(os.environ["NEEDLETAIL_LINODE_TOKEN_FILE"]))
    candidates += [
        REPO_ROOT.parent / "LINODE_PAT",
        REPO_ROOT.parent / "arch-us-east-archive" / "creds" / "LINODE_PAT",
        pathlib.Path.home() / "wavey.ai" / "LINODE_PAT",
    ]
    for path in candidates:
        if path.is_file():
            tok = path.read_text(encoding="utf-8").strip()
            if tok:
                return tok
    raise SystemExit(
        "Linode API token not found. Set LINODE_TOKEN or NEEDLETAIL_LINODE_TOKEN_FILE "
        "(mode 600 file; never pass a token on the command line)."
    )


class LinodeApi:
    def __init__(self, token: str) -> None:
        self._token = token

    def call(self, method: str, path: str, body: dict[str, Any] | None = None) -> Any:
        data = json.dumps(body).encode("utf-8") if body is not None else None
        req = urllib.request.Request(
            f"{LINODE_API}{path}",
            data=data,
            method=method,
            headers={
                "Authorization": f"Bearer {self._token}",
                "Content-Type": "application/json",
                "Accept": "application/json",
            },
        )
        try:
            with urllib.request.urlopen(req, timeout=30) as resp:
                raw = resp.read().decode("utf-8")
                return json.loads(raw) if raw else {}
        except urllib.error.HTTPError as exc:
            detail = exc.read().decode("utf-8", errors="replace")
            raise RuntimeError(f"Linode API {method} {path} -> HTTP {exc.code}: {detail}") from None


def detect_operator_ipv4() -> str:
    for url in ("https://api.ipify.org", "https://ifconfig.me/ip"):
        try:
            with urllib.request.urlopen(url, timeout=8) as resp:
                ip = resp.read().decode("utf-8").strip()
                if ip and "." in ip:
                    return ip
        except Exception:
            continue
    raise SystemExit("Could not detect operator public IPv4; pass --operator-cidr <ip>/32")


def orchestrator_firewall_rules(
    operator_cidr: str,
    wg_port: int = wg_mgmt.WG_LISTEN_PORT_DEFAULT,
    allow_public_https: bool = True,
) -> dict[str, Any]:
    """Build strict Cloud Firewall rules for the orchestration Linode."""
    inbound: list[dict[str, Any]] = [
        {
            "label": "operator-ssh",
            "action": "ACCEPT",
            "protocol": "TCP",
            "ports": "22",
            "addresses": {"ipv4": [operator_cidr]},
        },
        {
            "label": "wg-mgmt-hub",
            "action": "ACCEPT",
            "protocol": "UDP",
            "ports": str(wg_port),
            "addresses": {"ipv4": ["0.0.0.0/0"], "ipv6": ["::/0"]},
        },
    ]
    if allow_public_https:
        inbound.append(
            {
                "label": "hosted-ui-https",
                "action": "ACCEPT",
                "protocol": "TCP",
                "ports": "80, 443",
                "addresses": {"ipv4": ["0.0.0.0/0"], "ipv6": ["::/0"]},
            }
        )
    return {
        "inbound_policy": "DROP",
        "outbound_policy": "ACCEPT",
        "inbound": inbound,
        "outbound": [],
    }


def render_caddyfile(
    domain: str,
    collector_port: int = DEFAULT_COLLECTOR_PORT,
    cloud_api_upstream: str = DEFAULT_CLOUD_API,
    ui_dist_dir: str = "/var/www/needletail-mission-control",
) -> str:
    tmpl = CADDY_TEMPLATE_PATH.read_text(encoding="utf-8")
    return (
        tmpl.replace("{domain}", domain)
        .replace("{collector_port}", str(collector_port))
        .replace("{cloud_api_upstream}", cloud_api_upstream.rstrip("/"))
        .replace("{ui_dist_dir}", ui_dist_dir)
    )


def render_collector_unit(
    bind_port: int = DEFAULT_COLLECTOR_PORT,
    targets_file: str = "/etc/needletail/collector-targets.json",
) -> str:
    return f"""[Unit]
Description=Needletail Operations Snapshot Collector (WireGuard management plane)
After=network-online.target wg-quick@wg0.service
Wants=network-online.target wg-quick@wg0.service

[Service]
Type=simple
User=needletail
Group=needletail
ExecStart=/usr/bin/python3 /usr/local/bin/wg_ops_collector.py --bind 127.0.0.1:{bind_port} --targets-file {targets_file} --insecure
Restart=always
RestartSec=2
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true

[Install]
WantedBy=multi-user.target
"""


def render_bootstrap_script(
    domain: str,
    collector_port: int = DEFAULT_COLLECTOR_PORT,
    cloud_api_upstream: str = DEFAULT_CLOUD_API,
    wg_subnet: str = wg_mgmt.WG_SUBNET_DEFAULT,
    wg_hub_ip: str = wg_mgmt.WG_HUB_IP_DEFAULT,
    wg_port: int = wg_mgmt.WG_LISTEN_PORT_DEFAULT,
) -> str:
    caddy = render_caddyfile(domain, collector_port, cloud_api_upstream)
    unit = render_collector_unit(collector_port)
    return f"""#!/usr/bin/env bash
set -euo pipefail

export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq wireguard-tools caddy curl python3 openssh-client git ca-certificates >/dev/null

# Node 22 for wavey-agent
if ! command -v node >/dev/null 2>&1 || [ "$(node -v | sed 's/v\\([0-9]*\\).*/\\1/')" -lt 22 ]; then
  curl -fsSL https://deb.nodesource.com/setup_22.x | bash - >/dev/null
  apt-get install -y -qq nodejs >/dev/null
fi

id -u needletail >/dev/null 2>&1 || useradd --system --create-home --shell /bin/bash needletail
install -d -m 755 /var/www/needletail-mission-control /etc/needletail
install -d -m 700 /etc/wireguard

# Generate WireGuard hub keypair once (private key stays on host)
if [ ! -f /etc/wireguard/hub.key ]; then
  umask 077
  wg genkey > /etc/wireguard/hub.key
  wg pubkey < /etc/wireguard/hub.key > /etc/wireguard/hub.pub
  chmod 644 /etc/wireguard/hub.pub
fi

HUB_PRIV=$(cat /etc/wireguard/hub.key)
if [ ! -f /etc/wireguard/wg0.conf ]; then
  umask 077
  cat > /etc/wireguard/wg0.conf <<EOF
# Managed by Needletail orchestrator
[Interface]
Address = {wg_hub_ip}/24
ListenPort = {wg_port}
PrivateKey = $HUB_PRIV
SaveConfig = false
EOF
  chmod 600 /etc/wireguard/wg0.conf
fi

# Enable IP forwarding inside management subnet only
sysctl -w net.ipv4.ip_forward=1 >/dev/null
cat > /etc/sysctl.d/99-needletail-wg.conf <<EOF
net.ipv4.ip_forward = 1
EOF

systemctl enable wg-quick@wg0 >/dev/null 2>&1 || true
systemctl restart wg-quick@wg0

cat > /etc/caddy/Caddyfile <<'CADDYEOF'
{caddy}CADDYEOF
systemctl enable caddy >/dev/null 2>&1 || true
systemctl restart caddy

cat > /etc/systemd/system/needletail-operations-collector.service <<'UNITEOF'
{unit}UNITEOF
systemctl daemon-reload

echo "ORCHESTRATOR_WG_PUBKEY=$(cat /etc/wireguard/hub.pub)"
echo "ORCHESTRATOR_WG_SUBNET={wg_subnet}"
"""


def load_ssh_pubkey(path: pathlib.Path | None = None) -> str:
    candidates = [path] if path else [
        pathlib.Path.home() / ".ssh" / "id_ed25519.pub",
        pathlib.Path.home() / ".ssh" / "id_rsa.pub",
    ]
    for p in candidates:
        if p and p.is_file():
            return p.read_text(encoding="utf-8").strip()
    raise SystemExit("No SSH public key found (~/.ssh/id_ed25519.pub); pass --ssh-pubkey")


def cmd_render(args: argparse.Namespace) -> None:
    out_dir = pathlib.Path(args.out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    operator_cidr = args.operator_cidr or "203.0.113.10/32"
    fw = orchestrator_firewall_rules(operator_cidr, args.wg_port, not args.no_public_https)
    caddy = render_caddyfile(args.domain, args.collector_port, args.cloud_api)
    script = render_bootstrap_script(
        args.domain,
        args.collector_port,
        args.cloud_api,
        args.wg_subnet,
        args.wg_hub_ip,
        args.wg_port,
    )
    (out_dir / "firewall-rules.json").write_text(json.dumps(fw, indent=2) + "\n", encoding="utf-8")
    (out_dir / "Caddyfile").write_text(caddy, encoding="utf-8")
    (out_dir / "bootstrap.sh").write_text(script, encoding="utf-8")
    (out_dir / "bootstrap.sh").chmod(0o755)
    print(f"Rendered orchestrator artifacts to {out_dir}")


def cmd_up(args: argparse.Namespace) -> None:
    state_path = pathlib.Path(args.state)
    if state_path.exists():
        existing = json.loads(state_path.read_text(encoding="utf-8"))
        raise SystemExit(
            f"Orchestrator state already exists at {state_path} "
            f"(linode_id={existing.get('linode_id')}, ip={existing.get('public_ipv4')}). "
            "Run `status` or `down` first."
        )
    token = load_linode_token(pathlib.Path(args.token_file) if args.token_file else None)
    api = LinodeApi(token)
    operator_cidr = args.operator_cidr or f"{detect_operator_ipv4()}/32"
    ssh_pubkey = load_ssh_pubkey(pathlib.Path(args.ssh_pubkey) if args.ssh_pubkey else None)
    label = args.label or f"nt-orch-{args.region}"

    linode = api.call(
        "POST",
        "/linode/instances",
        {
            "label": label,
            "region": args.region,
            "type": args.plan,
            "image": args.image,
            "root_pass": secrets.token_urlsafe(32),
            "authorized_keys": [ssh_pubkey],
            "tags": [ORCHESTRATOR_TAG],
            "booted": True,
        },
    )
    linode_id = linode["id"]
    public_ipv4 = linode["ipv4"][0]

    fw_rules = orchestrator_firewall_rules(operator_cidr, args.wg_port, not args.no_public_https)
    fw = api.call(
        "POST",
        "/networking/firewalls",
        {
            "label": f"{label}-fw",
            "tags": [ORCHESTRATOR_TAG],
            "rules": fw_rules,
            "devices": {"linodes": [linode_id]},
        },
    )

    state = {
        "label": label,
        "linode_id": linode_id,
        "firewall_id": fw["id"],
        "region": args.region,
        "plan": args.plan,
        "public_ipv4": public_ipv4,
        "operator_cidr": operator_cidr,
        "domain": args.domain,
        "wg_subnet": args.wg_subnet,
        "wg_hub_ip": args.wg_hub_ip,
        "wg_port": args.wg_port,
        "created_at": int(time.time()),
    }
    state_path.parent.mkdir(parents=True, exist_ok=True)
    state_path.write_text(json.dumps(state, indent=2) + "\n", encoding="utf-8")
    state_path.chmod(0o600)
    print(json.dumps(state, indent=2))


def cmd_status(args: argparse.Namespace) -> None:
    state_path = pathlib.Path(args.state)
    if not state_path.exists():
        print("No orchestrator state file found.")
        return
    state = json.loads(state_path.read_text(encoding="utf-8"))
    print(json.dumps(state, indent=2))


def cmd_bootstrap(args: argparse.Namespace) -> None:
    state_path = pathlib.Path(args.state)
    if not state_path.exists():
        raise SystemExit(f"No orchestrator state at {state_path}; run `up` first.")
    state = json.loads(state_path.read_text(encoding="utf-8"))
    ip = state["public_ipv4"]
    script = render_bootstrap_script(
        args.domain or state.get("domain", DEFAULT_DOMAIN),
        args.collector_port,
        args.cloud_api,
        state.get("wg_subnet", wg_mgmt.WG_SUBNET_DEFAULT),
        state.get("wg_hub_ip", wg_mgmt.WG_HUB_IP_DEFAULT),
        state.get("wg_port", wg_mgmt.WG_LISTEN_PORT_DEFAULT),
    )
    res = subprocess.run(
        ["ssh", "-o", "StrictHostKeyChecking=accept-new", f"root@{ip}", "bash", "-s"],
        input=script,
        text=True,
        capture_output=True,
        check=True,
    )
    print(res.stdout, end="")
    for line in res.stdout.splitlines():
        if line.startswith("ORCHESTRATOR_WG_PUBKEY="):
            state["wg_public_key"] = line.split("=", 1)[1].strip()
    collector_script = SCRIPT_DIR / "wg_ops_collector.py"
    subprocess.run(
        ["scp", "-o", "StrictHostKeyChecking=accept-new", str(collector_script), f"root@{ip}:/usr/local/bin/wg_ops_collector.py"],
        check=True,
    )
    subprocess.run(
        [
            "ssh",
            "-o",
            "StrictHostKeyChecking=accept-new",
            f"root@{ip}",
            "chmod 755 /usr/local/bin/wg_ops_collector.py && systemctl enable --now needletail-operations-collector.service",
        ],
        check=True,
    )
    if args.ui_dist:
        dist = pathlib.Path(args.ui_dist)
        if not dist.is_dir():
            raise SystemExit(f"--ui-dist not found: {dist} (run `make -C mission-control build`)")
        subprocess.run(
            ["scp", "-r", "-o", "StrictHostKeyChecking=accept-new", f"{dist}/.", f"root@{ip}:/var/www/needletail-mission-control/"],
            check=True,
        )
        print(f"Uploaded Leptos Mission Control bundle from {dist}")
    state_path.write_text(json.dumps(state, indent=2) + "\n", encoding="utf-8")


def cmd_down(args: argparse.Namespace) -> None:
    state_path = pathlib.Path(args.state)
    if not state_path.exists():
        print("No orchestrator state file found; nothing to delete.")
        return
    state = json.loads(state_path.read_text(encoding="utf-8"))
    token = load_linode_token(pathlib.Path(args.token_file) if args.token_file else None)
    api = LinodeApi(token)
    if state.get("linode_id"):
        api.call("DELETE", f"/linode/instances/{state['linode_id']}")
        print(f"Deleted orchestrator Linode {state['linode_id']} ({state.get('label')})")
    if state.get("firewall_id"):
        api.call("DELETE", f"/networking/firewalls/{state['firewall_id']}")
        print(f"Deleted orchestrator firewall {state['firewall_id']}")
    state_path.unlink()


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(description="Needletail orchestration Linode + WireGuard hub tool")
    p.add_argument("--state", default=str(DEFAULT_STATE_PATH), help="Orchestrator state JSON path")
    p.add_argument("--token-file", help="Path to Linode PAT file (mode 600)")
    sub = p.add_subparsers(dest="cmd", required=True)

    def add_common(sp: argparse.ArgumentParser) -> None:
        sp.add_argument("--domain", default=DEFAULT_DOMAIN, help="HTTPS domain for hosted Leptos UI")
        sp.add_argument("--cloud-api", default=DEFAULT_CLOUD_API, help="Upstream Wavey Cloud API URL")
        sp.add_argument("--collector-port", type=int, default=DEFAULT_COLLECTOR_PORT)
        sp.add_argument("--wg-subnet", default=wg_mgmt.WG_SUBNET_DEFAULT)
        sp.add_argument("--wg-hub-ip", default=wg_mgmt.WG_HUB_IP_DEFAULT)
        sp.add_argument("--wg-port", type=int, default=wg_mgmt.WG_LISTEN_PORT_DEFAULT)
        sp.add_argument("--operator-cidr", help="Operator CIDR allowed on SSH (default: auto /32)")
        sp.add_argument("--no-public-https", action="store_true", help="Do not open 80/443 publicly")

    r = sub.add_parser("render", help="Render firewall, Caddyfile, and bootstrap.sh locally (dry-run)")
    add_common(r)
    r.add_argument("--out-dir", required=True, help="Directory to write rendered configs")
    r.set_defaults(func=cmd_render)

    u = sub.add_parser("up", help="Provision the orchestration Linode and Cloud Firewall")
    add_common(u)
    u.add_argument("--region", default=DEFAULT_REGION)
    u.add_argument("--plan", default=DEFAULT_PLAN, help="Linode plan (default g6-standard-1, $12/mo)")
    u.add_argument("--image", default=DEFAULT_IMAGE)
    u.add_argument("--label", help="Linode label")
    u.add_argument("--ssh-pubkey", help="SSH public key path")
    u.set_defaults(func=cmd_up)

    b = sub.add_parser("bootstrap", help="Install WireGuard, Caddy, Node 22, and upload Leptos UI")
    add_common(b)
    b.add_argument("--ui-dist", help="Path to built mission-control/dist directory to upload")
    b.set_defaults(func=cmd_bootstrap)

    s = sub.add_parser("status", help="Show recorded orchestrator state")
    s.set_defaults(func=cmd_status)

    d = sub.add_parser("down", help="Delete the orchestration Linode and its firewall")
    d.set_defaults(func=cmd_down)
    return p


def main(argv: list[str] | None = None) -> None:
    parser = build_parser()
    args = parser.parse_args(argv)
    args.func(args)


if __name__ == "__main__":
    main()
