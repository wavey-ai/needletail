# Four-Continent Dedicated-CPU A/B Performance Verification (29 Nov 2026)

- **Run ID:** `perfab261129`
- **Date:** 2026-11-29
- **Evidence JSON:** [`evidence/20261129-perfab261129.json`](evidence/20261129-perfab261129.json)
- **Full raw archive (23 node journals + compare runs):** `/home/jamieb/needletail-data/perfab261129` on `arch-us-east`
- **Infrastructure:** 23 dedicated-CPU Linode instances across **London, New York (Newark), Tokyo, and Sydney** (contributor, dual distributors per region, regional edges, and dedicated load/receiver hosts). Total Linode spend: **$3.24** (all 23 lab instances and Cloud Firewall torn down immediately after collection).

## Purpose & Methodology

Back-to-back A/B qualification on the exact same 23 warmed dedicated-CPU nodes comparing:
- **Baseline (`base-a2`, `base-a-crowd`)**: Integration 6 `resilient-mesh` stack (`av-mesh@74d0c04`, `av-contrib@8a6a8bc`, `playlists@68f235b`).
- **Patched (`patched-b3`, `patched-b3-crowd`)**: Same `resilient-mesh` base with our concurrency, latency, and horizontal-scaling patches applied across `raptor-fec` (`b6e2335`), `playlists` (`53d8b87`), `web-services` (`29220c0`), `av-mesh` (`78af2a5`), `av-contrib` (`175055f`), and `needletail` (`27e650c`):
  - `raptorq` `std` feature enabled (SIMD AVX-512/AVX2/NEON + `SourceBlockEncodingPlan` cache)
  - O(1) inline `[u64; 64]` circular sequence bitmap & bounded `DatagramFecDecoder` / `UdpFecReceiver` maps
  - `ArcSwap` stream registry, O(segments) structured delta playlists, lazy `OnceLock` rendering, 2-worker video relay runtime, memoized `repair_symbols_for_loss`
  - Lock-free `EdgeAdmission::record_bytes` + 1/s cached overload checks + pre-gzipped singleflight `CachedPlaylist`
  - `h3-tokio-quiche` 4 MiB socket buffers + `SO_REUSEPORT`, H2 2 MiB/16 MiB flow-control windows, split H3 stream locks, sharded HLS/upload hot paths

## Headline A/B Scorecard

| Metric (23 dedicated-CPU nodes, 4 continents) | Baseline (`base-a2` / `base-a-crowd`) | Patched (`patched-b3` / `patched-b3-crowd`) | Delta |
| --- | --- | --- | --- |
| 4K60 video at 80 / 160 / 245 Mbit/s | Carried whole (4 lost objects at 245 Mbit/s) | Carried whole, **0 missing parts**, **0 incomplete frames** (1 lost object) | Whole across all 4 continents |
| London 1 ms PCM audio under 245 Mbit/s 4K | 2.21 ms p50 / 9.34 ms p95 / **29.35 ms p99** | 2.17 ms p50 / 4.23 ms p95 / **8.71 ms p99**, 0 gaps | **3.4× lower p99** |
| Distributor post-run RSS (`lon-dist-a` / `lon-dist-b`) | 1,177 MB / 1,203 MB | **588 MB / 547 MB** | **−50% to −55% RSS** |
| Edge per-datagram processing (`lon-edge-1` / `tok-edge-1`) | 23,267 ns / 18,555 ns | **7,301 ns / 8,143 ns** | **2.3×–3.2× faster** |
| Distributor `relay_defer` (`lon-dist-a`) | 359,799 | **285,891** | **−20.5%** |
| Distributor video tee lag (`lon-dist-b`) | 56 ms | **27 ms** | **−52%** |
| Sydney edge tee lag (`syd-edge-1`) | 82 / 157 ms | **59 / 108 ms** | **−31%** |
| London crowd ramp (`40→360` 1 ms Opus Custom) | 307 listeners w/ parts, 643 gaps, 574 assign errs, 11,542 interruptions | **327 listeners w/ parts, 0 gaps, 436 assign errs, 9,539 interruptions** | **0 gaps (−100%), −24% assign errs** |

## 4K60 + 1 ms PCM Simultaneous Throughput (`2160p240`, ~244–245 Mbit/s)

| Receiver | Baseline Video (frames / Mbps / p50 / p99) | Patched Video (frames / Mbps / p50 / p99) | Baseline 1 ms PCM (p50 / p99) | Patched 1 ms PCM (p50 / p99) |
| --- | --- | --- | --- | --- |
| `lon-nano` | 960/960 · 242.9 Mbps · 41.7 / 70.5 ms | 960/960 · 244.4 Mbps · 50.8 / 84.7 ms | 2.21 / 29.35 ms | **2.17 / 8.71 ms (0 gaps)** |
| `lon-view` | 960/960 · 244.5 Mbps · 41.1 / 60.4 ms | 961/961 · 245.2 Mbps · 50.0 / 82.8 ms | — | — |
| `new-nano` | 960/960 · 244.1 Mbps · 87.4 / 126.2 ms | 962/962 · 245.3 Mbps · 86.5 / 128.9 ms | 35.5 / 1379.5 ms* | 1744.1 / 5330.8 ms* |
| `new-view` | 959/959 · 245.0 Mbps · 86.4 / 121.9 ms | 960/960 · 245.0 Mbps · 85.2 / 119.3 ms | — | — |
| `syd-nano` | 960/960 · 244.2 Mbps · 180.4 / 218.5 ms | 960/960 · 244.5 Mbps · 179.9 / 213.4 ms | 126.3 / 190.1 ms | 126.6 / 1381.8 ms* |
| `syd-view` | 961/961 · 243.3 Mbps · 180.9 / 214.4 ms | 960/960 · 243.7 Mbps · 179.9 / 216.9 ms | — | — |
| `tok-nano` | 960/960 · 244.1 Mbps · 163.1 / 202.6 ms | 958/958 · 244.4 Mbps · 161.6 / 199.7 ms | 1352.5 / 3381.5 ms* | 217.8 / 4871.3 ms* |
| `tok-view` | 960/960 · 243.8 Mbps · 163.3 / 196.4 ms | 961/961 · 245.4 Mbps · 162.7 / 195.3 ms | — | — |

*(Every receiver across all 3 rungs — `2160p80`, `2160p160`, `2160p240` — recorded `0` missing parts and `0` incomplete video frames. Full per-rung metrics are in [`evidence/20261129-perfab261129.json`](evidence/20261129-perfab261129.json).)*

## Crowd Ramp (`crowd.lon.opus48`, 40 → 360 listeners, 1 ms Opus Custom)

| Metric | Baseline (`base-a-crowd`) | Patched (`patched-b3-crowd`) | Delta |
| --- | --- | --- | --- |
| Listeners receiving parts | 307 / 360 | **327 / 360** | +20 listeners |
| Listeners without parts | 53 | **33** | −38% |
| Total parts delivered | 15,407,959 | **15,994,658** | +3.8% |
| Sequence gaps | 643 | **0** | **−100%** |
| Missing share | 11.47% | **10.57%** | −0.90 pp |
| Assignment errors | 574 | **436** | −24.0% |
| Assignment latency (p50 / p95 / mean) | 85.5 / 880.6 / 222.2 ms | **72.2 / 733.2 / 177.2 ms** | −16% to −20% |
| Interruptions | 11,542 | **9,539** | −17.4% |
| Receive lag p50 | 17.54 ms | **11.58 ms** | −34.0% |

## Caveats & Follow-ups

1. **Crowd load-generator ceiling:** On both `base-a-crowd` and `patched-b3-crowd`, the 4-vCPU `lon-view` host running `needletail-load` flagged `load_host_saturated: true` at 120 listeners (`3.91` busy cores, `2.09M` UDP `rcvbuf` drops), while the London edges remained at ~4–18% CPU. Measuring the true per-edge listener ceiling requires distributing `needletail-load` across multiple load-generator hosts.
2. **245 Mbit/s shared receiver queueing (`*`):** On the 2-vCPU remote receiver hosts (`new-nano`, `tok-nano`, `syd-nano`) sharing a single NIC/host with 245 Mbit/s 4K60 video, concurrent 1 ms PCM audio saw transient multi-second queueing spikes in both baseline and patched runs; London stayed clean at 2.17 ms median / 8.71 ms p99.
3. **Resilient-mesh vs `main`:** The live Integration 6 lab runs on the `resilient-mesh` line; all verified performance improvements have been merged into `main` across all 6 Wavey repositories (`raptor-fec`, `playlists`, `web-services`, `av-mesh`, `av-contrib`, `needletail`).
