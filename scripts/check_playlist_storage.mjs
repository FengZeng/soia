import { mkdtemp, readFile, rm, symlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import ts from "typescript";

const root = fileURLToPath(new URL("../", import.meta.url));
const tempDir = await mkdtemp(path.join(tmpdir(), "soia-playlist-storage-"));
try {
  await symlink(path.join(root, "node_modules"), path.join(tempDir, "node_modules"), process.platform === "win32" ? "junction" : "dir");
  const modules = {
    "playlistEntryCache": "src/features/playlist/playlistEntryCache.ts",
    "playlistReaderController": "src/features/playlist/playlistReaderController.ts",
    "playlist": "src/types/playlist.ts",
    "getPathDisplayName": "src/utils/getPathDisplayName.ts",
    "usePlaylistState": "src/composables/usePlaylistState.ts",
    "playlistStorage.test": "tests/playlistStorage.test.ts",
  };
  for (const [name, sourcePath] of Object.entries(modules)) {
    const source = await readFile(path.join(root, sourcePath), "utf8");
    const compiled = ts.transpileModule(source, {
      compilerOptions: { target: ts.ScriptTarget.ES2020, module: ts.ModuleKind.ES2020 },
    }).outputText.replace(/from "([^\"]+)"/g, (match, specifier) => {
      if (!specifier.startsWith(".")) return match;
      return `from "./${path.basename(specifier).replace(/\.ts$/, "")}.mjs"`;
    }).replace(/import\("([^\"]+)"\)/g, (match, specifier) => {
      if (!specifier.startsWith(".")) return match;
      return `import("./${path.basename(specifier).replace(/\.ts$/, "")}.mjs")`;
    });
    await writeFile(path.join(tempDir, `${name}.mjs`), compiled);
  }
  await writeFile(path.join(tempDir, "tauriPlaylistClient.mjs"),
    "export const tauriPlaylistClient = globalThis.__playlistStorageClient;\n");
  await import(pathToFileURL(path.join(tempDir, "playlistStorage.test.mjs")).href);
} finally {
  await rm(tempDir, { recursive: true, force: true });
}
