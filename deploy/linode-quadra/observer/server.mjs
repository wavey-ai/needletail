#!/usr/bin/env node
import http from "node:http";
import https from "node:https";
import { existsSync, readFileSync } from "node:fs";
import { execFile } from "node:child_process";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = dirname(fileURLToPath(import.meta.url));
const HTML_PATH = join(__dirname, "index.html");
const HLS_JS_CANDIDATES = [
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

function sanitizePlaylist(text) {
  const nowYear = new Date().getUTCFullYear();
  const lines = text.split(/\r?\n/).filter((line) => {
    if (!line.startsWith("#EXT-X-PROGRAM-DATE-TIME:")) return true;
    const m = line.match(/^#EXT-X-PROGRAM-DATE-TIME:(\d{4})-/);
    if (!m) return false;
    const yr = Number(m[1]);
    return Number.isFinite(yr) && Math.abs(yr - nowYear) <= 1;
  });

  // RFC 8216bis §4.4.3.7: every EXT-X-PART DURATION must be <= PART-TARGET,
  // and PART-HOLD-BACK must be >= 3 * PART-TARGET. Apple Native HLS rejects
  // playlists where any part exceeds PART-TARGET even by 5ms.
  let maxPart = 0;
  let maxSeg = 0;
  for (const line of lines) {
    if (line.startsWith("#EXT-X-PART:")) {
      const m = line.match(/DURATION=([0-9.]+)/);
      if (m) maxPart = Math.max(maxPart, Number(m[1]));
    } else if (line.startsWith("#EXTINF:")) {
      const m = line.match(/^#EXTINF:([0-9.]+)/);
      if (m) maxSeg = Math.max(maxSeg, Number(m[1]));
    }
  }

  let effectivePartTarget = maxPart;
  return lines
    .map((line) => {
      if (line.startsWith("#EXT-X-PART-INF:") && maxPart > 0) {
        const m = line.match(/PART-TARGET=([0-9.]+)/);
        const cur = m ? Number(m[1]) : 0;
        effectivePartTarget = Math.max(cur, maxPart);
        return line.replace(/PART-TARGET=[0-9.]+/, `PART-TARGET=${effectivePartTarget.toFixed(6)}`);
      }
      if (line.startsWith("#EXT-X-TARGETDURATION:") && maxSeg > 0) {
        const cur = Number(line.split(":")[1] || 0);
        const needed = Math.max(cur, Math.ceil(maxSeg));
        return `#EXT-X-TARGETDURATION:${needed}`;
      }
      if (line.startsWith("#EXT-X-SERVER-CONTROL:") && effectivePartTarget > 0) {
        const m = line.match(/PART-HOLD-BACK=([0-9.]+)/);
        const cur = m ? Number(m[1]) : 0;
        const needed = Math.max(cur, effectivePartTarget * 3.01);
        return line.replace(/PART-HOLD-BACK=[0-9.]+/, `PART-HOLD-BACK=${needed.toFixed(6)}`);
      }
      return line;
    })
    .join("\n");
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

  // Only abort upstream if the client actually closed the response socket
  // before the response completed. (Listening on req 'close' aborts GETs
  // immediately in Node 18+ as soon as the empty request body finishes!)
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

const server = http.createServer((req, res) => {
  if (req.method === "OPTIONS") {
    res.writeHead(204, CORS_HEADERS);
    res.end();
    return;
  }
  const url = new URL(req.url || "/", `http://127.0.0.1:${PORT}`);
  if (url.pathname === "/" || url.pathname === "/index.html") {
    const html = readFileSync(HTML_PATH);
    console.log(`[ui] GET ${url.pathname} ua=${(req.headers["user-agent"] || "").slice(0, 80)}`);
    res.writeHead(200, { "content-type": "text/html; charset=utf-8", "cache-control": "no-store" });
    res.end(html);
    return;
  }
  if (url.pathname === "/hls.min.js") {
    if (!HLS_JS) {
      res.writeHead(404, { "content-type": "text/plain" });
      res.end("local hls.min.js not found");
      return;
    }
    res.writeHead(200, {
      "content-type": "application/javascript; charset=utf-8",
      "cache-control": "public, max-age=3600",
    });
    res.end(HLS_JS);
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
  res.writeHead(404, { "content-type": "text/plain" });
  res.end("not found");
});

// Dedicated stream proxy ports so browsers (6 HTTP/1.1 connections/origin) never
// deadlock when playing 11 simultaneous LL-HLS streams with blocking reloads.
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
  console.log(`Needletail Quadra Live Observer listening at http://127.0.0.1:${PORT}`);
  console.log(`  STREAM_PORTS=127.0.0.1:${STREAM_PORT_BASE}..${STREAM_PORT_BASE + STREAM_PORT_COUNT - 1}`);
  console.log(`  EDGE_ORIGIN=${EDGE_ORIGIN}`);
  console.log(`  CONTRIB_ORIGIN=${CONTRIB_ORIGIN}`);
  console.log(`  LOCAL_HLS_JS=${HLS_JS_PATH || "none"}`);
});
