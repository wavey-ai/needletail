<p align="center">
  <img src="image.png" alt="Needletail logo" width="260">
</p>

# Needletail

Needletail is a real-time distribution mesh for live video and professional audio.
It moves each stream from contribution to global playback with fast recovery, predictable fanout, and stable edge delivery.

Needletail's first-party production service and browser application code is written in Rust.
The repository retains [legacy Python qualification and benchmark tooling](scripts/README.md)
for reproducing published measurements and running existing fixtures.

Needletail packages source-dependent media work once.
It then sends canonical media objects through an adaptive dual-parent DAG and regional cache tiers.
Needletail provides fast, standards-compliant LL-HLS for supported native media.
These streams work in supported native HLS players without HLS.js.

## Measured transport and codec latency

RIST and SRT are ARQ-first transports: under 1–5% packet loss they require fixed **4×–6× RTT** playout buffers (~300 ms transatlantic, **1.0–1.5 s** London → Sydney). Needletail uses **SRT/RIST only at the local ingest edge** and runs **RaptorQ FEC + whole-part ARQ fallback** across the mesh: random loss repairs in-flight in **12–25 ms** at any RTT, while bursts and outages fall back to ARQ with **0% frames lost** at **9.5% wire overhead** (vs 8.7% RIST / 38.9% SRT-FEC).

<p align="center">
  <a href="docs/performance/codec-and-transport-latencies.md">
    <img src="docs/performance/charts/transport-added-latency-1pct.svg" alt="4K Video Transport Added Latency (p99) at 1% Packet Loss" width="880">
  </a>
</p>

<p align="center">
  <a href="docs/performance/codec-and-transport-latencies.md">
    <img src="docs/performance/charts/unreliable-network-loss-recovery.svg" alt="Simulated Unreliable Network Loss and Recovery: RaptorQ + ARQ vs RIST and SRT" width="880">
  </a>
</p>

<p align="center">
  <a href="docs/performance/codec-and-transport-latencies.md">
    <img src="docs/performance/charts/codec-audio-end-to-end-latency.svg" alt="Needletail Audio Codec and Delivery Lane Latency (p50 / p99)" width="880">
  </a>
</p>

Full measured Needletail codec, transport, and unreliable-network tables: [docs/performance/codec-and-transport-latencies.md](docs/performance/codec-and-transport-latencies.md) ([PDF version](docs/performance/codec-and-transport-latencies.pdf)).

## Comparison against Cloudflare Realtime and LiveKit

In simultaneous four-continent dedicated-CPU tests (London, New York, Tokyo, Sydney), Needletail won **58 of 64 audio rows vs LiveKit Self-Hosted** and **63 of 64 vs LiveKit Cloud** (**51/51 clean**), maintained **0.00% missing audio** through 1–5% and burst loss, joined **7×–23× faster**, and carried **245 Mbit/s 4K60 whole across all four continents**.

<p align="center">
  <a href="docs/performance/codec-and-transport-latencies.md#4-head-to-head-comparison-needletail-vs-cloudflare-realtime--livekit">
    <img src="docs/performance/charts/needletail-vs-cloudflare-livekit.svg" alt="Head-to-Head Comparison: Needletail vs Cloudflare Realtime and LiveKit" width="880">
  </a>
</p>

Full comparison scoreboards and methodology: [Section 4 of the latency reference](docs/performance/codec-and-transport-latencies.md#4-head-to-head-comparison-needletail-vs-cloudflare-realtime--livekit) ([Page 4 of the PDF](docs/performance/codec-and-transport-latencies.pdf)), [audio comparison record](docs/real-world-tests/2026-11-21-audio-against-cloudflare-and-livekit.md), and [4K comparison record](docs/real-world-tests/2026-11-22-4k-against-cloudflare-and-livekit.md).

## Scale any streaming data on one horizontal mesh

Needletail separates format-specific packaging from distribution.
Its edges cache and deliver byte-exact payloads from any streaming source.
Clients receive packaged media or producer-native streaming data through the same path.
Regional distributors and edges scale horizontally on CDN-like infrastructure.
The object model can extend this distribution architecture to other continuous data streams.

Each playback edge keeps the newest parts in an adjustable back cache.
A tail request reads cached parts immediately and waits only for the next available part.
Operators tune back-cache depth and choose blocking response duration separately.

Parts are the smallest frame by default.
An Opus part is one 2.5 ms frame of 120 samples.
A lossless PCM part is one 1 ms epoch of 48 samples, and 0.5 ms and 0.25 ms parts also work.
A FLAC part is at least 32 samples.
A video part is one frame.
Segments last 1 s whatever the part size.
The playlist window holds at least 12 s of the smallest part; a stream of larger parts keeps more, up to 40 s.
Larger parts are a setting, never the default.

When an edge reaches capacity, active sessions remain stable.
New sessions move to healthy same-region edges, and recovered capacity returns automatically.

## What Needletail can do

| Capability | Needletail behavior |
| --- | --- |
| Contribution | Accept RIST and RTMP sources near the publisher, with optional SRT ingest |
| Recovery | Restore packet order and recover missing data before publication |
| Media handling | Keep producer bytes intact or create CMAF-compatible fragmented MP4 |
| Distribution | Send immutable media objects through an adaptive dual-parent DAG |
| Regional delivery | Feed independent playback edges through bounded distributor tiers |
| Resilience | Use RaptorQ repair, reliable object fetch, and warm parent routes |
| Streaming delivery | Serve standards-based LL-HLS to native HLS players and HLS.js |
| Capacity protection | Keep admitted sessions and send new sessions to healthy edges |
| Operations | Show topology, routes, streams, capacity, alerts, and performance |

## Why Needletail is different

- Source recovery and packaging occur once for each stream.
- Opaque media objects carry packaged media, producer-native formats, and other streaming payloads.
- Warm secondary parents provide fast repair and route takeover.
- Horizontal distributor and edge tiers keep source fanout constant as demand grows.
- Standard HLS variants move new sessions between healthy playback edges.
- Session-aware admission keeps active playback stable during an edge-capacity alarm.

## Measured global multitrack performance

The July 28, 2026, test used ten Needletail nodes across GCP and Azure.
It sent eight independent stereo tracks from London for 600 seconds.
Each lossless FLAC stream also included an Opus companion stream.
Five playback edges measured UDP with FEC and FLAC LL-HLS from the same source clock.

The source emitted 960,000 encoded track packets with zero send errors.
It also reported zero dropped frames.
Source process capacity P99 was 4.44 percent of the 16-vCPU host.
The contributor completed all 1,920,000 expected audio groups and recovered seven lost source fragments.

The UDP lane delivered 4,799,996 of 4,800,000 measured edge-track epochs.
Four tracks missed one shared 5 ms epoch at the Tokyo edge.
The measured UDP loss was 0.000083 percent.
All other UDP edge-track lanes were complete.

For the UDP lane alone, this is acceptable loss.
UDP with FEC trades absolute delivery for bounded latency.
More mesh-to-edge recovery symbols could reduce the remaining loss probability.
No UDP or FEC setting can guarantee delivery.
An acknowledged FLAC repair path must fill an omission before final rendering.
Needletail does not claim lossless rendered output until that recovery gate passes.

| Edge | UDP P50 range | UDP P99 range | FLAC LL-HLS P50 range | FLAC LL-HLS P99 range |
| --- | ---: | ---: | ---: | ---: |
| Tokyo | 137.279-138.600 ms | 184.654-186.796 ms | 142.381-172.071 ms | 183.740-219.819 ms |
| Azure Australia | 185.383-186.604 ms | 230.584-232.631 ms | 190.776-219.769 ms | 231.140-274.841 ms |
| Sydney | 197.246-198.567 ms | 244.837-247.089 ms | 202.772-232.262 ms | 244.337-281.712 ms |
| Azure Japan | 235.797-237.062 ms | 281.725-283.864 ms | 241.948-270.930 ms | 283.231-319.623 ms |
| London | 246.005-247.352 ms | 293.785-295.921 ms | 251.308-280.948 ms | 293.052-326.113 ms |

![UDP and FLAC LL-HLS latency over time](docs/performance/charts/2026-07-28-global-flac-latency.svg)

The chart uses ten-second medians.
Each input point is a one-second P99 value for one track.
The LL-HLS values measure delivery after the final sample in each part.
They exclude the 250 ms part duration for a fair mesh delivery comparison.
Playback latency also includes media accumulation and the player buffer.
The UDP result includes the one unrecovered Tokyo epoch at source second 385.

![Global GCP and Azure qualification mesh](docs/performance/charts/2026-07-28-global-mesh.svg)

The strict combined result is `FAIL`.
The UDP gate required zero loss.
The FLAC LL-HLS probes missed 14 final-window parts across nine of 40 lanes.
They also recorded 87 deadline misses during the first three seconds.
Complete LL-HLS lanes contained two source-start discontinuity markers.

The run found no sustained overload, queue drop, kernel socket drop, or corrupt Opus packet.
It supports claims about demonstrated topology, latency, recovery, and source capacity.
It does not support a production SLA or a zero-loss rendered-audio claim.

Read the [detailed test record](docs/real-world-tests/2026-07-28-global-multitrack-audio.md).
Use the [machine-readable evidence](docs/real-world-tests/evidence/20260728T113000Z-linode16-8track-recovery20-combined.json) for exact totals and limits.

## End-to-end architecture

```mermaid
flowchart LR
    P["Publisher<br/>RIST or RTMP; optional SRT"]
    C["Contributor<br/>Recovery and packaging"]
    O["Canonical<br/>media objects"]
    I["Mesh ingress"]
    R["Dual-parent<br/>relay DAG"]
    D["Regional<br/>distributors"]
    E["Playback edge<br/>adjustable back cache"]
    V["Streaming clients<br/>LL-HLS, HTTP/3, or tails"]

    P --> C
    C --> O
    O --> I
    I --> R
    R --> D
    D --> E
    E --> V
```

The contributor validates input, restores packet order, recovers loss, and packages supported media.
It publishes each ordered output once to the nearest mesh ingress.

The relay DAG carries each media object across regions.
Regional distributors retain a live window and feed independent playback edges.

Each edge verifies, caches, and serves the same canonical media objects.
This architecture separates viewer demand from the contributor.

## Contribution and media objects

```mermaid
flowchart TD
    IN["Contribution input"]
    CHECK["Validate and identify media"]
    RECOVER["Reorder and recover loss"]
    PRESERVE["Preserve producer bytes"]
    PACKAGE["Create CMAF-compatible fMP4"]
    OBJECT["Create canonical media object"]
    PUBLISH["Publish once to mesh ingress"]

    IN --> CHECK
    CHECK --> RECOVER
    RECOVER --> PRESERVE
    RECOVER --> PACKAGE
    PRESERVE --> OBJECT
    PACKAGE --> OBJECT
    OBJECT --> PUBLISH
```

`av-contrib` accepts compatible RIST and RTMP sources. SRT ingest is an
explicit build-and-runtime option; the deployed default is RIST without SRT.
The local supervisor follows the same default. To build and enable its SRT
listener explicitly, run:

```sh
make local STACK_ARGS='--srt-bind 127.0.0.1:27001'
```

The contributor can package supported H.264 and AAC input as CMAF-compatible fragmented MP4.
It can also preserve selected professional-audio formats in their original encoded form.

Canonical identity lets every relay and edge verify the same media unit.
The identity supports exact cache reads, repair, late join, and retained-window playback.

## Adaptive distribution mesh

```mermaid
flowchart TB
    I["Mesh ingress"]
    B1["Backbone relay A"]
    B2["Backbone relay B"]

    subgraph RA["Region A"]
        DA1["Distributor A1"]
        DA2["Distributor A2"]
        EA1["Edge A1"]
        EA2["Edge A2"]
    end

    subgraph RB["Region B"]
        DB1["Distributor B1"]
        DB2["Distributor B2"]
        EB1["Edge B1"]
        EB2["Edge B2"]
    end

    I --> B1
    I --> B2

    B1 --> DA1
    B2 -.-> DA1
    B2 --> DA2
    B1 -.-> DA2
    B1 --> DB1
    B2 -.-> DB1
    B2 --> DB2
    B1 -.-> DB2

    DA1 --> EA1
    DA1 --> EA2
    DA2 -.-> EA1
    DA2 -.-> EA2

    DB1 --> EB1
    DB1 --> EB2
    DB2 -.-> EB1
    DB2 -.-> EB2
```

Solid lines show primary object flow.
Dotted lines show warm secondary routes for repair and failover.

The controller places each node in an acyclic parent-to-child order.
Each stream uses one primary parent and can use one warm secondary parent.

The controller separates providers, zones, networks, and physical failure domains when possible.
It selects routes from measured latency, jitter, loss, queue state, and deadline behavior.

The secondary parent keeps subscriptions and object state warm.
It can supply repair symbols, fetch an immutable object, or take over the primary route.

Make-before-break changes warm a new parent before the route moves.
Regional distributors bound fanout and retain the live window.
Playback edges remain independent leaves at the end of the distribution mesh.

## Edge capacity failover and failback

```mermaid
stateDiagram-v2
    state "Accept new sessions" as Accepting
    state "Confirm sustained load" as Observing
    state "Protect edge capacity" as Protecting
    state "Use another healthy edge" as Alternate

    [*] --> Accepting
    Accepting --> Observing: Egress reaches admission boundary
    Observing --> Accepting: Egress falls
    Observing --> Protecting: Load remains high
    Protecting --> Protecting: Existing CMCD session continues
    Protecting --> Alternate: New session receives HTTP 429
    Protecting --> Accepting: Egress falls below recovery boundary
    Alternate --> Alternate: Session continues on selected edge
```

Each edge measures response bytes in a bounded rolling window.
Separate admission and recovery boundaries provide stable capacity control.
Sustained high egress closes new-session admission until capacity recovers.

An admitted CMCD session continues on the busy edge.
A new or anonymous session receives HTTP `429` while the alarm is active.

The response provides a retry time and healthy alternate-edge URLs.
Managed clients can use this advice immediately.

Needletail selects healthy playback edges from the same regional DAG.
Each selected edge accepts traffic, has current telemetry, and provides a playback URL.
It orders valid edges by utilization, active readers, and node identity.

After recovery, Needletail restores the edge to new-session admission and future Multivariant Playlists.
Active sessions keep their stable routes on the selected healthy edges.
This restoration is capacity failback.

## Standards-based HLS failover

```mermaid
sequenceDiagram
    participant Player
    participant EdgeA as Edge A
    participant EdgeB as Edge B

    Player->>EdgeA: Request Multivariant Playlist
    EdgeA-->>Player: Equal variants for Edge A and Edge B
    Player->>EdgeA: Start session with CMCD sid
    Note over EdgeA: Capacity alarm starts
    Player->>EdgeA: Continue admitted session
    EdgeA-->>Player: HTTP 200
    Player->>EdgeA: Start new session
    EdgeA-->>Player: HTTP 429 and alternate URLs
    Player->>EdgeB: Request alternate media route
    EdgeB-->>Player: HTTP 200
    Note over EdgeA: Capacity falls below recovery boundary
    EdgeA-->>Player: Edge A becomes eligible again
```

The player opens `/live/<stream-id>/master.m3u8`.
The playlist contains duplicate equal-bandwidth variants for healthy same-region edges.

A healthy playlist can contain these routes:

```text
#EXTM3U
#EXT-X-VERSION:9
#EXT-X-STREAM-INF:BANDWIDTH=4000000
stream.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=4000000
https://edge-b.example/live/904/stream.m3u8
```

During a capacity alarm, each Multivariant Playlist lists healthy remote edges as equivalent variants.

These equal variants place failover inside the standard HLS playlist.
Native HLS players select the listed routes directly.
Managed clients can also use the alternate-edge response advice.

Needletail uses HLS.js for browsers that use a JavaScript HLS stack.
Each player also needs support for the encoded media format.

The design follows these specifications:

- [HLS Authoring Specification for Apple Devices](https://developer.apple.com/documentation/http-live-streaming/hls-authoring-specification-for-apple-devices/)
- [CTA-5004 Common Media Client Data](https://cta-wave.github.io/Resources/common-media-client-data--cta-5004-a.html)

## Playback paths

```mermaid
flowchart LR
    EDGE["Playback edge<br/>adjustable back cache"]
    MASTER["HLS Multivariant Playlist"]
    MEDIA["LL-HLS media playlist and parts"]
    NATIVE["Native HLS player"]
    HLSJS["HLS.js player"]
    H3["Persistent HTTP/3 response"]
    AUDIO["Professional-audio client"]
    INTERACTIVE["Interactive delivery path"]
    CLIENT["Interactive client"]

    EDGE --> MASTER
    MASTER --> MEDIA
    MEDIA --> NATIVE
    MEDIA --> HLSJS
    EDGE --> H3
    H3 --> AUDIO
    EDGE --> INTERACTIVE
    INTERACTIVE --> CLIENT
```

The Needletail Player selects native HLS or HLS.js for each supported browser.
Both modes use the same standards-based LL-HLS playlists and short media parts.
Default parts are far shorter than a round trip, so a reader keeps a time-based window of parts in flight.
A standard player that fetches one part at a time needs a larger part setting.

A tail request reads recent parts from the back cache and blocks for the next part.
Operators can expand the back cache for late join, rewind, and recovery.

The player shows live delay, buffer state, playback progress, and the retained live window.
Viewers can rewind within that window and return to the live edge.

Persistent HTTP/3 responses support low-overhead professional-audio and opaque-media delivery.
Interactive paths use direct or short relay routes when measured performance permits.

## Control and operations

```mermaid
flowchart LR
    AGENTS["Node agents"]
    TELEMETRY["Topology and service telemetry"]
    CONTROLLER["Needletail controller"]
    DESIRED["Desired topology and lifecycle actions"]
    METRICS["Metrics and activity"]
    OPS["Needletail Operations"]

    AGENTS --> TELEMETRY
    TELEMETRY --> CONTROLLER
    CONTROLLER --> DESIRED
    DESIRED --> AGENTS
    TELEMETRY --> METRICS
    METRICS --> OPS
```

The controller owns topology, route generations, regional placement, and edge lifecycle.
Node agents apply desired state and report fresh service data.

Needletail Operations presents streams, nodes, routes, capacity, performance, alerts, and recent activity.
Operators can inspect the same state that controls route and admission decisions.

### Needletail Operations live UI

These December 8, 2026 captures show a live qualification run on 22 dedicated-CPU
Linode nodes in seven regions (`us-east`, `us-ord`, `gb-lon`, `ap-northeast`,
`ap-south`, `ap-southeast`, `ap-west`). Broadcast sources in London and Chicago
supplied **18 simultaneous streams** to the mesh contributor in Newark. The
streams included two 3840×2160 H.264/AAC feeds and 16 tracks of 48 kHz Opus.

The captures show the dashboard at specific moments during the run. The
WireGuard management-plane collector reports fleet telemetry, and the
collector quorum is marked `unreported` in the dashboard.

#### Overview and global network map

![Needletail Operations overview and global network map](docs/release/screenshots/2026-12-08/operations/operations-overview.png)

Overview maps all **22 nodes** and **38 primary and warm-repair links** across
North America, Europe, Asia, and Australia (`2 video · 38.3 Mbps`,
`Snapshot live · 1.5 s ago`). Clicking any regional cluster opens per-node
coordinates, active stream count, egress capacity, storage usage, and measured
connected-hop RTTs (here `chi-dist-a` in Chicago showing `0.3 ms` local and
`39.1 ms` / `64.5 ms` primary/repair hops to New York).

#### Cloud control and regional power

![Needletail Operations cloud overview and regional power](docs/release/screenshots/2026-12-08/operations/operations-deploy.png)

Cloud control shows the running `transatlantic` fleet at **$1.566 per hour**
with one agent online. The map offers filters for Newark, Chicago, and London.
Newark is marked as the mesh origin. The six other regions show sleep controls.

#### Streams

![Needletail Operations streams](docs/release/screenshots/2026-12-08/operations/operations-streams.png)

Streams shows **18 contributor streams**, **32 active delivery streams**, and
**0 known edge gaps** at capture time. The inventory shows UK 4K stream `3002`
at `7.46 Mbps`, US 4K stream `3004` at `8.99 Mbps`, and the audio series
`3005`–`3020`. The visible audio rows last emitted 2–6 ms earlier, and the two
video rows last emitted 49–52 ms earlier. The contributor commit watermark is
unreported in this view.

#### Contributor ingest

![Needletail Operations contributor ingest](docs/release/screenshots/2026-12-08/operations/operations-ingest.png)

Contributor ingest shows one active mesh contributor (`contrib-new` in Newark)
and `38.68 Mbit/s` of combined fMP4 output across 18 active streams. The
listener and session tables are awaiting direct `/api/status` telemetry.

#### RIST / SRT Observer (live multiview)

![Needletail Operations RIST/SRT Observer live dual-4K multiview](docs/release/screenshots/2026-12-08/operations/operations-observer.png)

Observer decodes both 3840×2160 broadcasts (`3002` UK and `3004` US) in the
browser from the London edge at 22 ms RTT. The capture shows **0 dropped
frames** and HLS.js latency readings of **1,258 ms** and **1,412 ms**.

#### Routes and Relay RaptorQ counters

![Needletail Operations routes and RaptorQ counters](docs/release/screenshots/2026-12-08/operations/operations-routes.png)

Routes shows controller assignments as pending in this capture. Node-level
relay sessions and RaptorQ counters remain visible. The Chicago distributor
`chi-dist-a` shows established sessions with 12.3 million source symbols and
about 522,000 repair symbols received.

#### Performance and measured underlay

![Needletail Operations performance](docs/release/screenshots/2026-12-08/operations/operations-performance.png)

Performance graphs five-second monotonic deltas — **`39.87 Mbit/s`**
contribution input, **`322.21 Mbit/s`** mesh relay output (`730.89 Mbit/s`
peak), and **`29,531` decoded objects/s** (`61,715/s` peak) — above the live
inter-region measured underlay table covering **40 links across 7 regions**
(`61.3 ms` global RTT P50 / `248.0 ms` max, `0.56 ms` P50 jitter, and
`711.00 Mbps` measured link throughput).

#### Alerts and activity

![Needletail Operations alerts and activity](docs/release/screenshots/2026-12-08/operations/operations-activity.png)

Alerts and activity separates active operator alerts from the correlated
delivery event timeline, surfacing real anomalies (such as elevated processing
P95 on `tok-dist-b` or transient telemetry peer reconnects) alongside occurrence
counts and ages.

#### Live Disco directory and 4K playback

![Wavey Disco live directory](docs/release/screenshots/2026-12-08/player/disco-live.png)

![Wavey Theatre live 4K player](docs/release/screenshots/2026-12-08/player/live-4k.png)

Disco lists 2 video and 16 audio streams and displays the London edge RTT at
40 ms. The Wavey Theatre capture shows the UK broadcast of *Never* playing
live in 4K in `Custom` WebCodecs mode. The player reports **386 ms live
latency** and a **30 s** retained window.

The `needletail` Rust binary supervises local development and qualification only.
Production deployments use a durable controller, host node agents, and supervised native services.

## Learn more

- [Regional edge-cache fabric](docs/edge-cache-fabric.md)
- [Relay fabric](docs/relay-fabric.md)
- [Contributor origin boundary](docs/contributor-origin-boundary.md)
- [Audio delivery lanes](docs/audio-delivery-lanes.md)
- [Operations telemetry](docs/operations-telemetry-transport.md)
- [Global multitrack test record](docs/real-world-tests/2026-07-28-global-multitrack-audio.md)
- [Direct 4K transport benchmark for RIST, SRT, and RaptorQ](docs/real-world-tests/evidence/2026-11-24-transport-comparison/README.md)
- [Real-world evidence](docs/real-world-tests/README.md)

## License

Needletail is licensed under the [Business Source License 1.1](LICENSE) (free for non-production, evaluation, testing, benchmarking, and security auditing; production use requires a Wavey AI Commercial License or Needletail Cloud; converts to Apache-2.0 on 2030-12-07).

## Technical terms

A canonical media object is a bounded, immutable media unit.
It contains stream identity, timing, dependencies, deadlines, and integrity data.

A directed acyclic graph (DAG) sets a one-way parent-to-child order for all forwarding routes.
Needletail creates a DAG for each stream and destination cohort.

A distributor is a regional cache service that feeds playback edges.
An edge is a leaf cache that serves viewers.

Fanout is the number of child nodes that receive data from one parent.

Low-Latency HTTP Live Streaming (LL-HLS) uses short media parts and blocking playlist reloads.
A Multivariant Playlist lists equivalent playback routes for one stream.

Common Media Client Data (CMCD) identifies a playback session with its `sid` field.
Needletail uses this identifier for session-aware edge admission.

A streaming tail is the newest available portion of a live stream.
A back cache is an adjustable store of recent parts behind the live edge.

RaptorQ is a forward error correction method.
Needletail uses RaptorQ symbols to recover media before its delivery deadline.
