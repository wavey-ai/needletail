# Needletail Player

`player/` is the product-owned viewer UI hosted by every `av-mesh` playback
edge. It uses a same-origin LL-HLS playlist so the browser never needs a
separate media endpoint or permissive cross-origin configuration.

The player is written in Rust and compiled to WebAssembly. The edge serves
the generated loader and embedded WebAssembly at `/player.js`. HLS.js is
the pinned third-party fallback for browsers without native HLS.

Build and check the static bundle with Node.js, a Rust WebAssembly target,
and the matching `wasm-bindgen` CLI.

```sh
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli --version '=0.2.121' --locked
npm ci --prefix player
npm run check --prefix player
npm run build --prefix player
```

The historical JavaScript source and its original fixture tests are under
`legacy/`. The build reads its application source from `src/`.

Open `/<unsigned-64-bit-id>` for a stream. Open `/1` for the default stream.
The Player control contains `Native` and `HLS.js`. The initial selection uses
native HLS when the browser reports support. Other browsers use the bundled
HLS.js player. The bundle has no runtime CDN dependency.

For native Opus playback, the player probes the registered `Opus` MP4 codec
token. On engines that reject the lower-case token advertised by the current
master playlist but accept the MP4 sample entry, it loads the corresponding
media playlist directly. HLS.js continues to use the multivariant master.

The latency slider has a range of 750 ms to 5 seconds. The delay value includes
a one-second rolling average. The timeline shows playback, buffered ranges, and
the live edge.

The UI reports live ingest and edge publication. It does not assume which
contributor application sent the media.

Run the browser smoke check while a live stream is available:

```sh
npm run test:browser --prefix player -- \
  'https://player.needletail.test:19444/1'
```

Set `CHROME_BINARY` if Google Chrome is not in its default macOS location. The
check forces HLS.js playback. It requires decoded video and the live player
state. Use `npm run test:native-safari` for native HLS conformance.
