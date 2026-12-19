import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import test, { type TestContext } from "node:test";
import { computed, effectScope, ref } from "vue";
import ts from "typescript";
import { FAVORITES_PLAYLIST_ID, type Playlist } from "../src/types/playlist.ts";
import type { YoutubeDownloadProgress } from "../src/utils/youtubeDownloadProgress.ts";

const require = createRequire(import.meta.url);
const source = readFileSync(new URL("../src/composables/usePlaylistDownloads.ts", import.meta.url), "utf8");
const { outputText } = ts.transpileModule(source, {
  compilerOptions: { target: ts.ScriptTarget.ES2020, module: ts.ModuleKind.CommonJS },
});

class MockChannel<T> {
  onmessage: (value: T) => void;

  constructor(onmessage = (_value: T) => {}) {
    this.onmessage = onmessage;
  }
}

const createHarness = (context: TestContext, playlists: Playlist[]) => {
  const pendingCalls: Array<{
    url: string;
    onProgress: MockChannel<YoutubeDownloadProgress>;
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
        Channel: MockChannel,
        invoke: (command: string, args: { url: string; onProgress: MockChannel<YoutubeDownloadProgress> }) => {
          assert.equal(command, "download_youtube_video");
          assert.ok(args.onProgress instanceof MockChannel);
          return new Promise<string>((resolve, reject) => pendingCalls.push({ ...args, resolve, reject }));
        },
      };
    }
    return require(name);
  };
  new Function("require", "exports", "navigator", outputText)(loadDependency, module.exports, {
    userAgent: "Soia desktop test",
  });
  const { usePlaylistDownloads } = module.exports as typeof import("../src/composables/usePlaylistDownloads.ts");

  const activePlaylist = ref<Playlist | null>(playlists[0]);
  const findPlaylistById = (id: string) => playlists.find((item) => item.id === id) ?? null;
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

  return { downloads, activePlaylist, nextCall };
};

test("batch failures clear individually when queued retries eventually succeed", async (context) => {
  const entries = ["abcdefghijk", "lmnopqrstuv", "12345678901"].map((id) => ({
    path: `https://www.youtube.com/watch?v=${id}`,
    addedAt: 0,
  }));
  const playlist: Playlist = { id: "original", name: "Original", entries, createdAt: 0 };
  const alias = { path: "https://youtu.be/lmnopqrstuv", addedAt: 0 };
  const otherPlaylist: Playlist = { id: "other", name: "Other", entries: [alias], createdAt: 0 };
  const { downloads, activePlaylist, nextCall } = createHarness(context, [playlist, otherPlaylist]);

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

test("only the active batch member reports progress, including matching URL aliases", async (context) => {
  const alias = { path: "https://youtu.be/abcdefghijk", addedAt: 0 };
  const video = { path: "https://www.youtube.com/watch?v=abcdefghijk", addedAt: 0 };
  const nextVideo = { path: "https://youtu.be/lmnopqrstuv", addedAt: 0 };
  const unrelatedVideo = { path: "https://youtu.be/12345678901", addedAt: 0 };
  const playlist: Playlist = { id: "original", name: "Original", entries: [alias, video, nextVideo], createdAt: 0 };
  const otherPlaylist: Playlist = { id: "other", name: "Other", entries: [unrelatedVideo], createdAt: 0 };
  const { downloads, activePlaylist, nextCall } = createHarness(context, [playlist, otherPlaylist]);

  const otherBatch = downloads.downloadPlaylist(otherPlaylist.id);
  const batch = downloads.downloadPlaylist(playlist.id);
  const otherCall = await nextCall(unrelatedVideo.path);
  const otherProgress: YoutubeDownloadProgress = { stage: "downloading", downloadedBytes: 2, totalBytes: 10 };
  otherCall.onProgress.onmessage(otherProgress);
  assert.equal(downloads.downloadProgress.value.size, 0);
  assert.equal(downloads.getPlaylistDownloadMenu(playlist)?.currentVideo, undefined);
  assert.deepEqual(downloads.getPlaylistDownloadMenu(otherPlaylist)?.currentVideo, otherProgress);
  otherCall.resolve("/downloads/other.mp4");
  await otherBatch;

  const videoCall = await nextCall(video.path);
  const videoProgress: YoutubeDownloadProgress = {
    stage: "downloading",
    track: "video",
    downloadedBytes: 40,
    totalBytes: 100,
    speedBytesPerSecond: 10,
    etaSeconds: 6,
  };
  assert.deepEqual(downloads.downloadProgress.value.get(video.path), { stage: "preparing" });
  videoCall.onProgress.onmessage(videoProgress);
  assert.deepEqual(downloads.getPlaylistDownloadMenu(playlist)?.currentVideo, videoProgress);
  assert.deepEqual(downloads.downloadProgress.value.get(video.path), videoProgress);
  assert.deepEqual(downloads.downloadProgress.value.get(alias.path), videoProgress);
  assert.equal(downloads.downloadProgress.value.has(nextVideo.path), false);
  assert.equal(downloads.downloadActions.value.get(nextVideo.path), "queued");
  activePlaylist.value = otherPlaylist;
  assert.equal(downloads.downloadProgress.value.size, 0);
  activePlaylist.value = playlist;

  videoCall.resolve("/downloads/first.mp4");
  const nextCallInBatch = await nextCall(nextVideo.path);
  assert.equal(downloads.downloadProgress.value.has(alias.path), false);
  assert.deepEqual(downloads.downloadProgress.value.get(nextVideo.path), { stage: "preparing" });
  nextCallInBatch.resolve("/downloads/next.mp4");
  await batch;
  assert.equal(downloads.downloadProgress.value.size, 0);
  assert.equal(downloads.getPlaylistDownloadMenu(playlist)?.state, "downloaded");
  assert.equal(downloads.getPlaylistDownloadMenu(playlist)?.currentVideo, undefined);
});

test("late progress from a failed attempt cannot update its retry or revive a finished download", async (context) => {
  const entry = { path: "https://www.youtube.com/watch?v=abcdefghijk", addedAt: 0 };
  const alias = { path: "https://youtu.be/abcdefghijk", addedAt: 0 };
  const playlist: Playlist = { id: "original", name: "Original", entries: [entry, alias], createdAt: 0 };
  const { downloads, nextCall } = createHarness(context, [playlist]);

  const failure = downloads.downloadEntry(entry);
  const failedCall = await nextCall(entry.path);
  const lateProgress = failedCall.onProgress.onmessage;
  failedCall.reject("First attempt failed");
  await failure;
  assert.equal(downloads.downloadProgress.value.size, 0);
  assert.equal(downloads.downloadActions.value.get(entry.path), "download");

  const retry = downloads.downloadEntry(alias);
  const retryCall = await nextCall(alias.path);
  const completedProgress = retryCall.onProgress.onmessage;
  retryCall.onProgress.onmessage({ stage: "merging" });
  lateProgress({ stage: "downloading", downloadedBytes: 90, totalBytes: 100 });
  assert.deepEqual(downloads.downloadProgress.value.get(entry.path), { stage: "merging" });
  assert.deepEqual(downloads.downloadProgress.value.get(alias.path), { stage: "merging" });

  retryCall.resolve("/downloads/video.mp4");
  await retry;
  completedProgress({ stage: "merging" });
  assert.equal(downloads.downloadProgress.value.size, 0);
  assert.equal(downloads.downloadActions.value.get(entry.path), "reveal");
  assert.equal(downloads.downloadActions.value.get(alias.path), "reveal");
});
