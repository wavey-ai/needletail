<p align="center">
  <img src="image.png" alt="Needletail logo" width="260">
</p>

# Needletail

Needletail is a real-time distribution mesh for live video, professional audio,
and continuous data. A contributor prepares each stream once. A dual-parent
relay network sends the same media objects to regional playback edges for
native LL-HLS, blocking live tails, and RaptorQ-protected UDP delivery.

Regional distributors and edge caches absorb viewer demand while the
contributor keeps a bounded fanout. The same delivery path can carry packaged
media or producer-native bytes.

[Benchmarks](#benchmarks) · [Architecture](#architecture) · [Operations](#needletail-operations-live-ui) · [Run locally](#run-locally) · [License](#license)

## Benchmarks

### December 8 global mesh benchmark

A 60-minute LL-HLS test tracked 28 streams across seven dedicated Linode
playback edges in Newark, Chicago, London, Tokyo, Singapore, Sydney, and Mumbai.
The 196 probe sessions observed **88,913,084 parts** and recorded **629 sequence
misses**, zero HTTP errors, and zero probe exceptions. Video probes sampled
payloads from the observed parts.

| Media | Stream and edge sessions | Parts observed | Missing parts | Stall flags |
| --- | ---: | ---: | ---: | ---: |
| Two direct 4K broadcasts | 14 | 1,384,394 | **0** | **0** |
| Ten Quadra video renditions | 70 | 6,921,570 | 605 | **0** |
| Sixteen 5 ms Opus tracks | 112 | 80,607,120 | 24 | 70 |

Direct 4K mesh p99 ranged from **5.85 to 123.83 ms** across the 14 sessions.
A separate HTTP load ramp peaked at **1,500 concurrent clients and
647.33 Mbit/s** across Chicago, London, and Tokyo. The top step lasted about
60 seconds, with per-edge request p99 between **0.84 and 1.98 s**. The ramp
recorded **604,169 successful requests** with zero request errors or exceptions.
Its playback canary recorded three missing parts and zero stall flags.
[December 8 results and measurement definitions](docs/real-world-tests/evidence/20261208-wvzk78z1k4.json)

### Head-to-head with WebRTC services

Needletail had the **lowest median 4K frame delivery latency** in every region
with a recorded WebRTC result in the matched 5.1 Mbit/s sweep. Each system used
the same 3840×2160 H.264 clip at 24 fps. Latency runs from scheduled frame time
to receipt of the last byte and includes each sender’s pacing.

| Delivery path | London | New York | Tokyo | Sydney |
| --- | ---: | ---: | ---: | ---: |
| **Needletail RaptorQ over UDP** | **6 ms** | **37 ms** | **112 ms** | **132 ms** |
| Needletail LL-HLS | 7 ms | 38 ms | 113 ms | 132 ms |
| LiveKit self-hosted, one SFU per region | 14 ms | 50 ms | 123 ms | 138 ms |
| LiveKit self-hosted, media from London | 20 ms | 51 ms | 129 ms | 145 ms |
| LiveKit Cloud | 34 ms | 76 ms | 151 ms | — |
| Cloudflare Realtime SFU | 29 ms | 64 ms | 141 ms | — |
| Cloudflare Stream (WHIP/WHEP) | 24 ms | 58 ms | 132 ms | — |

LiveKit Cloud reached **164 Mbit/s** across all four regions in the throughput
sweeps, the highest WebRTC result. In a separate November 29 retest, Needletail
carried about **245 Mbit/s of 4K video** in each region. The video probes
recorded zero missing parts or incomplete frames. The mesh logged one lost
transport object. [Matched 4K results](docs/real-world-tests/2026-11-22-4k-against-cloudflare-and-livekit.md#answer-for-waves-1-to-4) · [Needletail retest](docs/real-world-tests/2026-11-29-perf-ab-4-continents.md)

In the four-region 2.5 ms Opus comparison, Needletail had lower median
playout-on-arrival latency than Cloudflare Realtime, Cloudflare Stream, and
LiveKit Cloud in every region. In the separate Wave 12 audio tests it won
**46 of 51** unflagged rows against self-hosted LiveKit, with one tie and four
losses, and **51 of 51** against LiveKit Cloud.
[Matched Opus results](docs/real-world-tests/2026-11-21-audio-against-cloudflare-and-livekit.md) · [Wave 12 scorecards](docs/real-world-tests/2026-11-27-integration-6-main.md)

### December 16 `wavey-rt` backbone promotion

In dedicated bare-CPU Linode benchmarks across London, Newark (`69.7 ms` RTT),
Tokyo (`213.8 ms` RTT), and Sydney (`250.3 ms` RTT), the pure-Rust
[`wavey-rt`](https://github.com/wavey-ai/wavey-rt) transport outperformed
RaptorQ block FEC, C `libsrt 1.5.7`, and C `librist 0.2.20` across 4K video,
1 ms Opus Custom, 2.5 ms Opus, and 48 kHz 24-bit PCM:

- **2-hop intercontinental 152 Mbit/s 4K relay (`London → Newark → Tokyo`, `106.9 ms` fiber speed of light):** `wavey-rt` cut-through delivered **0 / 288 lost frames** across clean (`p50 112.7 ms`, `0.00%` overhead), 1% loss on both hops (`p50 114.0 ms`, `p99 253.2 ms` vs RaptorQ `2,174.8 ms` and `17 / 288` lost, **`9.3×` less relay CPU** and **`29.1×` less edge RX CPU**), and 2% GE burst-4 on both hops (`0 / 288` vs `37 / 288` lost).
- **Tight `1.5× RTT` 5% loss cliff (`152 Mbit/s` Atlantic @ `105 ms`):** `wavey-rt` lost **0 / 360 frames** (including with AES-128-GCM encryption) versus **267 / 360** for C `libsrt 1.5.7` and **360 / 360** collapse for C `librist 0.2.20`.
- **Global `1 ms Opus` & `24-bit PCM`:** `W=32` sliding-window RLNC cut repair overhead **`6.5×`** (`15.4%` vs `100%` RaptorQ), cut London–Tokyo GE burst-4 drops **`5.4×`** (`33` vs `179` of `12,000`), and cut combined CPU **`6.6×`**.

`wavey-rt` is integrated into `av-mesh` (`--mesh-transport wavey-rt`),
`av-contrib` (`wavey_rt_uplink`), and Needletail service plans
(`CarrierProfile::WaveyRt`). Live transatlantic 4K comparison:
[wavey.baby/rt-lab](https://wavey.baby/rt-lab/).

### RaptorQ under packet loss

The November 24 direct transport benchmark recorded 972 cases. In the
247.9 Mbit/s tests on real London–Newark and London–Sydney routes with 1%
injected random loss, RaptorQ, SRT, and RIST each delivered all 360 frames on
time. RaptorQ added **17.4–23.3 ms at p99**. The tested SRT and RIST
configurations added **293.5–300.8 ms** to Newark and **1,024.2–1,032.6 ms** to
Sydney. The case results also cover burst loss, reordering, and outages.
[Transport report and complete case table](docs/real-world-tests/evidence/2026-11-24-transport-comparison/README.md)

## Architecture

```mermaid
flowchart LR
    Source[Publishers] --> Origin[Contributor]
    Origin --> Primary[Primary relay]
    Origin --> Repair[Warm secondary relay]
    Primary --> Region[Regional distributors]
    Repair --> Region
    Region --> Edge[Playback edges]
    Edge --> Output[LL-HLS, live tails, and UDP clients]
```

**Ingest and packaging.** `av-contrib` accepts RIST and RTMP sources. SRT is
available with an explicit build and listener configuration. The contributor
validates and orders input, recovers loss, and packages supported H.264/AAC as
CMAF fragmented MP4 or preserves selected encoded formats. Canonical objects
carry the identity, timing, and integrity data the mesh uses to verify each
part. [Contributor boundary](docs/contributor-origin-boundary.md) · [Audio delivery lanes](docs/audio-delivery-lanes.md)

**Distribution.** The directed acyclic relay graph assigns primary and warm
secondary paths. Nodes can run either the [`wavey-rt`](https://github.com/wavey-ai/wavey-rt)
sliding-window RLNC + coded ARQ backbone (`CarrierProfile::WaveyRt`,
`--mesh-transport wavey-rt`) or RaptorQ per-object repair on the media path,
with reliable object fetch available for repair. Regional distributors feed
independent playback edges, which cache and verify the same objects.
[Relay fabric](docs/relay-fabric.md)

**Playback and capacity.** Native HLS players can use the multivariant playlist
at `/live/<stream-id>/master.m3u8`. The edge-hosted web player adds an HLS.js
fallback. A blocking tail serves recent parts from the retained cache and
waits for fresh parts, with HTTP/3 available where configured. When session
admission closes under sustained load,
admitted CMCD sessions keep their edge and new clients receive `429` responses
with retry and alternate-edge information. Multivariant playlists can also
advertise healthy same-region routes. [Edge-cache fabric](docs/edge-cache-fabric.md) · [Player](player/README.md)

## Needletail Operations live UI

The Operations dashboard shows stream activity, nodes, links, route assignment,
relay repair counters, and regional capacity. It reports the telemetry available
from each service and marks gaps in the data. [Operations dashboard](https://wavey.io/ops) · [Telemetry contract](docs/operations-telemetry-transport.md)

The December 8 captures show a live 22-node Linode mesh while 18 streams were
active in the dashboard. London and Chicago supplied the broadcasts to the
mesh contributor in Newark.

![Needletail Operations overview showing 22 nodes and 38 relay links](docs/release/screenshots/2026-12-08/operations/operations-overview.png)

![Needletail Operations Observer playing both 4K broadcasts](docs/release/screenshots/2026-12-08/operations/operations-observer.png)

The Observer capture shows both 4K streams decoding from the London edge with
zero reported dropped frames. HLS.js reported 1,258 ms and 1,412 ms of live
latency at capture time.

<details>
<summary>More live Operations and playback captures</summary>

#### Cloud control

![Cloud control with the regional map and sleep controls](docs/release/screenshots/2026-12-08/operations/operations-deploy.png)

#### Streams

![Stream and delivery inventory in Needletail Operations](docs/release/screenshots/2026-12-08/operations/operations-streams.png)

#### Contributor ingest

![Contributor ingest showing the active Newark contributor](docs/release/screenshots/2026-12-08/operations/operations-ingest.png)

#### Routes and repair

![Routes view with pending controller assignments and live RaptorQ counters](docs/release/screenshots/2026-12-08/operations/operations-routes.png)

#### Performance

![Operations throughput and latency telemetry across 40 links](docs/release/screenshots/2026-12-08/operations/operations-performance.png)

#### Alerts and activity

![Live telemetry reconnects and relay processing alerts](docs/release/screenshots/2026-12-08/operations/operations-activity.png)

#### Disco and Theatre

![Disco directory showing the live video and audio feeds](docs/release/screenshots/2026-12-08/player/disco-live.png)

![Wavey Theatre playing the UK broadcast in 4K](docs/release/screenshots/2026-12-08/player/live-4k.png)

The Theatre player reported 386 ms live latency and a 30-second retained
window at capture time.

</details>

## Run locally

The Rust supervisor builds and runs one contributor, two backbone relays, and
one playback edge for development and qualification. Use sibling checkouts
of `av-contrib` and `av-mesh`, a local TLS hostname and certificate, and the
browser asset toolchains documented for the two UIs.

```sh
make help
make local HOST=local.needletail.test
```

With that hostname resolved to the local machine and a trusted certificate
for it, the default player is `https://local.needletail.test:19444/1` and the
Operations page is at `/mesh`. [Player build](player/README.md) · [Operations build](mission-control/README.md)

The native deployment guide describes `systemd` supervision, Operations
discovery, and the durable controller design. The qualification tooling and
its run evidence remain available for reproducing the benchmarks.
[Native deployment](deploy/README.md) · [Legacy qualification tools](scripts/README.md) · [Test evidence](docs/real-world-tests/evidence/README.md) · [Codec and transport reference](docs/performance/codec-and-transport-latencies.md)

## License

Needletail is licensed under the [Business Source License 1.1](LICENSE) (free for non-production, evaluation, testing, benchmarking, and security auditing; production use requires a Wavey AI Commercial License or Needletail Cloud; converts to Apache-2.0 on 2030-12-07).
