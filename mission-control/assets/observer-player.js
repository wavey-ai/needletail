// Lightweight LL-HLS playback bridge for Needletail Operations (#observer).
// Supports both hls.js (with Safari ManagedMediaSource) and Safari Native HLS,
// plus per-stream port spreading when served over local HTTP/1.1 proxies.
(() => {
  const players = new Map(); // key -> { video, hls, url, engine, status, error, retryTimer }
  let abrPlayer = null;
  let pausedAll = false;

  function clientLog(msg) {
    try {
      fetch("/api/client-log", {
        method: "POST",
        headers: { "content-type": "text/plain" },
        body: String(msg),
      }).catch(() => {});
    } catch {}
  }

  function destroyEntry(entry) {
    if (!entry) return;
    if (entry.retryTimer) {
      clearTimeout(entry.retryTimer);
      entry.retryTimer = null;
    }
    if (entry.hls) {
      try { entry.hls.destroy(); } catch {}
      entry.hls = null;
    }
    if (entry.video) {
      if (entry.onPlay) entry.video.removeEventListener("playing", entry.onPlay);
      if (entry.onErr) entry.video.removeEventListener("error", entry.onErr);
      try {
        entry.video.pause();
        entry.video.removeAttribute("src");
        entry.video.load();
      } catch {}
    }
  }

  function basePlaylistUrl(u) {
    if (!u) return "";
    const q = u.indexOf("?");
    return q >= 0 ? u.slice(0, q) : u;
  }

  function makeHlsConfig() {
    return {
      lowLatencyMode: true,
      preferManagedMediaSource: true,
      liveDurationInfinity: true,
      backBufferLength: 6,
      liveSyncDurationCount: 2,
      liveMaxLatencyDurationCount: 5,
      maxLiveSyncPlaybackRate: 1.15,
      nudgeOffset: 0.15,
      nudgeMaxRetry: 10,
      enableWorker: true,
      manifestLoadPolicy: {
        default: {
          maxTimeToFirstByteMs: 6000,
          maxLoadTimeMs: 10000,
          timeoutRetry: { maxNumRetry: 100, retryDelayMs: 500, maxRetryDelayMs: 2000 },
          errorRetry: { maxNumRetry: 100, retryDelayMs: 500, maxRetryDelayMs: 2000 },
        },
      },
      playlistLoadPolicy: {
        default: {
          maxTimeToFirstByteMs: 6000,
          maxLoadTimeMs: 10000,
          timeoutRetry: { maxNumRetry: 100, retryDelayMs: 400, maxRetryDelayMs: 2000 },
          errorRetry: { maxNumRetry: 100, retryDelayMs: 400, maxRetryDelayMs: 2000 },
        },
      },
      fragLoadPolicy: {
        default: {
          maxTimeToFirstByteMs: 6000,
          maxLoadTimeMs: 10000,
          timeoutRetry: { maxNumRetry: 100, retryDelayMs: 300, maxRetryDelayMs: 1500 },
          errorRetry: { maxNumRetry: 100, retryDelayMs: 300, maxRetryDelayMs: 1500 },
        },
      },
    };
  }

  function attachPlayer(key, videoId, url, engine) {
    const video = document.getElementById(videoId);
    if (!video) {
      const prev = players.get(key);
      if (prev) {
        destroyEntry(prev);
        players.delete(key);
      }
      return;
    }
    const prev = players.get(key);
    if (prev && prev.video === video && prev.engine === engine) {
      if (prev.url === url) {
        if (!pausedAll && video.paused) video.play().catch(() => {});
        return;
      }
      // Seamless ticket refresh on the same stream URL without tearing down <video>.
      if (prev.hls && basePlaylistUrl(prev.url) === basePlaylistUrl(url)) {
        prev.url = url;
        try {
          prev.hls.loadSource(url);
          prev.hls.startLoad();
        } catch {}
        return;
      }
    }
    destroyEntry(prev);
    video.disableRemotePlayback = true;
    const entry = {
      key,
      video,
      url,
      engine,
      hls: null,
      status: "connecting",
      error: null,
      retryTimer: null,
      onPlay: null,
      onErr: null,
    };
    players.set(key, entry);

    const useNative = engine === "native" || !window.Hls || !window.Hls.isSupported();
    if (useNative) {
      entry.onPlay = () => {
        entry.status = "playing";
        entry.error = null;
      };
      entry.onErr = () => {
        const code = video.error ? `media error ${video.error.code}` : "native error";
        entry.status = "reconnecting";
        entry.error = code;
        clientLog(`[native ${key}] ${code} url=${basePlaylistUrl(url)}`);
        if (entry.retryTimer) clearTimeout(entry.retryTimer);
        entry.retryTimer = setTimeout(() => {
          if (players.get(key) !== entry) return;
          const bust = `${entry.url}${entry.url.includes("?") ? "&" : "?"}_r=${Date.now()}`;
          video.src = bust;
          video.load();
          if (!pausedAll) video.play().catch(() => {});
        }, 1200);
      };
      video.addEventListener("playing", entry.onPlay);
      video.addEventListener("error", entry.onErr);
      video.src = url;
      if (!pausedAll) video.play().catch(() => {});
      return;
    }

    const Hls = window.Hls;
    const hls = new Hls(makeHlsConfig());
    entry.hls = hls;
    entry.onPlay = () => {
      entry.status = "playing";
      entry.error = null;
    };
    video.addEventListener("playing", entry.onPlay);
    hls.loadSource(url);
    hls.attachMedia(video);
    hls.on(Hls.Events.MANIFEST_PARSED, () => {
      entry.status = "playing";
      entry.error = null;
      if (!pausedAll) video.play().catch(() => {});
    });
    hls.on(Hls.Events.ERROR, (_ev, data) => {
      if (!data.fatal) return;
      const detail = `${data.type}:${data.details}`;
      entry.status = "reconnecting";
      entry.error = detail;
      clientLog(`[hls ${key}] fatal ${detail}`);
      if (entry.retryTimer) {
        clearTimeout(entry.retryTimer);
        entry.retryTimer = null;
      }
      if (data.type === Hls.ErrorTypes.MEDIA_ERROR) {
        try { hls.recoverMediaError(); } catch {}
      } else if (
        data.type === Hls.ErrorTypes.NETWORK_ERROR &&
        data.details !== Hls.ErrorDetails.LEVEL_EMPTY_ERROR &&
        data.details !== Hls.ErrorDetails.MANIFEST_LOAD_ERROR &&
        data.details !== Hls.ErrorDetails.LEVEL_LOAD_ERROR
      ) {
        entry.retryTimer = setTimeout(() => {
          if (players.get(key) !== entry) return;
          try { hls.startLoad(); } catch {}
        }, 500);
      } else {
        entry.retryTimer = setTimeout(() => {
          if (players.get(key) !== entry) return;
          try {
            hls.loadSource(entry.url);
            hls.startLoad();
          } catch {}
        }, 700);
      }
    });
  }

  function syncGrid(specsJson, engine) {
    let specs = [];
    try { specs = JSON.parse(specsJson); } catch { return; }
    const wanted = new Set(specs.map((s) => String(s.id)));
    for (const [key, entry] of Array.from(players.entries())) {
      if (!wanted.has(key)) {
        destroyEntry(entry);
        players.delete(key);
      }
    }
    specs.forEach((spec, idx) => {
      const key = String(spec.id);
      const video = document.getElementById(spec.videoId);
      const existing = players.get(key);
      if (existing && existing.video === video && existing.url === spec.url && existing.engine === engine) {
        if (video && !pausedAll && video.paused) video.play().catch(() => {});
        return;
      }
      setTimeout(() => {
        if (!document.getElementById(spec.videoId)) return;
        attachPlayer(key, spec.videoId, spec.url, engine);
      }, idx * 70);
    });
  }

  function syncAbr(videoId, url, engine) {
    if (!url) {
      destroyEntry(abrPlayer);
      abrPlayer = null;
      return;
    }
    const video = document.getElementById(videoId);
    if (!video) return;
    if (abrPlayer && abrPlayer.url === url && abrPlayer.engine === engine && abrPlayer.video === video) {
      return;
    }
    destroyEntry(abrPlayer);
    video.disableRemotePlayback = true;
    const entry = {
      key: "abr",
      video,
      url,
      engine,
      hls: null,
      status: "connecting",
      error: null,
      retryTimer: null,
      levels: [],
    };
    abrPlayer = entry;

    const useNative = engine === "native" || !window.Hls || !window.Hls.isSupported();
    if (useNative) {
      video.src = url;
      video.play().catch(() => {});
      return;
    }
    const Hls = window.Hls;
    const hls = new Hls(makeHlsConfig());
    entry.hls = hls;
    entry.onPlay = () => {
      entry.status = "playing";
      entry.error = null;
    };
    video.addEventListener("playing", entry.onPlay);
    hls.loadSource(url);
    hls.attachMedia(video);
    hls.on(Hls.Events.MANIFEST_PARSED, (_ev, data) => {
      entry.status = "playing";
      entry.error = null;
      entry.levels = (data.levels || []).map((lvl, idx) => ({
        index: idx,
        width: lvl.width || 0,
        height: lvl.height || 0,
        bitrate: lvl.bitrate || 0,
      }));
      if (!pausedAll) video.play().catch(() => {});
    });
    hls.on(Hls.Events.ERROR, (_ev, data) => {
      if (!data.fatal) return;
      entry.status = "reconnecting";
      entry.error = `${data.type}:${data.details}`;
      if (entry.retryTimer) {
        clearTimeout(entry.retryTimer);
        entry.retryTimer = null;
      }
      if (data.type === Hls.ErrorTypes.MEDIA_ERROR) {
        try { hls.recoverMediaError(); } catch {}
      } else {
        entry.retryTimer = setTimeout(() => {
          if (abrPlayer !== entry) return;
          try {
            hls.loadSource(entry.url);
            hls.startLoad();
          } catch {}
        }, 700);
      }
    });
  }

  function setAbrLevel(levelIndex) {
    if (abrPlayer && abrPlayer.hls) {
      abrPlayer.hls.currentLevel = Number(levelIndex);
    }
  }

  function readEntryStats(entry) {
    const v = entry.video;
    const hls = entry.hls;
    let latencyMs = null;
    if (hls && Number.isFinite(hls.latency) && hls.latency >= 0) {
      latencyMs = Math.round(hls.latency * 1000);
    } else if (v && v.buffered && v.buffered.length > 0) {
      latencyMs = Math.max(0, Math.round((v.buffered.end(v.buffered.length - 1) - v.currentTime) * 1000));
    }
    let bufferMs = null;
    if (v && v.buffered && v.buffered.length > 0) {
      bufferMs = Math.max(0, Math.round((v.buffered.end(v.buffered.length - 1) - v.currentTime) * 1000));
    }
    const q = v && v.getVideoPlaybackQuality ? v.getVideoPlaybackQuality() : null;
    const dropped = q ? q.droppedVideoFrames : 0;
    const width = v ? v.videoWidth : 0;
    const height = v ? v.videoHeight : 0;
    const playing = Boolean(v && v.readyState >= 2 && !v.paused && width > 0);
    return {
      id: entry.key,
      width,
      height,
      latency_ms: latencyMs,
      buffer_ms: bufferMs,
      dropped_frames: dropped,
      playing,
      muted: v ? Boolean(v.muted) : true,
      status: playing ? "live" : entry.status,
      error: entry.error,
    };
  }

  function pollMetricsJson() {
    const feeds = [];
    for (const entry of players.values()) {
      feeds.push(readEntryStats(entry));
    }
    let abr = null;
    if (abrPlayer) {
      const base = readEntryStats(abrPlayer);
      const curIdx = abrPlayer.hls ? abrPlayer.hls.currentLevel : -1;
      const lvl = abrPlayer.hls && abrPlayer.hls.levels ? abrPlayer.hls.levels[curIdx] : null;
      abr = {
        ...base,
        current_level: curIdx,
        level_label: lvl ? `${lvl.width || "?"}x${lvl.height || "?"} (${Math.round((lvl.bitrate || 0) / 1000)}k)` : "auto",
        levels: abrPlayer.levels || [],
      };
    }
    return JSON.stringify({ feeds, abr });
  }

  function resync(key) {
    if (key) {
      const entry = players.get(String(key));
      if (entry && entry.hls && entry.hls.liveSyncPosition) {
        entry.video.currentTime = entry.hls.liveSyncPosition;
      }
      return;
    }
    for (const entry of players.values()) {
      if (entry.hls && entry.hls.liveSyncPosition) {
        entry.video.currentTime = entry.hls.liveSyncPosition;
      }
    }
    if (abrPlayer && abrPlayer.hls && abrPlayer.hls.liveSyncPosition) {
      abrPlayer.video.currentTime = abrPlayer.hls.liveSyncPosition;
    }
  }

  function toggleMute(key) {
    const targetKey = String(key);
    for (const [id, entry] of players.entries()) {
      const wantUnmuted = id === targetKey && entry.video.muted;
      entry.video.muted = !wantUnmuted;
    }
  }

  function setPaused(paused) {
    pausedAll = Boolean(paused);
    for (const entry of players.values()) {
      if (pausedAll) entry.video.pause();
      else entry.video.play().catch(() => {});
    }
    if (abrPlayer && abrPlayer.video) {
      if (pausedAll) abrPlayer.video.pause();
      else abrPlayer.video.play().catch(() => {});
    }
  }

  function destroyAll() {
    for (const entry of players.values()) {
      destroyEntry(entry);
    }
    players.clear();
    destroyEntry(abrPlayer);
    abrPlayer = null;
  }

  window.__ntObserver = {
    syncGrid,
    syncAbr,
    setAbrLevel,
    pollMetricsJson,
    resync,
    toggleMute,
    setPaused,
    destroyAll,
  };
})();
