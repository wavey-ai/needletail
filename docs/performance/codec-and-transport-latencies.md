# Codec and Transport Latencies

Consolidated reference of measured Needletail audio/video codec and transport latencies across local macOS (`arm64`) qualification runs, dedicated Linode four-continent benchmarks, and the standalone 972-run 4K transport harness. Also available as a [printable PDF](codec-and-transport-latencies.pdf).

> **Methodology note:** Sections 1–3 report Needletail's own codec, transport, and unreliable-network measurements only. Head-to-head benchmarks against **Cloudflare Realtime**, **Cloudflare Stream WHIP/WHEP**, **LiveKit Self-Hosted**, and **LiveKit Cloud** are isolated in [Section 4](#4-head-to-head-comparison-needletail-vs-cloudflare-realtime--livekit) at the end of this document.

---

## Visual Summary

### 1. 4K Video Transport Added Latency (p99) at 1% Packet Loss

RaptorQ's added latency stays flat at **17–24 ms p99** regardless of RTT because FEC repairs random loss without waiting for a round trip. ARQ-based transports (RIST and SRT) must buffer **4× RTT** at 1% loss (**6× RTT** at 5% loss), climbing from ~120 ms at 30 ms RTT to **>1,020 ms** on the London → Sydney path — and fixed-buffer receivers (`librist`, `libsrt`) pay that full buffer delay even on clean frames.

![4K Video Transport Added Latency at 1% Packet Loss](charts/transport-added-latency-1pct.svg)

### 2. Simulated Unreliable Network: Loss & Recovery (RaptorQ + ARQ vs RIST & SRT)

Pure RaptorQ FEC repairs 1% and 5% random loss in **12–25 ms** at **9.5% wire overhead** (nearly identical to RIST's 8.7% and 4× lighter than SRT-FEC's 38.9%), and is completely immune to 5 ms jitter/reordering — but fails closed on bursts or outages that exceed its repair budget. Pairing RaptorQ with Needletail's **whole-part ARQ fallback (`raptorq-arq`)** achieves **0.0% frame loss across every impairment** at RTT ≥ 30 ms: clean and random-loss frames stay at **12–25 ms**, while burst/outage frames recover in **`RTT + 15–60 ms`** (3–4× faster than RIST/SRT's 4× RTT fixed buffer).

![Simulated Unreliable Network Loss and Recovery](charts/unreliable-network-loss-recovery.svg)

| Impairment Scenario (`166 Mbps` 4K, RTT `30–250 ms`) | RaptorQ FEC Only | RaptorQ + ARQ (`resilient-mesh`) | RIST (`librist` / `rist-rs-tuned`) | SRT (`libsrt`) |
| --- | --- | --- | --- | --- |
| **1% & 5% random loss** | **0% lost** · `12–25 ms` p99 | **0% lost** · `12–25 ms` p99 *(ARQ idle)* | `0.3–4.7%` / `0–17.5%` lost *(needs 4×–6× RTT)* | `0–8.1%` lost *(needs 4×–6× RTT)* |
| **Bursts (GE ~2%, len 4)** | 3.1% lost *(fails closed)* | **0% lost** · `RTT + 15–20 ms` (`50–275 ms`) | `0.8%` / `3.6%` lost · `120–1,000 ms` buf | `0.8%` lost · `120–1,000 ms` buf |
| **20 ms periodic outages** | 1.9% lost *(hits keyframes)* | **0% lost** · `RTT + ~60 ms` (`~90–317 ms`) | `0%` / `5.0%` lost · `120–1,000 ms` buf | `0%` lost · `120–1,000 ms` buf |
| **50–200 ms single outage** *(100 ms RTT, 400 ms buf)* | 2–5 frames lost | **0 lost** · settles in `6–31 ms` | **0 lost** · `6–31 ms` (`librist`) / `172–197 ms` (`rist-rs`) | **0 lost** · settles in `6–31 ms` |
| **500 / 1,000 ms outage** *(beyond buffer)* | 12 / 24 frames lost | **1 / 1 lost** · settles in `163–289 ms` | `8 / 24` (`librist`) · `6 / 18` (`rist-rs`, `~600 ms` settle) | `0 / 2` lost *(releases up to 0.7 s late)* |
| **5 ms jitter / reordering** *(30 ms RTT)* | **0% lost** (`14–21 ms` p99) | **0% lost** *(order-independent)* | `1–6` frames lost *(false NACK holes)* | `0–1` frame lost *(0% w/ `LOSSMAXTTL=64`)* |
| **Wire overhead @ 1% loss** | **9.5%** | **9.5%** *(random)* | `8.7%` (`librist`) / `8.5%` (`rist-rs`) | `7.9%` (`38.9%` w/ `srt-fec`) |

### 3. Needletail Audio Codec & Delivery Lane Latency (p50 / p99)

With 1 ms PCM and 1 ms SoundKit Opus Custom over Needletail's RaptorQ UDP lane, regional mouth-to-ear latency reaches **1.4–2.4 ms p50 / 3.4–5.0 ms p99** with **0.00% missing units** through 5% random and burst loss, and **10–22 ms** join-to-first-audio across all four continents.

![Needletail Audio Codec and Delivery Lane Latency](charts/codec-audio-end-to-end-latency.svg)

---

## 1. Local macOS Workstation Baseline (`Apple M4`, `arm64`)

Live TCP/TLS baseline measured from a UK Apple M4 workstation to dedicated Akamai Cloud (`gb-lon`) nodes (2026-12-05):

| Target (`gb-lon`) | TCP Connect (RTT) | Est. One-Way Propagation | TLS Handshake | HTTP TTFB (`/api/status`) |
| --- | ---: | ---: | ---: | ---: |
| Dedicated Edge (`g6-dedicated-4`) | **16.0 ms** | ~8.0 ms | 178.2 ms | 196.9 ms |
| Quadra VPU Contributor (`g1-accelerated-netint-vpu-t1u1-s`) | **16.8 ms** | ~8.4 ms | 37.1 ms | 72.1 ms |

*(Add ~8 ms one-way propagation to regional `gb-lon` figures below when projecting end-to-end latency from a UK broadband workstation.)*

---

## 2. Needletail Codec Latencies (Framing, Processing & End-to-End Media Path)

| Codec / Format | Frame / Part Size | Codec Processing (Encode / Decode) | Local Loopback (macOS / Edge Cut-Through) | Dedicated Linode London (End-to-End p50 / p99) | Evidence |
| --- | ---: | --- | --- | ---: | --- |
| **PCM 48 kHz / 24-bit** | `1.0 ms` (48 samp) | 0 ms (uncompressed) | **0.49–0.65 ms** p50 / **1.1–1.5 ms** p99 *(cut-through)* | **1.4 / 3.4 ms** clean; **2.17 / 8.71 ms** beside 245 Mbps 4K60 (`4.1 ms` p99 @ 5% loss) | [`2026-11-29-perf-ab-4-continents.md`](../real-world-tests/2026-11-29-perf-ab-4-continents.md), [`2026-11-21-client-udp.md`](../real-world-tests/2026-11-21-client-udp.md) |
| **PCM 48 kHz / 24-bit** | `5.0 ms` (240 samp) | 0 ms | **4.73–4.76 ms** p50 / **6.82 ms** p99 *(16-ch LL-HLS H3)* | **2.22 / 52 ms** cut-through; **2.94 / 64 ms** cache path | [`local-20260717T162832Z-multichannel-llhls-sizing.json`](../real-world-tests/evidence/local-20260717T162832Z-multichannel-llhls-sizing.json), [`2026-11-21-client-udp.md`](../real-world-tests/2026-11-21-client-udp.md) |
| **SoundKit Opus Custom (1 ms)** | `1.0 ms` (`2.0 ms` nominal delay) | **21.4 µs/frame** enc / **5.5 µs/frame** dec *(320 kbps)* | `arm64` release suite 152/152 pass | **2.4 / 5.0 ms** clean; **7.0 ms** p99 @ 5% loss (`0.00%` missing; **10 ms** join) | [`20261126-4k-wave12-audio-scoreboard.md`](../real-world-tests/evidence/20261126-4k-wave12-audio-scoreboard.md), SoundKit pass-3 evidence |
| **Opus Standard (2.5 ms)** | `2.5 ms` (120 samp) | **~45 µs/frame** enc / **~11.5 µs/frame** dec | **0.51–0.69 ms** p50 / **0.70–0.94 ms** p99 *(cut-through)* | **4.8 / 7.7 ms** (London); **35.4 / 40.4 ms** (NY); **111.9 / 115.3 ms** (Tokyo) | [`20261126-4k-wave12-audio-scoreboard.md`](../real-world-tests/evidence/20261126-4k-wave12-audio-scoreboard.md), [`2026-11-21-client-udp.md`](../real-world-tests/2026-11-21-client-udp.md) |
| **SoundKit Opus CELT (5 ms)** | `5.0 ms` (240 samp) | **46.5–51.6 µs/frame** enc (`97–108×` RT) / **11.6–14.8 µs/frame** dec (`338–430×` RT) | **6.3 ms** p50 *(local lab)* | **2.72–2.75 ms** p50 cut-through (`3.00 ms` cache path) | [`2026-11-21-client-udp.md`](../real-world-tests/2026-11-21-client-udp.md), SoundKit native 48 kHz report |
| **FLAC Lossless (5 ms)** | `5.0 ms` (240 samp) | Low-microsecond frame codec | **4.93 / 7.60 ms** UDP+FEC; **5.04 / 7.84 ms** WebTransport; **6.04 / 10.84 ms** LL-HLS | **2.90–2.93 ms** p50 cut-through (`3.55 ms` cache path) | [`2026-07-17-lossless-h3.md`](../real-world-tests/2026-07-17-lossless-h3.md), [`2026-11-21-client-udp.md`](../real-world-tests/2026-11-21-client-udp.md) |
| **SoundKit AAC-LC** | `21.33 ms` (1,024 samp @ 48 kHz) | **~9.8–10.6 µs/frame** dec (`2,013–2,183×` RT; `1.7–4.9%` faster than FFmpeg C) | — | Paired as fMP4 audio track with H.264 LL-HLS | SoundKit AAC native benchmark (2026-08-25) |
| **H.264 4K60 (245 Mbps, 1 frame/part)** | `16.7–41.7 ms` | Hardware / pre-encoded fMP4 | **2.8–4.1 ms** p50 / **3.2–7.6 ms** p99 *(cut-through)* | **42.6–50.8 ms** p50 / **82.8–113 ms** p99 *(London)*; **85–86 ms** NY; **162 ms** Tokyo; **180 ms** Sydney | [`2026-11-29-perf-ab-4-continents.md`](../real-world-tests/2026-11-29-perf-ab-4-continents.md), [`2026-11-21-client-udp.md`](../real-world-tests/2026-11-21-client-udp.md) |
| **H.264 4K30 10-Rung (NETINT Quadra T1U)** | `66.7 ms` (`PART-TARGET=0.074s`) | **0.89% host user CPU** for 10 simultaneous rungs (`28.8M+` encoded frames, `0` errors) | Apple CoreMedia / Safari native LL-HLS compliant | **~230 ms** `PART-HOLD-BACK` live LL-HLS edge (`q10vpu261204`, `gb-lon`) | Live Quadra qualification (`q10vpu261204`) |

---

## 3. Needletail Transport Latencies (Added Delay & Zero-Loss Buffers)

Measured across the 972-run 4K transport benchmark ([`2026-11-24-transport-comparison`](../real-world-tests/evidence/2026-11-24-transport-comparison/README.md)), lossless three-lane runs ([`2026-07-17-lossless-h3.md`](../real-world-tests/2026-07-17-lossless-h3.md)), and regional PCM H3 runs ([`latency-performance.md`](latency-performance.md)):

| Transport | Local / 1 ms RTT (Clean p99) | 30 ms RTT @ 1% Loss (Added p99) | Newark 73 ms @ +1% Loss (Added p99) | Sydney 257 ms @ +1% Loss (Added p99) | Zero-Loss Buffer Needed (1% / 5% Loss) | Characteristics |
| --- | ---: | ---: | ---: | ---: | --- | --- |
| **Plain UDP** | **1.9 ms** | Fails | Fails | Fails *(3.2 ms clean)* | — | Baseline path delay; no loss recovery |
| **RaptorQ FEC / UDP (`raptorq`)** | **19.1 ms** *(4K 337M)*<br>**0.1–0.36 ms** *(audio edge→client)* | **22.8 ms** | **23.3 ms** | **17.4 ms** | **RTT-independent** (5% / 10% repair) | Lowest random-loss latency; fails closed on bursts exceeding repair budget |
| **RaptorQ + Whole-Part ARQ (`raptorq-arq`)** | **29.1 ms** *(4K 337M)* | **22.2 ms** *(50–96 ms on bursts)* | — | **24.5 ms** *(250 ms netem; 275–317 ms on bursts)* | **1.5× RTT deadline** (`45 ms` / `375 ms`) | Best long-haul mesh hop: FEC speed + zero-loss burst/outage recovery |
| **RaptorQ Client Lane (`raptorq-client`)** | **25.9 ms** *(4K 337M)* | **24.1 ms** | **20.8 ms** | **23.3 ms** | ≥25% repair floor + NACK | One encode serves N viewers; `0.00%` missing audio at 1–5% & burst loss |
| **WebTransport (QUIC Datagrams)** | **5.04 / 7.84 ms** *(local arm64 p50/p99)* | — | **+0.26 ms** over UDP *(53.6 / 57.0 ms total)* | **+0.14 ms** over UDP *(146.3 / 150.3 ms total)* | Same as UDP+FEC | Near-zero latency premium over raw UDP+FEC |
| **LL-HLS (Persistent H3 / HTTPS)** | **6.04 / 10.84 ms** *(local arm64 part avail)* | — | **+2.39 ms** part avail over UDP *(0.39 ms cache→client)* | **+2.42 ms** part avail over UDP *(0.37 ms cache→client)* | +150–230 ms player hold-back | Browser & Apple CoreMedia compatible; `0.48 ms` local playlist p50 |
| **RIST (`rist-rs-tuned`)** | **4.0 ms** | **98.4 ms** *(82 Mbps)* | **184 ms** *(251 Mbps)* | **778 ms** *(251 Mbps)* | **6× / 6× RTT** (`30 ms`); **2.5× / 6× RTT** (`250 ms`) | Pure Rust; 2–4× less receiver CPU than `librist` on clean paths |
| **RIST (`librist` C)** | **47.9 ms** | **123 ms** *(166 Mbps)* | **301 ms** *(251 Mbps)* | **1,033 ms** *(251 Mbps)* | **4× RTT** (1%) / **6× RTT** (5%) | Requires `1.0–1.5 s` receive buffer on 250 ms intercontinental paths |
| **SRT (`libsrt` C)** | **33.4 ms** | **119 ms** *(82M strict / 251M whole)* | **293 ms** *(251 Mbps)* | **1,024 ms** *(251 Mbps)* | **4× RTT** (1%) / **6× RTT** (5%, ≥250 ms) | Most robust 4K third-party ingest stack; requires `1.0–1.5 s` buffer at 250 ms |
| **SRT + FEC (`srt-fec`)** | **37.1 ms** *(166M)* | **116 ms** *(251 Mbps)* | **293 ms** *(251 Mbps)* | **1,028 ms** *(25M strict / 251M whole)* | **1.5× RTT** (1% only; fails 5%) | Cuts 1% loss buffer, fails 5% loss, 5 ms jitter, and 337 Mbps ceiling |

---

## 4. Head-to-Head Comparison: Needletail vs Cloudflare Realtime & LiveKit

All systems carried the exact same audio and 4K H.264 sources from the same dedicated-CPU London source host to dedicated-CPU listeners in **London, New York, Tokyo, and Sydney** ([audio record](../real-world-tests/2026-11-21-audio-against-cloudflare-and-livekit.md), [4K record](../real-world-tests/2026-11-22-4k-against-cloudflare-and-livekit.md), [Integration 6 scoreboards](../real-world-tests/evidence/20261126-4k-wave12-audio-scoreboard.md) & [LiveKit Cloud](../real-world-tests/evidence/20261126-4k-wave12-audio-scoreboard-lkcloud.md)).

![Needletail vs Cloudflare Realtime and LiveKit Comparison](charts/needletail-vs-cloudflare-livekit.svg)

| Metric (4-Continent Dedicated Lab) | Needletail (UDP+FEC) | LiveKit Self-Hosted (SFU/Region) | LiveKit Cloud | Cloudflare Realtime | Cloudflare Stream (WHIP/WHEP) |
| --- | ---: | ---: | ---: | ---: | ---: |
| **4K60 Sustained Whole Ceiling** | **245 Mbit/s** *(all 4 regions, 0 missing)* | 40–81 Mbit/s | 164 Mbit/s *(81 Mbit/s w5)* | 5–16 Mbit/s *(collapsed Sydney)* | 5 Mbit/s *(collapsed Sydney)* |
| **4K 5 Mbps Delivery Latency** *(Lon / NY / Tok)* | **6 / 37 / 112 ms** *(LL-HLS: 7 / 38 / 113)* | 14 / 50 / 123 ms | 34 / 76 / 151 ms | 29 / 64 / 141 ms | 24 / 58 / 132 ms |
| **Shortest-Frame Opus p50** *(Lon / NY / Tok / Syd)* | **2.4 / 32.9 / 109.5 / 126.6 ms** *(1 ms)* | 4.8 / 35.4 / 112.1 / 129.1 ms *(2.5 ms)* | 18.1 / 60.2 / 133.6 / 139.4 ms *(2.5 ms)* | 9.8 / 42.4 / 117.3 / 148.8 ms *(2.5 ms)* | 9.6 / 43.1 / 119.3 / 133.5 ms *(2.5 ms)* |
| **Shortest-Frame Opus p99** *(London)* | **5.0 ms** *(7.0 ms @ 5% loss)* | 7.1 ms *(8.0 ms @ 5% loss)* | 21.1 ms *(21.6 ms @ 5% loss)* | 12.7 ms | 12.3 ms |
| **Lossless PCM 48k/24b p50** *(Lon / Tok / Syd)* | **1.4 / 108.5 / 125.5 ms** *(1 ms)* | 2.6 / 109.7 / 17,767 ms *(2.5 ms)* | 15.9 / 125.8 / 137.2 ms *(2.5 ms)* | 5.6 / 115.8 / 3,239 ms *(data ch)* | Unsupported *(no data channel)* |
| **Audio Missing Units @ 1% / 5% / Burst Loss** | **0.00% / 0.00% / 0.00%** | 0.95–1.12% / 4.99–5.58% / 4.40–5.33% | 0.96–1.10% / 4.73–5.31% / 4.70–4.96% | Unprotected WebRTC | Unprotected WebRTC |
| **New Listener Join-to-First-Audio** *(Lon–Syd)* | **10–22 ms** | 161–162 ms | 234–507 ms | — | — |
| **Integration 6 Audio Scoreboard (`waudio12`)** | **Baseline** | **Needletail 58–5–1** *(64 rows)* | **Needletail 63–1–0** *(51–0 clean)* | 4–8 ms slower than Needletail | 4–8 ms slower; no PCM |
