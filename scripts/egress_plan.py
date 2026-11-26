"""The heavy egress each mesh node is planned to send (tools6, item 1).

cmpd8 (25 Nov, four regions at 240 Mbit/s): the London first-hop forwarder
lon-dist-b (g6-dedicated-2) sent about 1.15 Gbit/s to its children (880
long-haul, 270 to its edges) and its send path stalled for seconds
(fast-plane WouldBlock); edges with two 4K viewers stalled at 470-560
Mbit/s. So a topology is planned by the heaviest stream it carries: each
node's planned heavy egress is

    rate x (children fed in full + repair share x children fed repair only
            + expected heavy viewers or readers, on an edge)

and it must stay within its region's public-egress limit
(`max_public_egress_mbit`: 500 Mbit/s for a London node, gb-lon, of any
plan size, 750 elsewhere). cmpd9 (26 Nov, .resilient/reports/
cmpd9-analysis.md, section 1 "Planning figure"): London's public NIC dips
4-9 s about once a minute whenever a node sends >= ~0.9 Gbit/s, below the
guest; London d4 forwarders were clean at 619-635 Mbit/s and blocked at
905-980, London d2 edges clean to 529 and blocked from 545, edges elsewhere
clean at 776-823; a bigger plan bought nothing on the network. The lead set
500 for London and 750 elsewhere until the London egress lab measures the
limit. A per-plan limit (`max_heavy_egress_mbit`, {plan: Mbit/s}) applies
on top only when a setting or the topology gives one (cmpd8's 600 for a
g6-dedicated-2, 1200 for -4, 2400 for -8 are no longer the defaults).

Who feeds whom follows the deploy tool exactly (linode-small-mesh-deploy.py
relay_tree and fast_plane_feed; test_egress_plan checks the two agree):

- merged (the default): the contributor feeds the first two distributors of
  its site (by name) on its two lanes, the source lane and the
  source-and-repair lane; every other distributor (autoscale slots aside)
  takes its sources from one of those two and repair from the other,
  alternating by rank within its site;
- legacy: the contributor feeds the *-primary and *-secondary backbones; each
  distributor takes its sources from the primary and repair from the
  secondary;
- the fast plane (edge_fast_plane): each edge of a site, by name, takes its
  video in full from one of the site's first two distributors and repair
  from the other, alternating; a distributor slot is a lease child of the
  first. Audio comes in full from both parents, but it is not heavy and is
  not counted here.

The audio lanes are not changed by any of this: it only measures.
"""

from __future__ import annotations

DEFAULT_STREAM_MBIT = 247.0
# The repair lane's share of the stream: cmpd8 lon-dist-b sent 880 Mbit/s
# long-haul to three source children (741 at 247) and three repair children
# (139: 0.19 each), and 270 to its two edges (one full, one repair: 0.09).
DEFAULT_REPAIR_SHARE = 0.2
# Heavy viewers or readers an edge is planned for (a UDP 4K viewer or an
# LL-HLS 4K reader each send the stream once).
DEFAULT_EDGE_VIEWERS = 2
# A heavy viewer's egress at the edge, as a multiple of the stream's media
# rate: the UDP fast lane's wire rate with its base repair and headers
# (teeperf2's check, 26 Nov: about 288 Mbit/s for a 247 Mbit/s viewer; the
# client's 30 % repair request never reached the wire). An edge plans the
# viewers its viewer-egress limit fits at this rate, at most
# plan_edge_viewers: a London edge (500) one viewer at 247, a far edge (750)
# two. Setting or topology key `plan_viewer_wire_factor`.
DEFAULT_VIEWER_WIRE_FACTOR = 288.0 / 247.0
# cmpd8's per-plan limits, now applied only when given explicitly
# (parse_limits(..., defaults=True) still returns them for old callers).
DEFAULT_LIMITS_MBIT = {
    "g6-dedicated-2": 600.0,
    "g6-dedicated-4": 1200.0,
    "g6-dedicated-8": 2400.0,
    "g6-dedicated-16": 4800.0,
    "g6-dedicated-32": 9600.0,
}
# Public egress a node may be planned to send, by Linode region ("*": every
# other region). cmpd9-analysis.md section 1: London's public NIC dips at
# >= ~0.9 Gbit/s whatever the plan size; clean figures 529-635 in London,
# 776-823 elsewhere. The lead's figures until the London egress lab: 500
# for gb-lon, 750 elsewhere. A setting or the topology overrides
# (`max_public_egress_mbit`: {region: Mbit/s} or "gb-lon=500,*=750").
DEFAULT_PUBLIC_EGRESS_MBIT = {"gb-lon": 500.0, "*": 750.0}
# Public egress of a node whose job is long haul (a forwarder or a relay:
# every role but an edge, whose public egress is its viewers', kept at
# DEFAULT_PUBLIC_EGRESS_MBIT and rendered as heavy_egress_max_mbps). The
# London egress labs of 26 Nov (.resilient/reports/egress-iso.md, runs
# egr11260339 and egr11260707): a London instance's public interface is
# throttled by its host for 5-15 s about once a minute whenever it sends
# about 0.87 Gbit/s or more, on g6-dedicated-2 and -4 alike, smoothed or
# not, and carries no more than ~1.25 Gbit/s; two full copies of 247
# (578-580 Mbit/s) were clean smoothed (once unsmoothed they stalled for
# 3 s), three (866) stalled with every setting. 550 plans two full copies
# and a repair lane (2.2 x 247 = 543) and no more. Elsewhere as for edges.
# Setting or topology key `max_long_haul_egress_mbit` ({region: Mbit/s}).
DEFAULT_LONG_HAUL_EGRESS_MBIT = {"gb-lon": 550.0, "*": 750.0}
# VLAN egress of any node (`max_vlan_egress_mbit`). Provisional: one clean
# test, egr11260339 G-F4-vlan4 (1.03 Gbit/s of 4K-shaped bursts over the
# VLAN alone, receivers p99 21 ms), and the VLAN held 245-345 Mbit/s with
# no backlog through every public stall of cmpd9 and egr11260339.
DEFAULT_VLAN_EGRESS_MBIT = 1000.0
MESH_ROLES = ("contributor", "backbone", "distributor", "edge")


def _number(value, name: str, minimum: float = 0.0) -> float:
    try:
        number = float(value)
    except (TypeError, ValueError):
        raise ValueError(f"{name} is not a number: {value!r}") from None
    if number < minimum:
        raise ValueError(f"{name} must be at least {minimum:g}: {value!r}")
    return number


def parse_limits(value, defaults: bool = True) -> dict[str, float]:
    """`max_heavy_egress_mbit`: a {plan: Mbit/s} map, or "plan=mbit,..."
    text; merged over the defaults (with `defaults`), else alone."""
    limits = dict(DEFAULT_LIMITS_MBIT) if defaults else {}
    if value in (None, "", {}):
        return limits
    if isinstance(value, str):
        pairs = {}
        for piece in value.split(","):
            if not piece.strip():
                continue
            if "=" not in piece:
                raise ValueError(f"max_heavy_egress_mbit: {piece!r} is not plan=mbit")
            plan, mbit = piece.split("=", 1)
            pairs[plan.strip()] = mbit
        value = pairs
    if not isinstance(value, dict):
        raise ValueError("max_heavy_egress_mbit is not a map of plan to Mbit/s")
    for plan, mbit in value.items():
        limits[str(plan)] = _number(mbit, f"max_heavy_egress_mbit[{plan}]", 1.0)
    return limits


def parse_regions(value, defaults: bool = True) -> dict[str, float]:
    """`max_public_egress_mbit`: a {region: Mbit/s} map ("*" for every
    other region), or "region=mbit,..." text; merged over the defaults
    (with `defaults`), else alone."""
    limits = dict(DEFAULT_PUBLIC_EGRESS_MBIT) if defaults else {}
    if value in (None, "", {}):
        return limits
    if isinstance(value, str):
        pairs = {}
        for piece in value.split(","):
            if not piece.strip():
                continue
            if "=" not in piece:
                raise ValueError(f"max_public_egress_mbit: {piece!r} is not region=mbit")
            region, mbit = piece.split("=", 1)
            pairs[region.strip()] = mbit
        value = pairs
    if not isinstance(value, dict):
        raise ValueError("max_public_egress_mbit is not a map of region to Mbit/s")
    for region, mbit in value.items():
        limits[str(region)] = _number(mbit, f"max_public_egress_mbit[{region}]", 1.0)
    return limits


def node_limit(node: dict, settings: dict) -> tuple[float | None, str]:
    """A node's public-egress limit and where it comes from: its region's
    limit (an edge's viewer egress: max_public_egress_mbit; any other
    role's long haul: max_long_haul_egress_mbit), lowered by a per-plan
    limit when one was given."""
    if node.get("role") == "edge":
        regions = settings.get("max_public_egress_mbit") or DEFAULT_PUBLIC_EGRESS_MBIT
        kind = "edge"
    else:
        regions = settings.get("max_long_haul_egress_mbit") or DEFAULT_LONG_HAUL_EGRESS_MBIT
        kind = "long haul"
    region = str(node.get("region") or "")
    limit = regions.get(region, regions.get("*"))
    reason = (f"{kind}, region {region or '?'}" if region in regions
              else f"{kind}, region *")
    plans = settings.get("max_heavy_egress_mbit") or {}
    by_plan = plans.get(str(node.get("type") or ""))
    if by_plan is not None and (limit is None or by_plan < limit):
        limit, reason = by_plan, f"plan {node.get('type')}"
    return limit, reason


def settings_from(topology: dict | None = None, settings: dict | None = None) -> dict:
    """The plan's settings: a deploy setting given (not None) first, then the
    topology file's key of the same name, then the default."""
    topology = topology or {}
    settings = settings or {}

    def pick(key, default):
        if settings.get(key) is not None:
            return settings[key]
        if topology.get(key) is not None:
            return topology[key]
        return default

    return {
        "plan_stream_mbit": _number(pick("plan_stream_mbit", DEFAULT_STREAM_MBIT),
                                    "plan_stream_mbit"),
        "plan_repair_share": _number(pick("plan_repair_share", DEFAULT_REPAIR_SHARE),
                                     "plan_repair_share"),
        "plan_edge_viewers": _number(pick("plan_edge_viewers", DEFAULT_EDGE_VIEWERS),
                                     "plan_edge_viewers"),
        "plan_viewer_wire_factor": _number(pick("plan_viewer_wire_factor",
                                                DEFAULT_VIEWER_WIRE_FACTOR),
                                           "plan_viewer_wire_factor", 1.0),
        # Per-plan limits only when given (cmpd9: the plan size bought
        # nothing on the network).
        "max_heavy_egress_mbit": {
            **parse_limits(topology.get("max_heavy_egress_mbit"), defaults=False),
            **parse_limits(settings.get("max_heavy_egress_mbit"), defaults=False)},
        "max_public_egress_mbit": {
            **parse_regions(topology.get("max_public_egress_mbit")),
            **parse_regions(settings.get("max_public_egress_mbit"), defaults=False)},
        "max_long_haul_egress_mbit": {
            **DEFAULT_LONG_HAUL_EGRESS_MBIT,
            **parse_regions(topology.get("max_long_haul_egress_mbit"), defaults=False),
            **parse_regions(settings.get("max_long_haul_egress_mbit"), defaults=False)},
        "max_vlan_egress_mbit": _number(pick("max_vlan_egress_mbit", DEFAULT_VLAN_EGRESS_MBIT),
                                        "max_vlan_egress_mbit", 1.0),
    }


def _by_role(nodes: list[dict], role: str) -> list[dict]:
    return sorted((node for node in nodes if node.get("role") == role),
                  key=lambda node: node["name"])


def feeds(nodes: list[dict], mode: str = "merged", fast_plane: bool = True,
          slots: set[str] | frozenset = frozenset()) -> dict[str, dict]:
    """{parent name: {"full": [child names], "repair": [child names]}} of the
    heavy stream, by the deploy tool's rules (module doc). `nodes`: every
    node of the lab's roster with name, role and site (an edge or a
    distributor needs `vlan_ipv4` to be on the fast plane), the standby
    edges and the autoscale slots (`slots`) included: as in the deploy, a
    slot keeps its place (and so every other edge's) whether it exists or
    not. The caller leaves out the children it does not count."""
    out: dict[str, dict] = {}

    def add(parent: dict | None, child: dict, kind: str) -> None:
        if parent is None:
            return
        entry = out.setdefault(parent["name"], {"full": [], "repair": []})
        entry[kind].append(child["name"])

    contributors = _by_role(nodes, "contributor")
    distributors = [node for node in _by_role(nodes, "distributor")
                    if node["name"] not in slots]
    by_name = {node["name"]: node for node in nodes}
    origins = [node for node in contributors if not node.get("standby")]
    if mode == "legacy":
        relays = _by_role(nodes, "backbone")
        primary = next((node for node in relays if node["name"].endswith("primary")), None)
        secondary = next((node for node in relays if node["name"].endswith("secondary")), None)
        first = [node for node in (primary, secondary) if node is not None]
        for node in distributors:
            add(primary, node, "full")
            add(secondary, node, "repair")
    elif origins:
        local = [node for node in distributors if node["site"] == origins[0]["site"]
                 and not node.get("long_haul") and not node.get("relay_parents")]
        first = local[:2]
        others = [node for node in distributors if node not in first]
        by_site: dict[str, int] = {}
        if len(first) == 2:
            for node in sorted(others, key=lambda item: (item["site"], item["name"])):
                rank = by_site.get(node["site"], 0)
                by_site[node["site"]] = rank + 1
                declared = node.get("relay_parents")
                if declared:
                    # A declared chain (a relay tier): its own two parents.
                    primary, secondary = (by_name.get(declared[0]), by_name.get(declared[1]))
                else:
                    primary, secondary = first if rank % 2 == 0 else first[::-1]
                add(primary, node, "full")
                add(secondary, node, "repair")
    else:
        first = []
    # The contributors' two lanes: sources to the first, sources and repair
    # to the second (the standby the same, from its own address).
    for contributor in contributors:
        for index, node in enumerate(first[:2]):
            add(contributor, node, "full")
            if index == 1:
                add(contributor, node, "repair")
    if fast_plane:
        edges = _by_role(nodes, "edge")
        for site in sorted({node["site"] for node in edges}):
            parents = [node for node in distributors
                       if node["site"] == site and node.get("vlan_ipv4")
                       and not node.get("long_haul")][:2]
            if not parents:
                continue
            children = [(edge, True) for edge in edges
                        if edge["site"] == site and edge.get("vlan_ipv4")]
            children += [(node, False) for node in _by_role(nodes, "distributor")
                         if node["site"] == site and node.get("vlan_ipv4")
                         and node["name"] in slots]
            for rank, (child, is_edge) in enumerate(children):
                turn = rank if is_edge else 0
                add(parents[turn % len(parents)], child, "full")
                if len(parents) > 1:
                    add(parents[(turn + 1) % len(parents)], child, "repair")
    return out


def plan(nodes: list[dict], settings: dict, mode: str = "merged", fast_plane: bool = True,
         slots: set[str] | frozenset = frozenset(), include_slots: bool = False) -> dict:
    """Each mesh node's planned heavy egress and its plan's limit:
    {"nodes": {name: {role, type, full, repair, viewers, units, mbit,
    limit, over}}, "over": [names over their limit], "settings": settings}.
    The autoscale slots are fed in the plan of their parents only with
    `include_slots` (`up` does not create them), and are judged then."""
    present = [node for node in nodes if include_slots or node["name"] not in slots]
    counted = {node["name"] for node in present}
    fed = {name: {kind: [child for child in children if child in counted]
                  for kind, children in entry.items()}
           for name, entry in feeds(nodes, mode, fast_plane, slots).items()}
    rate = settings["plan_stream_mbit"]
    share = settings["plan_repair_share"]
    by_name = {node["name"]: node for node in nodes}

    def private(node: dict, child: str) -> bool:
        # The deploy's link_addresses: a child of the same site, both on its
        # VLAN, is sent to over the VLAN, not the public NIC.
        other = by_name.get(child) or {}
        return (node.get("site") == other.get("site") and bool(node.get("vlan_ipv4"))
                and bool(other.get("vlan_ipv4")))

    out: dict[str, dict] = {}
    for node in sorted(present, key=lambda item: item["name"]):
        if node.get("role") not in MESH_ROLES:
            continue
        entry = fed.get(node["name"], {"full": [], "repair": []})
        limit, reason = node_limit(node, settings)
        factor = settings.get("plan_viewer_wire_factor", DEFAULT_VIEWER_WIRE_FACTOR)
        viewers = edge_viewers(node, settings, limit) if node["role"] == "edge" else 0
        # Viewers count at the lane's wire rate (factor x the media rate).
        units = len(entry["full"]) + share * len(entry["repair"]) + viewers * factor
        mbit = round(rate * units, 1)
        # The public share is judged (cmpd9: the public NIC dips; the VLAN
        # never blocked): children over the public network and an edge's
        # viewers, who are outside the lab's VLAN.
        public_units = (sum(1 for child in entry["full"] if not private(node, child))
                        + share * sum(1 for child in entry["repair"] if not private(node, child))
                        + viewers * factor)
        public = round(rate * public_units, 1)
        vlan = round(mbit - public, 1)
        vlan_limit = settings.get("max_vlan_egress_mbit", DEFAULT_VLAN_EGRESS_MBIT)
        over_by = ([f"public {public:.0f} > {limit:.0f}"]
                   if limit is not None and public > limit + 1e-9 else [])
        over_by += ([f"VLAN {vlan:.0f} > {vlan_limit:.0f}"]
                    if vlan_limit is not None and vlan > vlan_limit + 1e-9 else [])
        out[node["name"]] = {
            "role": node["role"], "type": node.get("type"), "site": node.get("site"),
            "region": node.get("region"),
            "full": entry["full"], "repair": entry["repair"], "viewers": viewers,
            "units": round(units, 3), "mbit": mbit, "public_mbit": public,
            "vlan_mbit": vlan, "limit": limit, "limit_by": reason,
            "vlan_limit": vlan_limit, "over_by": over_by, "over": bool(over_by)}
    return {"nodes": out, "over": [name for name, item in out.items() if item["over"]],
            "settings": {**settings, "mode": mode, "fast_plane": fast_plane,
                         "include_slots": include_slots}}


def edge_viewers(node: dict, settings: dict, limit: float | None) -> int:
    """The heavy viewers an edge is planned for: as many as its viewer
    egress limit fits at the lane's wire rate (plan_viewer_wire_factor x the
    stream), at most plan_edge_viewers, at least one (an edge that fits none
    is over its limit)."""
    most = int(settings["plan_edge_viewers"])
    if limit is None:
        return most
    each = settings["plan_stream_mbit"] * settings.get("plan_viewer_wire_factor",
                                                       DEFAULT_VIEWER_WIRE_FACTOR)
    fits = int((limit + 1e-9) // each) if each > 0 else most
    return max(1, min(most, fits))


def site_viewers(planned: dict) -> dict[str, int]:
    """Heavy viewers a site's edges are planned for, together."""
    out: dict[str, int] = {}
    for item in planned["nodes"].values():
        if item["role"] == "edge":
            out[item["site"]] = out.get(item["site"], 0) + int(item["viewers"])
    return out


def topology_nodes(topology: dict) -> tuple[list[dict], set[str]]:
    """A topology file's nodes (VLAN address without its prefix) and its
    autoscale slots (marked "slot", or named in `autoscale_slots`)."""
    named = set(topology.get("autoscale_slots") or [])
    nodes, slots = [], set()
    for node in topology.get("nodes") or []:
        item = {**node, "vlan_ipv4": (node.get("vlan_ipv4") or "").split("/")[0] or None}
        nodes.append(item)
        if node.get("slot") or node["name"] in named:
            slots.add(node["name"])
    return nodes, slots


def topology_plan(topology: dict, stream_mbit: float | None = None,
                  include_slots: bool = False) -> dict:
    """plan() of a topology file: its own settings (plan_stream_mbit and the
    others as top-level keys; `relay_topology`: "merged" or "legacy"),
    `stream_mbit` over its rate when given."""
    settings = settings_from(topology, {"plan_stream_mbit": stream_mbit})
    nodes, slots = topology_nodes(topology)
    mode = topology.get("relay_topology") or "merged"
    return plan(nodes, settings, mode=mode, fast_plane=topology.get("edge_fast_plane", True),
                slots=slots, include_slots=include_slots)


def lines(planned: dict, measured: dict | None = None) -> list[str]:
    """The plan as a table: one line a mesh node (its children in full and
    repair-only, its viewers, planned Mbit/s and limit; with `measured`,
    {name: (egress Mbit/s, ingress Mbit/s)}, what it sent beside it)."""
    settings = planned["settings"]
    out = [f"heavy egress plan at {settings['plan_stream_mbit']:g} Mbit/s "
           f"(repair share {settings['plan_repair_share']:g}, "
           f"{settings['plan_edge_viewers']:g} heavy viewer(s) an edge"
           + (", slots fed" if settings.get("include_slots") else "") + "):"]
    for name, item in planned["nodes"].items():
        limit = "-" if item["limit"] is None else f"{item['limit']:.0f}"
        line = (f"  {name:<18} {item['role']:<12} {item.get('type') or '-':<16} "
                f"full {len(item['full']):>2} repair {len(item['repair']):>2} "
                f"viewers {item['viewers']:g}  public {item.get('public_mbit', item['mbit']):>7.1f}"
                f" / {limit:>5}  VLAN {item.get('vlan_mbit', 0.0):>7.1f} / "
                f"{item.get('vlan_limit') or 0:>5.0f} Mbit/s")
        if measured is not None:
            sent = measured.get(name)
            line += ("  measured -" if not sent
                     else f"  measured out {sent[0]:.1f} in {sent[1]:.1f}")
        if item["over"]:
            line += "  <-- OVER"
        out.append(line)
    return out


def refusal(planned: dict, flag: str = "--allow-egress-over") -> str | None:
    """The refusal text when a node passes its limit, else None."""
    if not planned["over"]:
        return None
    items = planned["nodes"]
    return ("planned heavy egress over the node's limit on "
            + ", ".join(f"{name} ({items[name]['type']}, {items[name].get('limit_by')}: "
                        + "; ".join(items[name].get("over_by") or [
                            f"public {items[name].get('public_mbit', items[name]['mbit']):.0f} > "
                            f"{items[name]['limit']:.0f}"])
                        + f" Mbit/s; {len(items[name]['full'])} full, "
                        f"{len(items[name]['repair'])} repair, {items[name]['viewers']:g} viewers)"
                        for name in planned["over"])
            + f"; fewer children per forwarder (a larger plan does not raise a public-egress "
              f"limit: cmpd9), or {flag}")
