import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import test, { type TestContext } from "node:test";
import { computed, effectScope, ref } from "vue";
import ts from "typescript";
import { FAVORITES_PLAYLIST_ID, type Playlist } from "../src/types/playlist.ts";
import { bilibiliDownloadId } from "../src/utils/bilibili.ts";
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

type CaptureArgs = { playlistId: string; playlistName: string };

type DownloadArgs = {
  downloadSettingsId: number;
  url: string;
  onProgress: MockChannel<YoutubeDownloadProgress>;
};

const createHarness = (context: TestContext, playlists: Playlist[]) => {
  const pendingCalls: Array<DownloadArgs & CaptureArgs & {
    resolve: (path: string) => void;
    reject: (message: string) => void;
  }> = [];
  const checks: Array<{ playlistId: string; urls: string[] }> = [];
  const reveals: Array<{ playlistId: string; url: string }> = [];
  const files = new Map<string, Record<string, string>>();
  const roots = { current: "/downloads", captured: [] as string[], closed: [] as number[], fail: false };
  const jobs: CaptureArgs[] = [];
  const module = { exports: {} };
  const loadDependency = (name: string) => {
    if (name === "vue") return { ...require(name), onMounted: () => {}, onUnmounted: () => {} };
    if (name === "../types/playlist") return { FAVORITES_PLAYLIST_ID };
    if (name === "../utils/bilibili") return { bilibiliDownloadId };
    if (name === "@tauri-apps/api/core") {
      return {
        isTauri: () => true,
        Channel: MockChannel,
        Resource: class {
          rid: number;
          constructor(id: number) { this.rid = id; }
          async close() { roots.closed.push(this.rid); }
        },
        invoke: (command: string, args: CaptureArgs | DownloadArgs | typeof checks[number] | typeof reveals[number]) => {
          if (command === "capture_youtube_download_settings") {
            if (roots.fail) return Promise.reject("Could not resolve download folder");
            assert.ok("playlistName" in args);
            jobs.push(args);
            return Promise.resolve(roots.captured.push(roots.current));
          }
          if (command === "get_youtube_downloads" && "urls" in args) {
            checks.push(args);
            return Promise.resolve(files.get(args.playlistId) ?? {});
          }
          if (command === "reveal_youtube_download" && "url" in args && "playlistId" in args) {
            reveals.push(args);
            return Promise.resolve();
          }
          assert.equal(command, "download_youtube_video");
          assert.ok("onProgress" in args);
          assert.ok(args.onProgress instanceof MockChannel);
          assert.ok(roots.captured[args.downloadSettingsId - 1]);
          assert.ok(!roots.closed.includes(args.downloadSettingsId));
          return new Promise<string>((resolve, reject) => pendingCalls.push({
            ...jobs[args.downloadSettingsId - 1], ...args, resolve, reject,
          }));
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

  return { downloads, activePlaylist, nextCall, checks, reveals, files, roots };
};

test("deleting a playlist skips queued items and ignores cancelled downloads without stopping other playlists", async (context) => {
  const first = { path: "https://youtu.be/abcdefghijk", addedAt: 0 };
  const second = { path: "https://youtu.be/lmnopqrstuv", addedAt: 0 };
  const removed: Playlist = { id: "a", name: "Remove", entries: [first, second], createdAt: 0 };
  const kept: Playlist = { id: "ab", name: "Keep", entries: [first], createdAt: 0 };
  const { downloads, nextCall, roots } = createHarness(context, [removed, kept]);

  const batch = downloads.downloadPlaylist(removed.id);
  const running = await nextCall(first.path);
  const joined = downloads.downloadEntry(first);
  const nextBatch = downloads.downloadPlaylist(kept.id);
  assert.equal(downloads.hasPendingDownloads(removed.id), true);
  assert.equal(downloads.hasPendingDownloads(kept.id), true);
  downloads.forgetPlaylist(removed.id);
  assert.equal(downloads.hasPendingDownloads(removed.id), false);
  assert.equal(downloads.hasPendingDownloads(kept.id), true);
  running.onProgress.onmessage({ stage: "merging" });
  assert.equal(downloads.downloadProgress.value.size, 0);
  assert.equal(downloads.downloadActions.value.get(second.path), "download");
  running.reject("The YouTube download was cancelled.");

  const next = await nextCall(first.path);
  assert.equal(next.playlistId, kept.id);
  next.resolve("/downloads/Keep/video.mp4");
  await Promise.all([batch, joined, nextBatch]);
  assert.equal(downloads.hasPendingDownloads(kept.id), false);
  assert.deepEqual(downloads.getPlaylistDownloadMenu(removed), { state: "download", error: undefined });
  assert.equal(downloads.getPlaylistDownloadMenu(kept)?.state, "downloaded");
  assert.deepEqual(roots.closed.sort(), [running.downloadSettingsId, next.downloadSettingsId]);
});

test("a late success cannot restore a deleted playlist's downloads", async (context) => {
  const first = { path: "https://youtu.be/abcdefghijk", addedAt: 0 };
  const second = { path: "https://youtu.be/lmnopqrstuv", addedAt: 0 };
  const playlist: Playlist = { id: "a", name: "Music", entries: [first, second], createdAt: 0 };
  const { downloads, nextCall } = createHarness(context, [playlist]);
  const batch = downloads.downloadPlaylist(playlist.id);
  (await nextCall(first.path)).resolve("/downloads/Music/first.mp4");
  const running = await nextCall(second.path);
  assert.equal(downloads.downloadActions.value.get(first.path), "reveal");
  downloads.forgetPlaylist(playlist.id);
  running.resolve("/downloads/Music/second.mp4");
  await batch;
  assert.equal(downloads.downloadActions.value.get(first.path), "download");
  assert.equal(downloads.downloadActions.value.get(second.path), "download");
  assert.equal(downloads.hasPendingDownloads(playlist.id), false);
});

test("deletion while awaiting settings skips the download and releases its settings", async (context) => {
  const video = { path: "https://youtu.be/abcdefghijk", addedAt: 0 };
  const other = { path: "https://youtu.be/lmnopqrstuv", addedAt: 0 };
  const first: Playlist = { id: "a", name: "First", entries: [video], createdAt: 0 };
  const second: Playlist = { id: "a:b", name: "Second", entries: [other], createdAt: 0 };
  const { downloads, nextCall, roots } = createHarness(context, [first, second]);
  const pending = downloads.downloadEntry(video);
  const queued = downloads.downloadPlaylist(second.id);
  await Promise.resolve();
  downloads.forgetPlaylist(first.id);
  assert.equal(downloads.hasPendingDownloads(second.id), true);
  (await nextCall(other.path)).resolve("/downloads/Second/other.mp4");
  await Promise.all([pending, queued]);
  assert.deepEqual(roots.closed.sort(), [1, 2]);
  assert.equal(downloads.downloadError.value, undefined);
});

test("queued batches and single downloads keep the folder selected at enqueue time", async (context) => {
  const entries = ["abcdefghijk", "lmnopqrstuv", "12345678901", "ABCDEFGHIJK"].map((id) => ({
    path: `https://youtu.be/${id}`, addedAt: 0,
  }));
  const singles: Playlist = { id: "a", name: "Music", entries: entries.slice(0, 2), createdAt: 0 };
  const playlist: Playlist = { id: "b", name: "Talks", entries: entries.slice(2), createdAt: 0 };
  const { downloads, nextCall, roots } = createHarness(context, [singles, playlist]);

  const first = downloads.downloadEntry(entries[0]);
  const running = await nextCall(entries[0].path);
  roots.current = "/media";
  const batch = downloads.downloadPlaylist(playlist.id);
  roots.current = "/archive";
  const queued = downloads.downloadEntry(entries[1]);
  const joined = downloads.downloadEntry(entries[1]);
  roots.current = "/changed";
  running.resolve("/downloads/Music/first.mp4");

  const second = await nextCall(entries[2].path);
  roots.current = "/changed-again";
  second.resolve("/media/Talks/second.mp4");
  const third = await nextCall(entries[3].path);
  assert.equal(third.downloadSettingsId, second.downloadSettingsId);
  third.resolve("/media/Talks/third.mp4");
  const last = await nextCall(entries[1].path);
  assert.deepEqual(roots.captured, ["/downloads", "/media", "/archive"]);
  assert.deepEqual([running.downloadSettingsId, second.downloadSettingsId, last.downloadSettingsId], [1, 2, 3]);
  last.resolve("/archive/Music/last.mp4");
  await Promise.all([first, batch, queued, joined]);
  assert.deepEqual(roots.closed.sort(), [1, 2, 3]);
});

test("a failed folder lookup stays with its queued task and a retry captures the new folder", async (context) => {
  const entries = ["abcdefghijk", "lmnopqrstuv"].map((id) => ({ path: `https://youtu.be/${id}`, addedAt: 0 }));
  const playlist: Playlist = { id: "a", name: "Music", entries, createdAt: 0 };
  const { downloads, nextCall, roots } = createHarness(context, [playlist]);
  const first = downloads.downloadEntry(entries[0]);
  const running = await nextCall(entries[0].path);
  roots.fail = true;
  const queued = downloads.downloadEntry(entries[1]);
  await new Promise<void>((resolve) => setImmediate(resolve));
  roots.fail = false;
  roots.current = "/retry";
  running.resolve("/downloads/Music/first.mp4");
  await Promise.all([first, queued]);
  assert.equal(downloads.downloadError.value, "Could not resolve download folder");
  assert.equal(downloads.downloadActions.value.get(entries[1].path), "download");
  assert.deepEqual(roots.closed, [running.downloadSettingsId]);

  const retry = downloads.downloadEntry(entries[1]);
  const retryCall = await nextCall(entries[1].path);
  assert.equal(roots.captured[retryCall.downloadSettingsId - 1], "/retry");
  retryCall.resolve("/retry/Music/second.mp4");
  await retry;
  assert.equal(downloads.downloadError.value, undefined);
  assert.deepEqual(roots.closed, [running.downloadSettingsId, retryCall.downloadSettingsId]);
});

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
  assert.equal(downloads.getPlaylistDownloadMenu(otherPlaylist)?.state, "downloaded");
  activePlaylist.value = playlist;
  assert.equal(downloads.downloadError.value, "1 of 3 videos could not be downloaded. Second failed");
  const retrySecond = downloads.downloadEntry(entries[1]);
  (await nextCall(entries[1].path)).resolve("/downloads/Original/second.mp4");
  await retrySecond;
  assert.deepEqual(downloads.getPlaylistDownloadMenu(playlist), { state: "downloaded", error: undefined });
});

test("queued downloads keep their source playlist and isolate shared videos across folders", async (context) => {
  const entry = { path: "https://youtu.be/abcdefghijk", addedAt: 0 };
  const alias = { path: "https://www.youtube.com/watch?v=abcdefghijk", addedAt: 0 };
  const first: Playlist = { id: "a", name: "Music", entries: [entry], createdAt: 0 };
  const second: Playlist = { id: "b", name: "演唱会", entries: [entry, alias], createdAt: 0 };
  const { downloads, activePlaylist, nextCall } = createHarness(context, [first, second]);

  const batch = downloads.downloadPlaylist(second.id);
  const secondCall = await nextCall(alias.path);
  assert.equal(secondCall.playlistId, "b");
  assert.equal(secondCall.playlistName, "演唱会");
  assert.equal(downloads.downloadActions.value.get(entry.path), "download");
  const queued = downloads.downloadEntry(entry);
  const joined = downloads.downloadPlaylist(first.id);
  assert.equal(downloads.downloadActions.value.get(entry.path), "queued");
  assert.equal(downloads.getPlaylistDownloadMenu(first)?.currentVideo, undefined);
  assert.equal(downloads.downloadProgress.value.size, 0);
  first.name = "Renamed";
  activePlaylist.value = second;
  assert.equal(downloads.downloadActions.value.get(entry.path), "downloading");
  secondCall.resolve("/downloads/演唱会/song.mp4");
  await batch;
  const firstCall = await nextCall(entry.path);
  assert.equal(firstCall.playlistId, "a");
  assert.equal(firstCall.playlistName, "Music");
  assert.equal(downloads.downloadActions.value.get(entry.path), "reveal");
  assert.equal(downloads.downloadProgress.value.size, 0);
  firstCall.resolve("/downloads/Music/song.mp4");
  await Promise.all([queued, joined]);
  assert.equal(downloads.getPlaylistDownloadMenu(first)?.state, "downloaded");
  assert.equal(downloads.getPlaylistDownloadMenu(second)?.state, "downloaded");
});

test("lookup and reveal use the requesting playlist ID even for identical URLs", async (context) => {
  const entry = { path: "https://youtu.be/abcdefghijk", addedAt: 0 };
  const first: Playlist = { id: "a", name: "Music", entries: [entry], createdAt: 0 };
  const second: Playlist = { id: "b", name: "Talks", entries: [entry], createdAt: 0 };
  const { downloads, activePlaylist, checks, reveals, files } = createHarness(context, [first, second]);
  files.set(second.id, { [entry.path]: "/downloads/Talks/song.mp4" });
  await downloads.preparePlaylistDownload(second.id);
  await downloads.preparePlaylistDownload(first.id);
  assert.deepEqual(checks, [
    { playlistId: "b", urls: [entry.path] },
    { playlistId: "a", urls: [entry.path] },
  ]);
  assert.equal(downloads.downloadActions.value.get(entry.path), "download");
  activePlaylist.value = second;
  assert.equal(downloads.downloadActions.value.get(entry.path), "reveal");
  await downloads.revealDownload(entry);
  assert.deepEqual(reveals, [{ playlistId: "b", url: entry.path }]);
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
  const { downloads, nextCall, roots } = createHarness(context, [playlist]);

  const failure = downloads.downloadEntry(entry);
  const failedCall = await nextCall(entry.path);
  const lateProgress = failedCall.onProgress.onmessage;
  failedCall.reject("First attempt failed");
  await failure;
  assert.deepEqual(roots.closed, [failedCall.downloadSettingsId]);
  assert.equal(downloads.downloadProgress.value.size, 0);
  assert.equal(downloads.downloadActions.value.get(entry.path), "download");

  roots.current = "/retry";
  const retry = downloads.downloadEntry(alias);
  const retryCall = await nextCall(alias.path);
  assert.equal(roots.captured[retryCall.downloadSettingsId - 1], "/retry");
  const completedProgress = retryCall.onProgress.onmessage;
  retryCall.onProgress.onmessage({ stage: "merging" });
  lateProgress({ stage: "downloading", downloadedBytes: 90, totalBytes: 100 });
  assert.deepEqual(downloads.downloadProgress.value.get(entry.path), { stage: "merging" });
  assert.deepEqual(downloads.downloadProgress.value.get(alias.path), { stage: "merging" });

  retryCall.resolve("/retry/video.mp4");
  await retry;
  assert.deepEqual(roots.closed, [failedCall.downloadSettingsId, retryCall.downloadSettingsId]);
  completedProgress({ stage: "merging" });
  assert.equal(downloads.downloadProgress.value.size, 0);
  assert.equal(downloads.downloadActions.value.get(entry.path), "reveal");
  assert.equal(downloads.downloadActions.value.get(alias.path), "reveal");
});

test("download settings are available for individual YouTube items even without a batch action", (context) => {
  const video = { path: "https://youtu.be/abcdefghijk", addedAt: 0 };
  const local = { path: "/videos/local.mp4", addedAt: 0 };
  const playlist: Playlist = { id: "a", name: "Music", entries: [video, local], createdAt: 0 };
  const { downloads } = createHarness(context, [playlist]);
  assert.equal(downloads.getPlaylistDownloadMenu(playlist)?.state, "settings");
  assert.equal(downloads.getPlaylistDownloadMenu({ ...playlist, id: FAVORITES_PLAYLIST_ID, entries: [video] })?.state, "settings");
  assert.equal(downloads.getPlaylistDownloadMenu({ ...playlist, entries: [local] }), undefined);
});
