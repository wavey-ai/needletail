import { spawnSync } from "node:child_process";
import { copyFile, mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const destination = process.argv[2] ? resolve(process.argv[2]) : join(root, "dist");
const target = resolve(process.env.CARGO_TARGET_DIR || join(root, "target"));
const architecture = "wasm32-unknown-unknown";

function run(command, args) {
  const result = spawnSync(command, args, { cwd: root, stdio: "inherit" });
  if (result.error) throw result.error;
  if (result.status !== 0) throw new Error(`${command} failed with ${result.signal || result.status}`);
}

const generated = await mkdtemp(join(tmpdir(), "needletail-player-"));
try {
  const vendor = join(root, "node_modules/hls.js/dist/hls.min.js");
  const hls = (await readFile(vendor, "utf8")).replace(/\n\/\/# sourceMappingURL=hls\.min\.js\.map\s*$/, "\n");
  run(process.env.CARGO || "cargo", [
    "build", "--locked", "--release", "--lib", "--target", architecture, "--target-dir", target,
  ]);
  run(process.env.WASM_BINDGEN || "wasm-bindgen", [
    join(target, architecture, "release/needletail_player.wasm"),
    "--target", "web", "--out-dir", generated, "--out-name", "player",
  ]);

  // Keep the fixed asset names served by existing playback edges. Feed the
  // generated loader embedded bytes so the edge needs no additional WASM route.
  const loader = await readFile(join(generated, "player.js"), "utf8");
  const wasm = await readFile(join(generated, "player_bg.wasm"));
  const bootstrap = `\nawait __wbg_init({ module_or_path: Uint8Array.from(atob(${JSON.stringify(wasm.toString("base64"))}), byte => byte.charCodeAt(0)) });\n`;

  await rm(destination, { recursive: true, force: true });
  await mkdir(destination, { recursive: true });
  await Promise.all([
    ...["index.html", "player.css", "manifest.webmanifest"].map((asset) =>
      copyFile(join(root, "src", asset), join(destination, asset))),
    writeFile(join(destination, "hls.min.js"), hls),
    writeFile(join(destination, "player.js"), loader + bootstrap),
  ]);
} finally {
  await rm(generated, { recursive: true, force: true });
}

console.log(`Needletail Player built at ${destination}`);
