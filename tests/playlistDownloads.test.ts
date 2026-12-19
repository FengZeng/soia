import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import test from "node:test";
import { computed, effectScope, ref } from "vue";
import ts from "typescript";
import { FAVORITES_PLAYLIST_ID, type Playlist } from "../src/types/playlist.ts";

const require = createRequire(import.meta.url);
const source = readFileSync(new URL("../src/composables/usePlaylistDownloads.ts", import.meta.url), "utf8");
const { outputText } = ts.transpileModule(source, {
  compilerOptions: { target: ts.ScriptTarget.ES2020, module: ts.ModuleKind.CommonJS },
});

test("batch failures clear individually when queued retries eventually succeed", async (context) => {
  const pendingCalls: Array<{
    url: string;
    resolve: (path: string) => void;
    reject: (message: string) => void;
  }> = [];
  const module = { exports: {} };
  const loadDependency = (name: string) => {
    if (name === "vue") return { ...require(name), onMounted: () => {}, onUnmounted: () => {} };
    if (name === "../types/playlist") return { FAVORITES_PLAYLIST_ID };
    if (name === "@tauri-apps/api/core") {
      return {
        isTauri: () => true,
        invoke: (command: string, { url }: { url: string }) => {
          assert.equal(command, "download_youtube_video");
          return new Promise<string>((resolve, reject) => pendingCalls.push({ url, resolve, reject }));
        },
      };
    }
    return require(name);
  };
  new Function("require", "exports", "navigator", outputText)(loadDependency, module.exports, {
    userAgent: "Soia desktop test",
  });
  const { usePlaylistDownloads } = module.exports as typeof import("../src/composables/usePlaylistDownloads.ts");

  const entries = ["abcdefghijk", "lmnopqrstuv", "12345678901"].map((id) => ({
    path: `https://www.youtube.com/watch?v=${id}`,
    addedAt: 0,
  }));
  const playlist: Playlist = { id: "original", name: "Original", entries, createdAt: 0 };
  const alias = { path: "https://youtu.be/lmnopqrstuv", addedAt: 0 };
  const otherPlaylist: Playlist = { id: "other", name: "Other", entries: [alias], createdAt: 0 };
  const activePlaylist = ref<Playlist | null>(playlist);
  const findPlaylistById = (id: string) => [playlist, otherPlaylist].find((item) => item.id === id) ?? null;
  const scope = effectScope();
  context.after(() => scope.stop());
  const downloads = scope.run(() => usePlaylistDownloads({
    activePlaylist,
    entries: computed(() => activePlaylist.value?.entries ?? []),
    isOpen: ref(false),
    findPlaylistById,
    ensurePlaylistEntries: async (id) => findPlaylistById(id),
  }))!;

  const nextCall = async (url: string) => {
    for (let index = 0; index < 20 && !pendingCalls.length; index += 1) await Promise.resolve();
    const call = pendingCalls.shift();
    assert.ok(call, `Expected a download for ${url}`);
    assert.equal(call.url, url);
    return call;
  };

  const batch = downloads.downloadPlaylist(playlist.id);
  (await nextCall(entries[0].path)).reject("First failed");
  const second = await nextCall(entries[1].path);
  const retryFirst = downloads.downloadEntry(entries[0]);
  second.reject("Second failed");
  (await nextCall(entries[2].path)).resolve("/downloads/third.mp4");
  const firstRetry = await nextCall(entries[0].path);
  await batch;
  assert.match(downloads.downloadError.value ?? "", /^2 of 3 videos/);

  firstRetry.resolve("/downloads/first.mp4");
  await retryFirst;
  assert.equal(downloads.downloadError.value, "1 of 3 videos could not be downloaded. Second failed");

  activePlaylist.value = otherPlaylist;
  const retryAlias = downloads.downloadEntry(alias);
  (await nextCall(alias.path)).resolve("/downloads/second.mp4");
  await retryAlias;
  assert.deepEqual(downloads.getPlaylistDownloadMenu(playlist), { state: "downloaded", error: undefined });
});
