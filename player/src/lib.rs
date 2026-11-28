// Native unit tests exercise the playback algorithms without loading a browser.
#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]

mod adaptive_latency;
mod native_playback;
mod stream_freshness;

#[cfg(target_arch = "wasm32")]
mod browser;
#[cfg(target_arch = "wasm32")]
mod pcm;
