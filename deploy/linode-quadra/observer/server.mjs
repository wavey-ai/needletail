#!/usr/bin/env node
import http from "node:http";
import https from "node:https";
import { readFileSync } from "node:fs";
import { execFile } from "node:child_process";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = dirname(fileURLToPath(import.meta.url));
const HTML = readFileSync(join(__dirname, "index.html"));

const PORT = Number(process.env.OBSERVER_PORT || 8088);
const EDGE_ORIGIN = process.env.EDGE_ORIGIN || "https://127.0.0.1:19444";
const CONTRIB_ORIGIN = process.env.CONTRIB_ORIGIN || "https://127.0.0.1:19443";
const SWITCH_SCRIPT = process.env.SWITCH_INGEST_SCRIPT || "";
let activeIngest = process.env.INITIAL_INGEST || "srt";

const insecureAgent = new https.Agent({ rejectUnauthorized: false, keepAlive: true, maxSockets: 64 });

function proxyRequest(targetBase, targetPath, req, res) {
  const url = new URL(targetPath, targetBase);
  const client = url.protocol === "https:" ? https : http;
  const upstream = client.request(
    url,
    {
      method: req.method,
      agent: url.protocol === "https:" ? insecureAgent : undefined,
      headers: {
        accept: req.headers.accept || "*/*",
      },
      timeout: 15000,
    },
    (upRes) => {
      const headers = {
        "content-type": upRes.headers["content-type"] || "application/octet-stream",
        "cache-control": "no-store",
        "access-control-allow-origin": "*",
      };
      if (upRes.headers["content-length"]) {
        headers["content-length"] = upRes.headers["content-length"];
      }
      res.writeHead(upRes.statusCode || 502, headers);
      upRes.pipe(res);
    }
  );
  upstream.on("error", (err) => {
    if (!res.headersSent) {
      res.writeHead(502, { "content-type": "application/json" });
      res.end(JSON.stringify({ error: err.message }));
    }
  });
  upstream.end();
}

const server = http.createServer((req, res) => {
  const url = new URL(req.url || "/", `http://127.0.0.1:${PORT}`);
  if (url.pathname === "/" || url.pathname === "/index.html") {
    res.writeHead(200, { "content-type": "text/html; charset=utf-8", "cache-control": "no-store" });
    res.end(HTML);
    return;
  }
  if (url.pathname === "/api/observer-info") {
    res.writeHead(200, { "content-type": "application/json", "cache-control": "no-store" });
    res.end(JSON.stringify({
      edgeOrigin: EDGE_ORIGIN,
      contribOrigin: CONTRIB_ORIGIN,
      canSwitchIngest: Boolean(SWITCH_SCRIPT),
      activeIngest,
    }));
    return;
  }
  if (url.pathname === "/api/switch-ingest" && req.method === "POST") {
    const mode = url.searchParams.get("mode");
    if (!SWITCH_SCRIPT || (mode !== "srt" && mode !== "rist")) {
      res.writeHead(400, { "content-type": "application/json" });
      res.end(JSON.stringify({ ok: false, error: "invalid mode or switcher not configured" }));
      return;
    }
    execFile(SWITCH_SCRIPT, [mode], { timeout: 25000 }, (err, stdout, stderr) => {
      if (err) {
        res.writeHead(500, { "content-type": "application/json" });
        res.end(JSON.stringify({ ok: false, error: (stderr || err.message).trim() }));
        return;
      }
      activeIngest = mode;
      res.writeHead(200, { "content-type": "application/json" });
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

server.listen(PORT, "127.0.0.1", () => {
  console.log(`Needletail Quadra Live Observer listening at http://127.0.0.1:${PORT}`);
  console.log(`  EDGE_ORIGIN=${EDGE_ORIGIN}`);
  console.log(`  CONTRIB_ORIGIN=${CONTRIB_ORIGIN}`);
});
