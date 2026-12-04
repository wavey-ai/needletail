#!/usr/bin/env node
import http from "node:http";
import https from "node:https";
import { existsSync, readFileSync } from "node:fs";
import { execFile } from "node:child_process";
import { dirname, extname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = dirname(fileURLToPath(import.meta.url));
const STANDALONE_HTML_PATH = join(__dirname, "index.html");
const MISSION_CONTROL_DIST = resolve(
  process.env.MISSION_CONTROL_DIST || join(__dirname, "../../../mission-control/dist")
);
const USE_LEPTOS_APP = existsSync(join(MISSION_CONTROL_DIST, "index.html"))
  && existsSync(join(MISSION_CONTROL_DIST, "needletail_mission_control.js"));
const HLS_JS_CANDIDATES = [
  join(MISSION_CONTROL_DIST, "hls.min.js"),
  join(__dirname, "../../../player/dist/hls.min.js"),
  join(__dirname, "../../../player/node_modules/hls.js/dist/hls.min.js"),
];
const HLS_JS_PATH = HLS_JS_CANDIDATES.find((p) => existsSync(p)) || null;
const HLS_JS = HLS_JS_PATH ? readFileSync(HLS_JS_PATH) : null;

const PORT = Number(process.env.OBSERVER_PORT || 8088);
const STREAM_PORT_BASE = Number(process.env.STREAM_PORT_BASE || 8100);
const STREAM_PORT_COUNT = Number(process.env.STREAM_PORT_COUNT || 12);
const EDGE_ORIGIN = process.env.EDGE_ORIGIN || "https://127.0.0.1:19444";
const CONTRIB_ORIGIN = process.env.CONTRIB_ORIGIN || "https://127.0.0.1:19443";
const SWITCH_SCRIPT = process.env.SWITCH_INGEST_SCRIPT || "";
let activeIngest = process.env.INITIAL_INGEST || "srt";

const insecureAgent = new https.Agent({
  rejectUnauthorized: false,
  keepAlive: true,
  maxSockets: 128,
});

const CORS_HEADERS = {
  "access-control-allow-origin": "*",
  "access-control-allow-methods": "GET, HEAD, POST, OPTIONS",
  "access-control-allow-headers": "Range, Accept, Content-Type",
  "access-control-expose-headers": "Content-Length, Content-Range, Content-Type",
};

const MIME_TYPES = {
  ".html": "text/html; charset=utf-8",
  ".js": "application/javascript; charset=utf-8",
  ".mjs": "application/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".wasm": "application/wasm",
  ".png": "image/png",
  ".svg": "image/svg+xml",
  ".json": "application/json; charset=utf-8",
};

function sanitizePlaylist(text) {
  const nowYear = new Date().getUTCFullYear();
  const lines = text.split(/\r?\n/).filter((line) => {
    if (!line.startsWith("#EXT-X-PROGRAM-DATE-TIME:")) return true;
    const m = line.match(/^#EXT-X-PROGRAM-DATE-TIME:(\d{4})-/);
    if (!m) return false;
    const yr = Number(m[1]);
    return Number.isFinite(yr) && Math.abs(yr - nowYear) <= 1;
  });

  // RFC 8216bis + Apple CoreMedia rules:
  // 1. Every non-terminal EXT-X-PART DURATION must be in [0.85 * PART-TARGET, PART-TARGET].
  // 2. PART-TARGET, PART-HOLD-BACK, TARGETDURATION, and HOLD-BACK MUST remain
  //    constant across playlist reloads (changing them triggers CoreMedia -12642).
  // 3. HOLD-BACK >= 3 * TARGETDURATION and PART-HOLD-BACK >= 3 * PART-TARGET.
  const fixedPartTarget = 0.074;
  const fixedPartHoldBack = 0.23;
  const fixedTargetDuration = 3;
  const fixedHoldBack = 9.0;

  return lines
    .map((line) => {
      if (line.startsWith("#EXT-X-PART-INF:")) {
        return `#EXT-X-PART-INF:PART-TARGET=${fixedPartTarget.toFixed(6)}`;
      }
      if (line.startsWith("#EXT-X-TARGETDURATION:")) {
        return `#EXT-X-TARGETDURATION:${fixedTargetDuration}`;
      }
      if (line.startsWith("#EXT-X-SERVER-CONTROL:")) {
        return `#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=${fixedPartHoldBack.toFixed(6)},HOLD-BACK=${fixedHoldBack.toFixed(3)}`;
      }
      return line;
    })
    .join("\n");
}

function fetchJson(targetBase, targetPath) {
  return new Promise((resolvePromise, rejectPromise) => {
    const url = new URL(targetPath, targetBase);
    const client = url.protocol === "https:" ? https : http;
    const req = client.request(
      url,
      {
        method: "GET",
        agent: url.protocol === "https:" ? insecureAgent : undefined,
        headers: { accept: "application/json" },
        timeout: 4000,
      },
      (upRes) => {
        const chunks = [];
        upRes.on("data", (c) => chunks.push(c));
        upRes.on("end", () => {
          if ((upRes.statusCode || 500) >= 400) {
            rejectPromise(new Error(`HTTP ${upRes.statusCode}`));
            return;
          }
          try {
            resolvePromise(JSON.parse(Buffer.concat(chunks).toString("utf8")));
          } catch (err) {
            rejectPromise(err);
          }
        });
      }
    );
    req.on("timeout", () => req.destroy(new Error("timeout")));
    req.on("error", rejectPromise);
    req.end();
  });
}

async function handleComposedMeshSnapshot(res) {
  const [edgeRes, contribRes] = await Promise.allSettled([
    fetchJson(EDGE_ORIGIN, "/api/mesh"),
    fetchJson(CONTRIB_ORIGIN, "/api/status"),
  ]);
  const snapshot =
    edgeRes.status === "fulfilled" && edgeRes.value && typeof edgeRes.value === "object"
      ? { ...edgeRes.value }
      : { updated_unix_ms: Date.now() };

  snapshot.schema = "needletail.operations-snapshot.v1";
  if (!snapshot.updated_unix_ms) {
    snapshot.updated_unix_ms = Date.now();
  }
  if (contribRes.status === "fulfilled" && contribRes.value && typeof contribRes.value === "object") {
    snapshot.contributor = contribRes.value;
    if (contribRes.value.updated_unix_ms) {
      snapshot.updated_unix_ms = Math.max(snapshot.updated_unix_ms, contribRes.value.updated_unix_ms);
    }
  }
  const body = Buffer.from(JSON.stringify(snapshot), "utf8");
  res.writeHead(200, {
    ...CORS_HEADERS,
    "content-type": "application/json; charset=utf-8",
    "content-length": String(body.length),
    "cache-control": "no-store",
  });
  res.end(body);
}

function proxyRequest(targetBase, targetPath, req, res, attempt = 0) {
  if (req.method === "OPTIONS") {
    res.writeHead(204, CORS_HEADERS);
    res.end();
    return;
  }
  const url = new URL(targetPath, targetBase);
  const client = url.protocol === "https:" ? https : http;
  const reqHeaders = {
    accept: req.headers.accept || "*/*",
  };
  if (req.headers.range) {
    reqHeaders.range = req.headers.range;
  }

  const isM3u8 = url.pathname.endsWith(".m3u8");
  let upstreamFinished = false;
  const upstream = client.request(
    url,
    {
      method: req.method,
      agent: url.protocol === "https:" ? insecureAgent : undefined,
      headers: reqHeaders,
      timeout: 15000,
    },
    (upRes) => {
      const status = upRes.statusCode || 502;
      if (status >= 400) {
        console.log(`[proxy] ${status} ${req.method} ${targetPath}`);
      }
      const headers = {
        ...CORS_HEADERS,
        "content-type": upRes.headers["content-type"] || "application/octet-stream",
        "cache-control": "no-store",
      };
      if (upRes.headers["content-range"]) {
        headers["content-range"] = upRes.headers["content-range"];
      }
      if (upRes.headers["accept-ranges"]) {
        headers["accept-ranges"] = upRes.headers["accept-ranges"];
      }

      if (isM3u8 && req.method === "GET" && status === 200) {
        const chunks = [];
        upRes.on("data", (c) => chunks.push(c));
        upRes.on("end", () => {
          upstreamFinished = true;
          const body = Buffer.from(sanitizePlaylist(Buffer.concat(chunks).toString("utf8")), "utf8");
          headers["content-length"] = String(body.length);
          if (!res.headersSent && !res.writableEnded) {
            res.writeHead(status, headers);
          }
          if (!res.writableEnded) res.end(body);
        });
        return;
      }

      if (upRes.headers["content-length"]) {
        headers["content-length"] = upRes.headers["content-length"];
      }
      if (!res.headersSent && !res.writableEnded) {
        res.writeHead(status, headers);
      }
      upRes.on("end", () => {
        upstreamFinished = true;
      });
      upRes.pipe(res);
    }
  );

  const onResClose = () => {
    if (!res.writableEnded && !upstreamFinished) {
      upstream.destroy();
    }
  };
  res.once("close", onResClose);

  upstream.on("timeout", () => {
    upstream.destroy(new Error("upstream timeout"));
  });

  upstream.on("error", (err) => {
    res.off("close", onResClose);
    if (
      attempt === 0 &&
      !res.headersSent &&
      !res.writableEnded &&
      (req.method === "GET" || req.method === "HEAD") &&
      (err.code === "ECONNRESET" || err.message === "socket hang up")
    ) {
      proxyRequest(targetBase, targetPath, req, res, 1);
      return;
    }
    if (!res.headersSent && !res.writableEnded) {
      console.log(`[proxy-err] ${targetPath}: ${err.message}`);
      res.writeHead(502, { ...CORS_HEADERS, "content-type": "application/json" });
      res.end(JSON.stringify({ error: err.message }));
    }
  });

  upstream.end();
}

function tryServeDistFile(pathname, res) {
  if (!USE_LEPTOS_APP) return false;
  const rel = pathname === "/" || pathname === "/mesh" ? "index.html" : pathname.replace(/^\/+/, "");
  if (rel.includes("..")) return false;
  const full = resolve(MISSION_CONTROL_DIST, rel);
  if (!full.startsWith(MISSION_CONTROL_DIST) || !existsSync(full)) return false;
  const ext = extname(full);
  const body = readFileSync(full);
  res.writeHead(200, {
    "content-type": MIME_TYPES[ext] || "application/octet-stream",
    "content-length": String(body.length),
    "cache-control": ext === ".html" ? "no-store" : "public, max-age=300",
  });
  res.end(body);
  return true;
}

const server = http.createServer((req, res) => {
  if (req.method === "OPTIONS") {
    res.writeHead(204, CORS_HEADERS);
    res.end();
    return;
  }
  const url = new URL(req.url || "/", `http://127.0.0.1:${PORT}`);
  if (url.pathname === "/api/mesh") {
    handleComposedMeshSnapshot(res).catch((err) => {
      res.writeHead(502, { ...CORS_HEADERS, "content-type": "application/json" });
      res.end(JSON.stringify({ error: err.message }));
    });
    return;
  }
  if (url.pathname === "/api/observer-info") {
    res.writeHead(200, { ...CORS_HEADERS, "content-type": "application/json", "cache-control": "no-store" });
    res.end(JSON.stringify({
      edgeOrigin: EDGE_ORIGIN,
      contribOrigin: CONTRIB_ORIGIN,
      canSwitchIngest: Boolean(SWITCH_SCRIPT),
      activeIngest,
      streamPortBase: STREAM_PORT_BASE,
      streamPortCount: STREAM_PORT_COUNT,
      localHlsJs: Boolean(HLS_JS),
      leptosApp: USE_LEPTOS_APP,
    }));
    return;
  }
  if (url.pathname === "/api/client-log" && req.method === "POST") {
    let body = "";
    req.on("data", (chunk) => {
      if (body.length < 4096) body += chunk;
    });
    req.on("end", () => {
      console.log(`[client] ${body.trim()}`);
      res.writeHead(204, CORS_HEADERS);
      res.end();
    });
    return;
  }
  if (url.pathname === "/api/switch-ingest" && req.method === "POST") {
    const mode = url.searchParams.get("mode");
    if (!SWITCH_SCRIPT || (mode !== "srt" && mode !== "rist")) {
      res.writeHead(400, { ...CORS_HEADERS, "content-type": "application/json" });
      res.end(JSON.stringify({ ok: false, error: "invalid mode or switcher not configured" }));
      return;
    }
    console.log(`[switch] switching ingest to ${mode}`);
    execFile(SWITCH_SCRIPT, [mode], { timeout: 25000 }, (err, stdout, stderr) => {
      if (err) {
        res.writeHead(500, { ...CORS_HEADERS, "content-type": "application/json" });
        res.end(JSON.stringify({ ok: false, error: (stderr || err.message).trim() }));
        return;
      }
      activeIngest = mode;
      res.writeHead(200, { ...CORS_HEADERS, "content-type": "application/json" });
      res.end(JSON.stringify({ ok: true, mode, target: stdout.trim() }));
    });
    return;
  }
  if (url.pathname === "/api/contrib-status") {
    proxyRequest(CONTRIB_ORIGIN, "/api/status", req, res);
    return;
  }
  if (url.pathname === "/api/mesh-status") {
    proxyRequest(EDGE_ORIGIN, "/api/status", req, res);
    return;
  }
  if (url.pathname.startsWith("/live/")) {
    proxyRequest(EDGE_ORIGIN, url.pathname + url.search, req, res);
    return;
  }
  if (url.pathname === "/" || url.pathname === "/index.html") {
    console.log(`[ui] GET ${url.pathname} leptos=${USE_LEPTOS_APP} ua=${(req.headers["user-agent"] || "").slice(0, 80)}`);
  }
  if (tryServeDistFile(url.pathname, res)) {
    return;
  }
  if (url.pathname === "/" || url.pathname === "/index.html") {
    const html = readFileSync(STANDALONE_HTML_PATH);
    res.writeHead(200, { "content-type": "text/html; charset=utf-8", "cache-control": "no-store" });
    res.end(html);
    return;
  }
  if (url.pathname === "/hls.min.js" && HLS_JS) {
    res.writeHead(200, {
      "content-type": "application/javascript; charset=utf-8",
      "cache-control": "public, max-age=3600",
    });
    res.end(HLS_JS);
    return;
  }
  res.writeHead(404, { "content-type": "text/plain" });
  res.end("not found");
});

// Dedicated stream proxy ports so browsers (6 HTTP/1.1 connections/origin) never
// deadlock when playing simultaneous LL-HLS streams with blocking reloads.
for (let i = 0; i < STREAM_PORT_COUNT; i++) {
  const sport = STREAM_PORT_BASE + i;
  const streamServer = http.createServer((req, res) => {
    const url = new URL(req.url || "/", `http://127.0.0.1:${sport}`);
    if (url.pathname.startsWith("/live/")) {
      proxyRequest(EDGE_ORIGIN, url.pathname + url.search, req, res);
      return;
    }
    res.writeHead(404, { ...CORS_HEADERS, "content-type": "text/plain" });
    res.end("not found");
  });
  streamServer.listen(sport, "127.0.0.1");
}

server.listen(PORT, "127.0.0.1", () => {
  console.log(`Needletail Operations + Quadra Observer listening at http://127.0.0.1:${PORT}/#observer`);
  console.log(`  UI_MODE=${USE_LEPTOS_APP ? `Leptos (${MISSION_CONTROL_DIST})` : "standalone html"}`);
  console.log(`  STREAM_PORTS=127.0.0.1:${STREAM_PORT_BASE}..${STREAM_PORT_BASE + STREAM_PORT_COUNT - 1}`);
  console.log(`  EDGE_ORIGIN=${EDGE_ORIGIN}`);
  console.log(`  CONTRIB_ORIGIN=${CONTRIB_ORIGIN}`);
});
