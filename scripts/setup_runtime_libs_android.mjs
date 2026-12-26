#!/usr/bin/env node
import { existsSync, readdirSync, statSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const filename = fileURLToPath(import.meta.url);
const scriptDir = dirname(filename);
const projectRoot = dirname(scriptDir);
const sourceRoot = resolve(projectRoot, "src-tauri", "libs", "mpv", "android");
const supportedAbis = new Set(["arm64-v8a", "armeabi-v7a", "x86", "x86_64"]);

function printUsage() {
  console.log("Usage: node ./scripts/setup_runtime_libs_android.mjs");
}

if (process.argv.includes("--help") || process.argv.includes("-h")) {
  printUsage();
  process.exit(0);
}

if (!existsSync(sourceRoot) || !statSync(sourceRoot).isDirectory()) {
  console.error(`[ERROR] Android runtime source directory not found: ${sourceRoot}`);
  process.exit(1);
}

const abiDirs = readdirSync(sourceRoot, { withFileTypes: true })
  .filter((entry) => entry.isDirectory() && supportedAbis.has(entry.name))
  .map((entry) => entry.name)
  .sort((a, b) => a.localeCompare(b));

if (abiDirs.length === 0) {
  console.error(`[ERROR] No Android ABI runtime directories found under: ${sourceRoot}`);
  process.exit(1);
}

// Gradle packages the same ABI directories that Cargo links against.
// Leave app/src/main/jniLibs to Tauri, which writes libsoia_lib.so there.
for (const abi of abiDirs) {
  const sourceDir = resolve(sourceRoot, abi);
  for (const name of ["mpv", "soia_utils", "avcodec", "avformat", "avutil", "swscale"]) {
    const path = resolve(sourceDir, `lib${name}.so`);
    if (!statSync(path, { throwIfNoEntry: false })?.isFile()) {
      console.error(`[ERROR] Missing Android runtime: ${path}`);
      process.exit(1);
    }
  }
  if (existsSync(resolve(sourceDir, "libsoia_lib.so"))) {
    console.error(`[ERROR] Move the old app library out of ${sourceDir} before building.`);
    process.exit(1);
  }
  console.log(`[INFO] Verified Android runtime libs: ${abi}`);
}
