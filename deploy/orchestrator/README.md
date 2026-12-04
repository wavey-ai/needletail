# Needletail Orchestration Linode

A single low-cost control Linode (`g6-standard-1`, `$12/mo` — zero media traffic)
that acts as:

1. **WireGuard management hub (`wg0`, `10.100.0.1/24`, UDP `51820`)** — gives
   private, encrypted SSH and admin/telemetry access to every mesh node across
   all North America & Europe regions (`10.100.0.10..250`), so `av-mesh`
   `--admin-bind` never needs to be exposed on public `eth0`.
2. **Firewall-trusted operator bastion** — `linode-small-mesh-lab.py` locks
   every mesh node's Cloud Firewall to `inbound_policy: DROP` and permits admin
   access only from this host's IP (`operator_ipv4/32`).
3. **Hosted Leptos Mission Control + `needletail-operations-collector` +
   `wavey-agent`** — Caddy terminates TLS for `ops.wavey.io` (or `app.wavey.io`),
   serves the static Leptos WASM bundle (`mission-control/dist/`), proxies
   `/api/mesh` to the local collector, and proxies `/v1/*` to `api.wavey.io`.

## Usage

Preview the plan and generated configs without creating any Linode:

```sh
python3 scripts/linode-orchestrator-bootstrap.py render \
  --domain ops.wavey.io \
  --region us-east \
  --out-dir target/orchestrator-preview
```

Provision the orchestration Linode (`$12/mo` `g6-standard-1` + locked Cloud Firewall):

```sh
python3 scripts/linode-orchestrator-bootstrap.py up \
  --region us-east \
  --plan g6-standard-1 \
  --domain ops.wavey.io
```

Bootstrap WireGuard, Caddy, `wavey-agent`, and the built Leptos `mission-control/dist/`
bundle onto the orchestration Linode:

```sh
make -C mission-control build
python3 scripts/linode-orchestrator-bootstrap.py bootstrap \
  --domain ops.wavey.io \
  --ui-dist mission-control/dist
```

Check status or tear down (strictly scoped to the `needletail-orchestrator` tag):

```sh
python3 scripts/linode-orchestrator-bootstrap.py status
python3 scripts/linode-orchestrator-bootstrap.py down
```
